use serde::{Deserialize, Serialize};

use crate::config::EXPECTED_SYMBOL_COUNT;

/// Rolling observation window in seconds for the dual-venue forced long-liquidation shadow observer.
pub const SHADOW_DUAL_LIQ_WINDOW_SECS: usize = 60;

/// Power-of-two ring capacity (>= `SHADOW_DUAL_LIQ_WINDOW_SECS` + 4s grace headroom) so
/// post-close liquidations arriving during the 1.5s bar grace window never overwrite the
/// oldest in-window second (`bar_close_sec - 60`) before `evaluate_minute_close` runs.
const SHADOW_RING_SLOTS: usize = 64;
const SHADOW_RING_MASK: i64 = (SHADOW_RING_SLOTS as i64) - 1;

/// Market-wide 60s aligned long-liquidation threshold (USD) for shadow `cond_dual_liq_60s`
/// (Track A candidate `A2a`: `$3.0M / 60s`).
pub const SHADOW_DUAL_LIQ_MARKET_60S_THRESHOLD_USD: f64 = 3_000_000.0;

/// Per-symbol 60s aligned long-liquidation threshold (USD) for shadow pre-arm suppression
/// (Track A candidate `A2a`: `$100k / 60s`).
pub const SHADOW_DUAL_LIQ_SYMBOL_60S_THRESHOLD_USD: f64 = 100_000.0;

/// Supported perpetual venues for dual-venue forced liquidation normalization.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LiquidationVenue {
    /// Binance USD-M `!forceOrder`: `S == "SELL"` indicates a LONG position was liquidated
    /// (forced market sell).
    BinanceUsdm,
    /// Bybit V5 `allLiquidation`: `S == "Buy"` indicates a LONG position was liquidated
    /// (forced market sell; opposite raw side label from Binance).
    BybitLinear,
}

/// Raw side field reported on the venue's liquidation stream before sign normalization.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RawLiquidationSide {
    Buy,
    Sell,
}

