//! Semantic order submission rejection classifier and graduated escalation policy.
//!
//! Classifies submit rejections into [`SubmitRejectClass::Expected`], [`SubmitRejectClass::Fatal`],
//! and [`SubmitRejectClass::Transient`]:
//! - `Expected` (PostOnly would-cross / GTX / STP / reduce_only already flat): 5 consecutive
//!   rejects on `(VenueId, Symbol, Side)` activate a 60s per-key cooldown without halting the
//!   rest of the strategy.
//! - `Fatal` (insufficient margin/balance, precision/lot/tick error, auth/signature failure,
//!   invalid position mode, ban/suspended): 3 consecutive rejects (configurable `2..=3`) trigger
//!   protective cancel-all + `TradingMode::Paused`.
//! - `Transient` (network/timeout/venue busy/429 non-ban): counted separately without immediate
//!   fatal halt.
//! - Confirmed venue `OrderAck` / `Fill` resets the relevant consecutive reject counters.

#![forbid(unsafe_code)]

use hft_core::{Side, Symbol, Timestamp, VenueId};
use ports::{RejectEscalationOutcome, SubmitRejectContext};
use std::collections::HashMap;
use tracing::warn;

/// Default consecutive `Expected` rejects on `(venue, symbol, side)` before 60s cooldown.
pub const DEFAULT_EXPECTED_REJECT_THRESHOLD: u32 = 5;
/// Default cooldown duration (60s) applied to `(venue, symbol, side)` on `Expected` storm.
pub const DEFAULT_EXPECTED_REJECT_COOLDOWN_US: u64 = 60_000_000;
/// Default consecutive `Fatal` rejects before protective cancel-all + `TradingMode::Paused`.
pub const DEFAULT_FATAL_REJECT_THRESHOLD: u32 = 3;

/// Semantic classification of an order submission rejection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SubmitRejectClass {
    /// Expected microstructure/race rejection (PostOnly cross, GTX, STP, reduce_only flat).
    Expected,
    /// Structural or account-level failure requiring operator attention.
    Fatal,
    /// Transient transport, busy, or local gating rejection.
    Transient,
}

/// Configurable thresholds for [`SubmitRejectPolicy`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubmitRejectPolicyConfig {
    pub expected_consecutive_threshold: u32,
    pub expected_cooldown_us: u64,
    /// Clamped to `2..=3` by [`SubmitRejectPolicy::new`].
    pub fatal_consecutive_threshold: u32,
}

impl Default for SubmitRejectPolicyConfig {
    fn default() -> Self {
        Self {
            expected_consecutive_threshold: DEFAULT_EXPECTED_REJECT_THRESHOLD,
            expected_cooldown_us: DEFAULT_EXPECTED_REJECT_COOLDOWN_US,
            fatal_consecutive_threshold: DEFAULT_FATAL_REJECT_THRESHOLD,
        }
    }
}

/// Returns `true` when `token` appears in `haystack` bounded on both sides by start/end
/// or a non-ASCII-alphanumeric byte (preventing `"stp"` from matching `"lastPrice"` or `"bestPrice"`).
fn contains_ascii_token(haystack: &str, token: &str) -> bool {
    let bytes = haystack.as_bytes();
    let tlen = token.len();
    let mut offset = 0;
    while let Some(pos) = haystack[offset..].find(token) {
        let start = offset + pos;
        let end = start + tlen;
        let left_ok = start == 0 || !bytes[start - 1].is_ascii_alphanumeric();
        let right_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if left_ok && right_ok {
            return true;
        }
        offset = start + 1;
    }
    false
}

/// Classifies an order submission rejection reason string into `Expected`, `Fatal`, or `Transient`.
pub fn classify_submit_reject(reason: &str) -> SubmitRejectClass {
    let lower = reason.to_ascii_lowercase();

    // 1. Expected microstructure / race rejections (never trigger Fatal halt).
    if lower.contains("post_only")
        || lower.contains("post-only")
        || lower.contains("post only")
        || lower.contains("postonly")
        || lower.contains("ec_postonly")
        || lower.contains("gtx")
        || lower.contains("would immediately match")
        || lower.contains("would execute as taker")
        || lower.contains("would cross")
        || lower.contains("order would immediately trigger")
        || lower.contains("-5022")
        || lower.contains("170193")
        || lower.contains("110025")
        || lower.contains("self trade")
        || lower.contains("self-trade")
        || lower.contains("self_trade")
        || lower.contains("prevented by stp")
        || lower.contains("cancelbysmp")
        || contains_ascii_token(&lower, "stp")
        || contains_ascii_token(&lower, "smp")
        || lower.contains("reduce_only")
        || lower.contains("reduce-only")
        || lower.contains("reduce only")
        || lower.contains("reduceonly")
        || lower.contains("-2022")
        || lower.contains("110017")
        || lower.contains("current position is zero")
        || lower.contains("position size is zero")
        || lower.contains("no position to reduce")
    {
        return SubmitRejectClass::Expected;
    }

    // 2. Explicit account/IP ban or suspension (Fatal even if mentions rate limit).
    if lower.contains("banned")
        || lower.contains("ip ban")
        || lower.contains("account suspended")
        || lower.contains("suspended")
        || lower.contains("user frozen")
        || lower.contains("http 418")
        || lower.contains("status 418")
        || lower.contains("418 ")
    {
        return SubmitRejectClass::Fatal;
    }

    // 3. Transient transport, venue busy, non-ban rate limiting, or local pre-submit gating.
    if lower.contains("timeout")
        || lower.contains("timed out")
        || lower.contains("temporarily unavailable")
        || lower.contains("service unavailable")
        || lower.contains("server busy")
        || lower.contains("system busy")
        || lower.contains("try again")
        || lower.contains("connection reset")
        || lower.contains("connection closed")
        || lower.contains("disconnected")
        || lower.contains("too many requests")
        || lower.contains("rate limit")
        || lower.contains("ratelimit")
        || lower.contains("429")
        || lower.contains("502")
        || lower.contains("503")
        || lower.contains("504")
        || lower.contains("-1003")
        || lower.contains("10006")
        || lower.contains("execution intake disabled")
        || lower.contains("execution lifecycle gate")
        || lower.contains("local rate budget")
        || lower.contains("final market price protection")
        || reason.contains("網路錯誤")
        || reason.contains("超時錯誤")
        || reason.contains("限流錯誤")
    {
        return SubmitRejectClass::Transient;
    }

    // 4. Fatal structural, balance/margin, precision, auth/signature, or position-mode errors.
    if lower.contains("insufficient")
        || lower.contains("not enough balance")
        || lower.contains("not enough margin")
        || lower.contains("margin is insufficient")
        || lower.contains("margin_not_sufficient")
        || lower.contains("available balance")
        || lower.contains("-2019")
        || lower.contains("110007")
        || lower.contains("110004")
        || reason.contains("余額不足")
        || reason.contains("余额不足")
        || lower.contains("precision")
        || lower.contains("lot_size")
        || lower.contains("lot size")
        || lower.contains("price_filter")
        || lower.contains("filter failure")
        || lower.contains("tick size")
        || lower.contains("tick_size")
        || lower.contains("step_size")
        || lower.contains("step size")
        || lower.contains("min_notional")
        || lower.contains("min notional")
        || lower.contains("notional")
        || lower.contains("invalid price")
        || lower.contains("invalid qty")
        || lower.contains("invalid quantity")
        || lower.contains("invalid order")
        || lower.contains("-1111")
        || lower.contains("-1013")
        || lower.contains("-4003")
        || lower.contains("-4014")
        || lower.contains("110003")
        || lower.contains("170136")
        || lower.contains("170137")
        || lower.contains("authentication")
        || lower.contains("unauthorized")
        || lower.contains("invalid signature")
        || lower.contains("invalid api")
        || lower.contains("api-key")
        || lower.contains("api key")
        || lower.contains("signature")
        || lower.contains("permission denied")
        || lower.contains("-1022")
        || lower.contains("-2015")
        || lower.contains("10003")
        || lower.contains("10004")
        || lower.contains("10005")
        || reason.contains("認證錯誤")
        || reason.contains("认证错误")
        || lower.contains("position mode")
        || lower.contains("position side")
        || lower.contains("hedge mode")
        || lower.contains("one-way")
        || lower.contains("-4061")
        || lower.contains("110015")
        || lower.contains("does not support time_in_force")
        || lower.contains("client_order_id length")
    {
        return SubmitRejectClass::Fatal;
    }

    SubmitRejectClass::Transient
}