/// Returns `true` if and only if the venue-specific liquidation event represents a
/// forced LONG liquidation (downward sell cascade pressure).
///
/// Empirically verified on `gs://monday-oi-research-2026/market_raw/`:
/// - Binance `!forceOrder`: `S == "SELL"` -> Long liquidated (forced sell).
/// - Bybit `allLiquidation`: `S == "Buy"` -> Long liquidated (forced sell).
#[inline]
pub const fn is_long_liquidation(venue: LiquidationVenue, raw_side: RawLiquidationSide) -> bool {
    matches!(
        (venue, raw_side),
        (LiquidationVenue::BinanceUsdm, RawLiquidationSide::Sell)
            | (LiquidationVenue::BybitLinear, RawLiquidationSide::Buy)
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct DualLiqShadowConfig {
    pub market_60s_threshold_usd: f64,
    pub symbol_60s_threshold_usd: f64,
}

impl Default for DualLiqShadowConfig {
    fn default() -> Self {
        Self {
            market_60s_threshold_usd: SHADOW_DUAL_LIQ_MARKET_60S_THRESHOLD_USD,
            symbol_60s_threshold_usd: SHADOW_DUAL_LIQ_SYMBOL_60S_THRESHOLD_USD,
        }
    }
}

/// Point-in-time shadow-only telemetry snapshot for dual-venue long-liquidation bursts.
///
/// This snapshot is strictly observational and never alters `GbdtWickCore` order actions,
/// circuit-breaker cooldowns, or persisted state.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct DualLiqShadowSnapshot {
    pub evaluated_at_ms: i64,
    pub market_long_liq_60s_usd: f64,
    pub max_symbol_long_liq_60s_usd: f64,
    pub max_symbol_idx: Option<usize>,
    pub cond_dual_liq_60s: bool,
    pub suppressed_symbol_count: usize,
    pub shadow_blocked_until_ms: i64,
    pub shadow_would_block: bool,
    pub native_cb_active: bool,
    pub shadow_led_native_cb: bool,
    pub long_events_recorded: u64,
    pub ignored_non_long_events: u64,
    pub ignored_stale_events: u64,
    pub ignored_invalid_events: u64,
    pub shadow_lead_count: u64,
}

/// Zero-allocation, L1-resident 60-second rolling bucket tracker for aligned dual-venue
/// forced long liquidations.
///
/// Memory footprint is fixed (~19.0 KiB) with zero heap allocations on hot-path updates.
#[derive(Debug, Clone)]
pub struct DualLiqShadowTracker {
    config: DualLiqShadowConfig,
    latest_sec: Option<i64>,
    market_buckets: [f64; SHADOW_RING_SLOTS],
    symbol_buckets: [[f64; SHADOW_RING_SLOTS]; EXPECTED_SYMBOL_COUNT],
    shadow_blocked_until_ms: i64,
    long_events_recorded: u64,
    ignored_non_long_events: u64,
    ignored_stale_events: u64,
    ignored_invalid_events: u64,
    shadow_lead_count: u64,
}

impl Default for DualLiqShadowTracker {
    fn default() -> Self {
        Self::new(DualLiqShadowConfig::default())
    }
}

impl DualLiqShadowTracker {
    pub fn new(config: DualLiqShadowConfig) -> Self {
        Self {
            config,
            latest_sec: None,
            market_buckets: [0.0; SHADOW_RING_SLOTS],
            symbol_buckets: [[0.0; SHADOW_RING_SLOTS]; EXPECTED_SYMBOL_COUNT],
            shadow_blocked_until_ms: 0,
            long_events_recorded: 0,
            ignored_non_long_events: 0,
            ignored_stale_events: 0,
            ignored_invalid_events: 0,
            shadow_lead_count: 0,
        }
    }

    #[inline]
    pub const fn config(&self) -> DualLiqShadowConfig {
        self.config
    }

    #[inline]
    pub const fn shadow_blocked_until_ms(&self) -> i64 {
        self.shadow_blocked_until_ms
    }

    fn advance_to_sec(&mut self, target_sec: i64) {
        let Some(prev) = self.latest_sec else {
            self.latest_sec = Some(target_sec);
            return;
        };
        if target_sec <= prev {
            return;
        }
        let delta = target_sec.saturating_sub(prev);
        if delta >= SHADOW_RING_SLOTS as i64 {
            self.market_buckets.fill(0.0);
            for sym_row in &mut self.symbol_buckets {
                sym_row.fill(0.0);
            }
        } else {
            for step in 1..=delta {
                let slot = (prev.wrapping_add(step) & SHADOW_RING_MASK) as usize;
                self.market_buckets[slot] = 0.0;
                for sym_row in &mut self.symbol_buckets {
                    sym_row[slot] = 0.0;
                }
            }
        }
        self.latest_sec = Some(target_sec);
    }

    /// Ingest one raw venue liquidation event into the shadow 60-second rolling accumulator.
    ///
    /// Returns `true` if the event was an in-window aligned long liquidation and recorded.
    pub fn record_liquidation(
        &mut self,
        sym_idx: Option<usize>,
        venue: LiquidationVenue,
        raw_side: RawLiquidationSide,
        notional_usd: f64,
        ts_ms: i64,
    ) -> bool {
        if !notional_usd.is_finite() || notional_usd <= 0.0 {
            self.ignored_invalid_events = self.ignored_invalid_events.saturating_add(1);
            return false;
        }
        if !is_long_liquidation(venue, raw_side) {
            self.ignored_non_long_events = self.ignored_non_long_events.saturating_add(1);
            return false;
        }

        let sec = ts_ms.div_euclid(1_000);
        if let Some(latest) = self.latest_sec {
            if sec > latest {
                self.advance_to_sec(sec);
            } else if latest.saturating_sub(sec) >= SHADOW_RING_SLOTS as i64 {
                self.ignored_stale_events = self.ignored_stale_events.saturating_add(1);
                return false;
            }
        } else {
            self.latest_sec = Some(sec);
        }

        let slot = (sec & SHADOW_RING_MASK) as usize;
        self.market_buckets[slot] += notional_usd;
        if let Some(idx) = sym_idx {
            if idx < EXPECTED_SYMBOL_COUNT {
                self.symbol_buckets[idx][slot] += notional_usd;
            }
        }
        self.long_events_recorded = self.long_events_recorded.saturating_add(1);
        true
    }

    /// Returns inclusive second bounds `[lo, hi]` strictly covering the 60 completed 1-second
    /// buckets prior to `floor(cutoff_ms / 1_000)` (`[cutoff_sec - 60, cutoff_sec - 1]`).
    ///
    /// Using `cutoff_ms.div_euclid(1_000) - 1` guarantees strict point-in-time isolation for
    /// BOTH whole-second minute closes and arbitrary sub-second queries: no event inside the
    /// still-open second `floor(cutoff_ms / 1_000)` (e.g. `ts_ms = 60_900` queried at `60_500`)
    /// or after `bar_close_ms` can ever leak into the snapshot.
    #[inline]
    fn active_sec_bounds(&self, cutoff_ms: i64) -> Option<(i64, i64)> {
        let latest = self.latest_sec?;
        let end_sec = cutoff_ms.div_euclid(1_000).saturating_sub(1);
        let win_span = (SHADOW_DUAL_LIQ_WINDOW_SECS as i64) - 1;
        let ring_oldest = latest.saturating_sub((SHADOW_RING_SLOTS as i64) - 1);
        let lo = ring_oldest.max(end_sec.saturating_sub(win_span));
        let hi = latest.min(end_sec);
        if lo <= hi {
            Some((lo, hi))
        } else {
            None
        }
    }

    /// Exact trailing 60-second long-liquidation USD for one symbol over completed seconds
    /// `< floor(now_ms / 1_000) * 1_000`.
    pub fn symbol_long_liq_60s_usd(&self, sym_idx: usize, now_ms: i64) -> f64 {
        if sym_idx >= EXPECTED_SYMBOL_COUNT {
            return 0.0;
        }
        let Some((lo, hi)) = self.active_sec_bounds(now_ms) else {
            return 0.0;
        };
        let row = &self.symbol_buckets[sym_idx];
        let mut sum = 0.0;
        for sec in lo..=hi {
            let slot = (sec & SHADOW_RING_MASK) as usize;
            sum += row[slot];
        }
        sum
    }

    /// Returns `true` if the shadow rule would suppress arming `sym_idx` at `now_ms`.
    #[inline]
    pub fn symbol_would_suppress(&self, sym_idx: usize, now_ms: i64) -> bool {
        self.symbol_long_liq_60s_usd(sym_idx, now_ms) >= self.config.symbol_60s_threshold_usd
    }

    /// Non-mutating point-in-time shadow snapshot evaluated strictly over completed 1-second
    /// buckets `< floor(now_ms / 1_000) * 1_000`.
    pub fn snapshot(&self, now_ms: i64) -> DualLiqShadowSnapshot {
        let mut market_sum = 0.0;
        let mut max_sym_usd = 0.0;
        let mut max_sym_idx = None;
        let mut suppressed_count = 0_usize;

        if let Some((lo, hi)) = self.active_sec_bounds(now_ms) {
            for sec in lo..=hi {
                let slot = (sec & SHADOW_RING_MASK) as usize;
                market_sum += self.market_buckets[slot];
            }
            for (sym_idx, row) in self.symbol_buckets.iter().enumerate() {
                let mut sym_sum = 0.0;
                for sec in lo..=hi {
                    let slot = (sec & SHADOW_RING_MASK) as usize;
                    sym_sum += row[slot];
                }
                if sym_sum > max_sym_usd {
                    max_sym_usd = sym_sum;
                    max_sym_idx = Some(sym_idx);
                }
                if sym_sum >= self.config.symbol_60s_threshold_usd {
                    suppressed_count += 1;
                }
            }
        }

        let cond_dual_liq_60s = market_sum >= self.config.market_60s_threshold_usd;
        let shadow_would_block = cond_dual_liq_60s || now_ms < self.shadow_blocked_until_ms;

        DualLiqShadowSnapshot {
            evaluated_at_ms: now_ms,
            market_long_liq_60s_usd: market_sum,
            max_symbol_long_liq_60s_usd: max_sym_usd,
            max_symbol_idx: max_sym_idx,
            cond_dual_liq_60s,
            suppressed_symbol_count: suppressed_count,
            shadow_blocked_until_ms: self.shadow_blocked_until_ms,
            shadow_would_block,
            native_cb_active: false,
            shadow_led_native_cb: false,
            long_events_recorded: self.long_events_recorded,
            ignored_non_long_events: self.ignored_non_long_events,
            ignored_stale_events: self.ignored_stale_events,
            ignored_invalid_events: self.ignored_invalid_events,
            shadow_lead_count: self.shadow_lead_count,
        }
    }

    /// Evaluate the shadow observer on minute close (`bar_close_ms`) strictly over completed
    /// seconds `< bar_close_ms` and update shadow-only cooldown & lead counters.
    ///
    /// `native_cb_active` must reflect the effective native 4-way circuit breaker state
    /// (both a fresh trigger at `bar_close_ms` and any active native CB cooldown window)
    /// so post-CB liquidation spikes are never miscounted as shadow leads.
    pub fn evaluate_minute_close(
        &mut self,
        bar_close_ms: i64,
        cb_cooldown_ms: i64,
        native_cb_active: bool,
    ) -> DualLiqShadowSnapshot {
        let mut snap = self.snapshot(bar_close_ms);
        if snap.cond_dual_liq_60s {
            let next_until = bar_close_ms.saturating_add(cb_cooldown_ms);
            if next_until > self.shadow_blocked_until_ms {
                self.shadow_blocked_until_ms = next_until;
            }
        }
        snap.shadow_blocked_until_ms = self.shadow_blocked_until_ms;
        snap.shadow_would_block =
            snap.cond_dual_liq_60s || bar_close_ms < self.shadow_blocked_until_ms;
        snap.native_cb_active = native_cb_active;
        snap.shadow_led_native_cb = snap.cond_dual_liq_60s && !native_cb_active;
        if snap.shadow_led_native_cb {
            self.shadow_lead_count = self.shadow_lead_count.saturating_add(1);
        }
        snap.shadow_lead_count = self.shadow_lead_count;
        snap
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn venue_liquidation_side_alignment_enforces_bybit_inversion() {
        assert!(is_long_liquidation(
            LiquidationVenue::BinanceUsdm,
            RawLiquidationSide::Sell
        ));
        assert!(!is_long_liquidation(
            LiquidationVenue::BinanceUsdm,
            RawLiquidationSide::Buy
        ));
        assert!(is_long_liquidation(
            LiquidationVenue::BybitLinear,
            RawLiquidationSide::Buy
        ));
        assert!(!is_long_liquidation(
            LiquidationVenue::BybitLinear,
            RawLiquidationSide::Sell
        ));
    }

    #[test]
    fn rolling_60s_window_accumulates_expires_and_rejects_stale_or_invalid() {
        let mut tracker = DualLiqShadowTracker::default();
        let base_ms = 1_765_152_000_000_i64;

        // Invalid notionals are rejected cleanly.
        assert!(!tracker.record_liquidation(
            Some(0),
            LiquidationVenue::BinanceUsdm,
            RawLiquidationSide::Sell,
            0.0,
            base_ms
        ));
        assert!(!tracker.record_liquidation(
            Some(0),
            LiquidationVenue::BinanceUsdm,
            RawLiquidationSide::Sell,
            f64::NAN,
            base_ms
        ));
        assert!(!tracker.record_liquidation(
            Some(0),
            LiquidationVenue::BybitLinear,
            RawLiquidationSide::Buy,
            -10.0,
            base_ms
        ));

        // Short liquidations (forced buys) are ignored.
        assert!(!tracker.record_liquidation(
            Some(0),
            LiquidationVenue::BinanceUsdm,
            RawLiquidationSide::Buy,
            5_000_000.0,
            base_ms
        ));
        assert!(!tracker.record_liquidation(
            Some(0),
            LiquidationVenue::BybitLinear,
            RawLiquidationSide::Sell,
            5_000_000.0,
            base_ms
        ));

        // Aligned dual-venue long liquidations sum cleanly across Binance SELL + Bybit Buy.
        assert!(tracker.record_liquidation(
            Some(0),
            LiquidationVenue::BinanceUsdm,
            RawLiquidationSide::Sell,
            2_100_000.0,
            base_ms
        ));
        assert!(tracker.record_liquidation(
            Some(1),
            LiquidationVenue::BybitLinear,
            RawLiquidationSide::Buy,
            1_050_000.0,
            base_ms + 25_000
        ));
        // Out-of-universe symbol still counts toward market-wide cascade total.
        assert!(tracker.record_liquidation(
            None,
            LiquidationVenue::BinanceUsdm,
            RawLiquidationSide::Sell,
            250_000.0,
            base_ms + 30_000
        ));

        let snap = tracker.snapshot(base_ms + 40_000);
        assert!((snap.market_long_liq_60s_usd - 3_400_000.0).abs() < 1e-6);
        assert!(snap.cond_dual_liq_60s);
        assert_eq!(snap.suppressed_symbol_count, 2);
        assert_eq!(snap.max_symbol_idx, Some(0));
        assert!(tracker.symbol_would_suppress(0, base_ms + 40_000));
        assert!(tracker.symbol_would_suppress(1, base_ms + 40_000));
        assert!(!tracker.symbol_would_suppress(2, base_ms + 40_000));

        // At exact minute close (`base_ms + 60_000`, window `[base_sec..=base_sec+59]`),
        // the `base_ms` event is still in window; one second later (`base_ms + 61_000`) it expires.
        let snap_at_close = tracker.snapshot(base_ms + 60_000);
        assert!((snap_at_close.market_long_liq_60s_usd - 3_400_000.0).abs() < 1e-6);

        let snap_after_expiry = tracker.snapshot(base_ms + 61_000);
        assert!((snap_after_expiry.market_long_liq_60s_usd - 1_300_000.0).abs() < 1e-6);
        assert!(!snap_after_expiry.cond_dual_liq_60s);
        assert!(!tracker.symbol_would_suppress(0, base_ms + 61_000));
        assert!(tracker.symbol_would_suppress(1, base_ms + 61_000));

        // Stale event >= 64s behind latest_sec is ignored.
        assert!(!tracker.record_liquidation(
            Some(2),
            LiquidationVenue::BinanceUsdm,
            RawLiquidationSide::Sell,
            500_000.0,
            base_ms - 65_000
        ));

        // Large forward jump (>64s) clears all stale buckets.
        assert!(tracker.record_liquidation(
            Some(3),
            LiquidationVenue::BybitLinear,
            RawLiquidationSide::Buy,
            120_000.0,
            base_ms + 500_000
        ));
        let snap_jumped = tracker.snapshot(base_ms + 501_000);
        assert!((snap_jumped.market_long_liq_60s_usd - 120_000.0).abs() < 1e-6);
        assert_eq!(snap_jumped.long_events_recorded, 4);
        assert_eq!(snap_jumped.ignored_non_long_events, 2);
        assert_eq!(snap_jumped.ignored_stale_events, 1);
        assert_eq!(snap_jumped.ignored_invalid_events, 3);
    }

    #[test]
    fn minute_close_excludes_post_close_same_second_and_grace_window_events() {
        let mut tracker = DualLiqShadowTracker::default();
        let bar_close_ms = 1_765_152_060_000_i64;
        let cooldown_ms = 3_600_000_i64;

        // Event right at start of the closing minute (`bar_close_ms - 60_000`, sec = close_sec - 60).
        assert!(tracker.record_liquidation(
            Some(0),
            LiquidationVenue::BinanceUsdm,
            RawLiquidationSide::Sell,
            1_000_000.0,
            bar_close_ms - 60_000
        ));
        // Event at the very last millisecond inside the closing minute (`bar_close_ms - 1`).
        assert!(tracker.record_liquidation(
            Some(1),
            LiquidationVenue::BybitLinear,
            RawLiquidationSide::Buy,
            500_000.0,
            bar_close_ms - 1
        ));
        // Post-close events arrive BEFORE the late minute bar commits (within 1.5s grace window):
        // - exact boundary `bar_close_ms`
        // - same-second post-close `bar_close_ms + 500`
        // - next-second grace-window `bar_close_ms + 1_400`
        assert!(tracker.record_liquidation(
            Some(0),
            LiquidationVenue::BinanceUsdm,
            RawLiquidationSide::Sell,
            3_500_000.0,
            bar_close_ms
        ));
        assert!(tracker.record_liquidation(
            Some(0),
            LiquidationVenue::BinanceUsdm,
            RawLiquidationSide::Sell,
            3_500_000.0,
            bar_close_ms + 500
        ));
        assert!(tracker.record_liquidation(
            Some(0),
            LiquidationVenue::BybitLinear,
            RawLiquidationSide::Buy,
            3_500_000.0,
            bar_close_ms + 1_400
        ));

        // Minute-close evaluation at `bar_close_ms` MUST see ONLY the $1.5M pre-close events
        // (preserving sec = close_sec - 60 and strictly excluding all >= bar_close_ms events).
        let snap = tracker.evaluate_minute_close(bar_close_ms, cooldown_ms, false);
        assert!((snap.market_long_liq_60s_usd - 1_500_000.0).abs() < 1e-6);
        assert!(!snap.cond_dual_liq_60s);
        assert!(!snap.shadow_would_block);
        assert!(!snap.shadow_led_native_cb);
        assert_eq!(snap.shadow_lead_count, 0);

        // Next minute close (`bar_close_ms + 60_000`) cleanly captures the $10.5M events from [bar_close_ms, bar_close_ms + 60_000).
        let next_snap = tracker.evaluate_minute_close(bar_close_ms + 60_000, cooldown_ms, false);
        assert!((next_snap.market_long_liq_60s_usd - 10_500_000.0).abs() < 1e-6);
        assert!(next_snap.cond_dual_liq_60s);
        assert!(next_snap.shadow_led_native_cb);
        assert_eq!(next_snap.shadow_lead_count, 1);
    }

    #[test]
    fn subsecond_snapshot_excludes_in_progress_second_to_prevent_lookahead() {
        let mut tracker = DualLiqShadowTracker::default();
        let sec_60_ms = 60_000_i64;

        // Future event inside second 60 (`60_900`) recorded before sub-second query at `60_500`.
        assert!(tracker.record_liquidation(
            Some(0),
            LiquidationVenue::BinanceUsdm,
            RawLiquidationSide::Sell,
            3_500_000.0,
            sec_60_ms + 900
        ));

        // Sub-second query at `60_500` MUST NOT see `60_900` (only completed seconds `0..=59`).
        let snap_mid = tracker.snapshot(sec_60_ms + 500);
        assert_eq!(snap_mid.market_long_liq_60s_usd, 0.0);
        assert!(!snap_mid.cond_dual_liq_60s);
        assert!(!tracker.symbol_would_suppress(0, sec_60_ms + 500));

        // Once second 60 completes (`61_000`), the $3.5M event becomes strictly PIT-visible.
        let snap_done = tracker.snapshot(sec_60_ms + 1_000);
        assert!((snap_done.market_long_liq_60s_usd - 3_500_000.0).abs() < 1e-6);
        assert!(snap_done.cond_dual_liq_60s);
        assert!(tracker.symbol_would_suppress(0, sec_60_ms + 1_000));
    }

    #[test]
    fn minute_close_tracks_shadow_cooldown_and_native_cb_lead() {
        let mut tracker = DualLiqShadowTracker::default();
        let bar_close_ms = 1_765_152_060_000_i64;
        let cooldown_ms = 3_600_000_i64;

        assert!(tracker.record_liquidation(
            Some(0),
            LiquidationVenue::BinanceUsdm,
            RawLiquidationSide::Sell,
            3_420_000.0,
            bar_close_ms - 10_000
        ));

        // If native CB is already active (fresh or in cooldown), shadow MUST NOT claim lead.
        let s_during_native = tracker.evaluate_minute_close(bar_close_ms, cooldown_ms, true);
        assert!(s_during_native.cond_dual_liq_60s);
        assert!(s_during_native.native_cb_active);
        assert!(!s_during_native.shadow_led_native_cb);
        assert_eq!(s_during_native.shadow_lead_count, 0);

        // Fresh cascade later when native CB is inactive -> records shadow lead.
        let later_close_ms = bar_close_ms + cooldown_ms + 60_000;
        assert!(tracker.record_liquidation(
            Some(0),
            LiquidationVenue::BinanceUsdm,
            RawLiquidationSide::Sell,
            3_420_000.0,
            later_close_ms - 10_000
        ));
        let s1 = tracker.evaluate_minute_close(later_close_ms, cooldown_ms, false);
        assert!(s1.cond_dual_liq_60s);
        assert!(s1.shadow_would_block);
        assert!(!s1.native_cb_active);
        assert!(s1.shadow_led_native_cb);
        assert_eq!(s1.shadow_lead_count, 1);
        assert_eq!(s1.shadow_blocked_until_ms, later_close_ms + cooldown_ms);

        // 20 minutes later, rolling 60s liquidations are $0, yet shadow cooldown remains active.
        let s2 = tracker.evaluate_minute_close(later_close_ms + 1_200_000, cooldown_ms, false);
        assert!(!s2.cond_dual_liq_60s);
        assert!(s2.shadow_would_block);
        assert!(!s2.shadow_led_native_cb);
        assert_eq!(s2.shadow_lead_count, 1);

        // After 60-minute cooldown expires, shadow_would_block clears.
        let s3 = tracker.evaluate_minute_close(later_close_ms + cooldown_ms, cooldown_ms, false);
        assert!(!s3.shadow_would_block);
    }
}