type RejectScopeKey = (Option<VenueId>, Symbol, u8);

#[inline]
const fn side_key(side: Side) -> u8 {
    match side {
        Side::Buy => 0,
        Side::Sell => 1,
    }
}

/// Stateful graduated submit-rejection policy embedded in [`crate::DefaultRiskManager`].
#[derive(Debug, Clone)]
pub struct SubmitRejectPolicy {
    config: SubmitRejectPolicyConfig,
    expected_consecutive: HashMap<RejectScopeKey, u32>,
    expected_cooldowns_until: HashMap<RejectScopeKey, Timestamp>,
    fatal_consecutive: u32,
    transient_reject_count: u64,
}

impl Default for SubmitRejectPolicy {
    fn default() -> Self {
        Self::new(SubmitRejectPolicyConfig::default())
    }
}

impl SubmitRejectPolicy {
    pub fn new(mut config: SubmitRejectPolicyConfig) -> Self {
        config.expected_consecutive_threshold = config.expected_consecutive_threshold.max(1);
        config.fatal_consecutive_threshold = config.fatal_consecutive_threshold.clamp(2, 3);
        Self {
            config,
            expected_consecutive: HashMap::new(),
            expected_cooldowns_until: HashMap::new(),
            fatal_consecutive: 0,
            transient_reject_count: 0,
        }
    }

    #[inline]
    pub const fn config(&self) -> SubmitRejectPolicyConfig {
        self.config
    }

    #[inline]
    pub const fn fatal_consecutive(&self) -> u32 {
        self.fatal_consecutive
    }

    #[inline]
    pub const fn transient_reject_count(&self) -> u64 {
        self.transient_reject_count
    }

    /// Evaluates a submit rejection and returns its class plus any escalation directive.
    pub fn on_reject(
        &mut self,
        reason: &str,
        context: &SubmitRejectContext,
    ) -> (SubmitRejectClass, RejectEscalationOutcome) {
        let class = classify_submit_reject(reason);
        let mut outcome = RejectEscalationOutcome::default();

        match class {
            SubmitRejectClass::Expected => {
                if let (Some(symbol), Some(side)) = (context.symbol.clone(), context.side) {
                    let key = (context.venue, symbol, side_key(side));
                    let count = self.expected_consecutive.entry(key.clone()).or_insert(0);
                    *count = count.saturating_add(1);
                    if *count >= self.config.expected_consecutive_threshold {
                        let until_us = context
                            .timestamp_us
                            .saturating_add(self.config.expected_cooldown_us);
                        self.expected_cooldowns_until.insert(key.clone(), until_us);
                        *count = 0;
                        outcome.activated_expected_cooldown = true;
                        warn!(
                            venue = ?key.0,
                            symbol = %key.1.as_str(),
                            ?side,
                            cooldown_us = self.config.expected_cooldown_us,
                            reason,
                            "consecutive Expected submit rejects activated scoped per-(venue,symbol,side) cooldown"
                        );
                    }
                }
            }
            SubmitRejectClass::Fatal => {
                self.fatal_consecutive = self.fatal_consecutive.saturating_add(1);
                if self.fatal_consecutive >= self.config.fatal_consecutive_threshold {
                    self.fatal_consecutive = 0;
                    outcome.trigger_fatal_halt = true;
                    warn!(
                        threshold = self.config.fatal_consecutive_threshold,
                        venue = ?context.venue,
                        symbol = ?context.symbol.as_ref().map(Symbol::as_str),
                        side = ?context.side,
                        reason,
                        "consecutive Fatal submit rejects triggered protective cancel-all and Paused mode"
                    );
                }
            }
            SubmitRejectClass::Transient => {
                self.transient_reject_count = self.transient_reject_count.saturating_add(1);
            }
        }

        (class, outcome)
    }

    /// Resets consecutive fatal and matching `(venue, symbol, side)` expected reject counters
    /// immediately on a confirmed venue `OrderAck` or `Fill`.
    #[inline]
    pub fn on_accepted_or_filled(&mut self, venue: Option<VenueId>, symbol: &Symbol, side: Side) {
        self.fatal_consecutive = 0;
        if !self.expected_consecutive.is_empty() {
            self.expected_consecutive
                .remove(&(venue, symbol.clone(), side_key(side)));
        }
    }

    /// Checks whether `(venue, symbol, side)` is currently under an `Expected` reject cooldown.
    /// O(1) zero-lookup fast path when no cooldowns are active.
    #[inline]
    pub fn check_expected_cooldown(
        &mut self,
        venue: Option<VenueId>,
        symbol: &Symbol,
        side: Side,
        now_us: Timestamp,
    ) -> Result<(), String> {
        if self.expected_cooldowns_until.is_empty() {
            return Ok(());
        }
        let key = (venue, symbol.clone(), side_key(side));
        if let Some(&until_us) = self.expected_cooldowns_until.get(&key) {
            if now_us < until_us {
                let remaining_ms = until_us.saturating_sub(now_us) / 1_000;
                return Err(format!(
                    "expected submit-reject cooldown active for ({venue:?}, {}, {side:?}): {remaining_ms}ms remaining",
                    symbol.as_str()
                ));
            }
            self.expected_cooldowns_until.remove(&key);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(venue: VenueId, sym: &str, side: Side, ts: u64) -> SubmitRejectContext {
        SubmitRejectContext {
            venue: Some(venue),
            symbol: Some(Symbol::new(sym)),
            side: Some(side),
            timestamp_us: ts,
        }
    }

    #[test]
    fn classifies_expected_fatal_and_transient_accurately() {
        assert_eq!(
            classify_submit_reject("PostOnly order would immediately match (-5022)"),
            SubmitRejectClass::Expected
        );
        assert_eq!(
            classify_submit_reject("Order rejected by GTX timeInForce"),
            SubmitRejectClass::Expected
        );
        assert_eq!(
            classify_submit_reject("Order prevented by self-trade prevention (STP)"),
            SubmitRejectClass::Expected
        );
        assert_eq!(
            classify_submit_reject("Binance -2022 ReduceOnly Order is rejected"),
            SubmitRejectClass::Expected
        );
        assert_eq!(
            classify_submit_reject("Insufficient margin (-2019)"),
            SubmitRejectClass::Fatal
        );
        assert_eq!(
            classify_submit_reject("Filter failure: LOT_SIZE precision invalid"),
            SubmitRejectClass::Fatal
        );
        assert_eq!(
            classify_submit_reject("Invalid signature (-1022)"),
            SubmitRejectClass::Fatal
        );
        assert_eq!(
            classify_submit_reject("Order's position side does not match user's setting (-4061)"),
            SubmitRejectClass::Fatal
        );
        assert_eq!(
            classify_submit_reject("IP banned until tomorrow (HTTP 418)"),
            SubmitRejectClass::Fatal
        );
        assert_eq!(
            classify_submit_reject("HTTP 429 Too Many Requests"),
            SubmitRejectClass::Transient
        );
        assert_eq!(
            classify_submit_reject("request timed out waiting for venue"),
            SubmitRejectClass::Transient
        );
    }

    #[test]
    fn expected_reject_5x_activates_scoped_60s_cooldown_without_global_halt() {
        let mut policy = SubmitRejectPolicy::default();
        let sym_btc = Symbol::new("BTCUSDT");
        let sym_eth = Symbol::new("ETHUSDT");

        for i in 0..4 {
            let (class, out) = policy.on_reject(
                "PostOnly would cross",
                &ctx(VenueId::BYBIT_LINEAR, "BTCUSDT", Side::Buy, 1_000_000 + i),
            );
            assert_eq!(class, SubmitRejectClass::Expected);
            assert!(!out.activated_expected_cooldown);
            assert!(!out.trigger_fatal_halt);
        }
        let (_, out5) = policy.on_reject(
            "PostOnly would cross",
            &ctx(VenueId::BYBIT_LINEAR, "BTCUSDT", Side::Buy, 2_000_000),
        );
        assert!(out5.activated_expected_cooldown);
        assert!(!out5.trigger_fatal_halt);

        // (BYBIT_LINEAR, BTCUSDT, Buy) is blocked for 60s.
        assert!(policy
            .check_expected_cooldown(
                Some(VenueId::BYBIT_LINEAR),
                &sym_btc,
                Side::Buy,
                2_000_000 + 59_999_999
            )
            .is_err());
        // Opposite side, other symbol, and other venue remain unblocked!
        assert!(policy
            .check_expected_cooldown(Some(VenueId::BYBIT_LINEAR), &sym_btc, Side::Sell, 3_000_000)
            .is_ok());
        assert!(policy
            .check_expected_cooldown(Some(VenueId::BYBIT_LINEAR), &sym_eth, Side::Buy, 3_000_000)
            .is_ok());
        assert!(policy
            .check_expected_cooldown(
                Some(VenueId::BINANCE_FUTURES),
                &sym_btc,
                Side::Buy,
                3_000_000
            )
            .is_ok());
        // After 60s, cooldown expires cleanly.
        assert!(policy
            .check_expected_cooldown(
                Some(VenueId::BYBIT_LINEAR),
                &sym_btc,
                Side::Buy,
                2_000_000 + 60_000_000
            )
            .is_ok());
    }

    #[test]
    fn fatal_reject_3x_triggers_halt_and_success_resets_counters() {
        let mut policy = SubmitRejectPolicy::default();
        let sym = Symbol::new("BTCUSDT");

        let (_, o1) = policy.on_reject(
            "Insufficient balance",
            &ctx(VenueId::BYBIT_LINEAR, "BTCUSDT", Side::Buy, 1_000),
        );
        let (_, o2) = policy.on_reject(
            "Invalid LOT_SIZE",
            &ctx(VenueId::BYBIT_LINEAR, "BTCUSDT", Side::Buy, 2_000),
        );
        assert!(!o1.trigger_fatal_halt && !o2.trigger_fatal_halt);
        assert_eq!(policy.fatal_consecutive(), 2);

        // Confirmed venue OrderAck/Fill immediately resets consecutive fatal counter.
        policy.on_accepted_or_filled(Some(VenueId::BYBIT_LINEAR), &sym, Side::Buy);
        assert_eq!(policy.fatal_consecutive(), 0);

        // Now 3 consecutive fatal rejects trigger fatal halt.
        for i in 0..2 {
            let (_, out) = policy.on_reject(
                "Invalid signature (-1022)",
                &ctx(VenueId::BYBIT_LINEAR, "BTCUSDT", Side::Buy, 3_000 + i),
            );
            assert!(!out.trigger_fatal_halt);
        }
        let (_, out3) = policy.on_reject(
            "Invalid signature (-1022)",
            &ctx(VenueId::BYBIT_LINEAR, "BTCUSDT", Side::Buy, 5_000),
        );
        assert!(out3.trigger_fatal_halt);
        assert_eq!(policy.fatal_consecutive(), 0);
    }

    #[test]
    fn transient_rejects_never_trigger_fatal_halt_or_cooldown() {
        let mut policy = SubmitRejectPolicy::default();
        for i in 0..20 {
            let (class, out) = policy.on_reject(
                "HTTP 503 service unavailable timeout",
                &ctx(VenueId::BYBIT_LINEAR, "BTCUSDT", Side::Buy, 1_000 + i),
            );
            assert_eq!(class, SubmitRejectClass::Transient);
            assert!(!out.activated_expected_cooldown);
            assert!(!out.trigger_fatal_halt);
        }
        assert_eq!(policy.transient_reject_count(), 20);
    }

    #[test]
    fn stp_matching_is_token_bounded_and_does_not_mask_last_price_or_best_price_fatal_errors() {
        // Must NOT match "stp" inside "lastPrice" (la+stp+rice) or "bestPrice" (be+stp+rice).
        assert_eq!(
            classify_submit_reject(
                "Bybit retCode=110003: Order price cannot be lower than lastPrice"
            ),
            SubmitRejectClass::Fatal
        );
        assert_eq!(
            classify_submit_reject("Filter failure: order price exceeds bestPrice"),
            SubmitRejectClass::Fatal
        );

        // Token-bounded STP / SMP reasons still classify as Expected.
        for expected_reason in [
            "Order cancelled by STP",
            "(STP)",
            "stp_prevented",
            "CancelBySmp",
            "Order cancelled by SMP",
            "Order prevented by self-trade prevention",
        ] {
            assert_eq!(
                classify_submit_reject(expected_reason),
                SubmitRejectClass::Expected,
                "expected {expected_reason:?} to classify as Expected"
            );
        }
    }
}
