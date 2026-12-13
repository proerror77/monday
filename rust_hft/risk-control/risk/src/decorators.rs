//! Composable fail-closed pre-trade risk decorators.
//!
//! All concrete risk managers and decorators implement the single canonical
//! `ports::RiskManager::review_envelopes_with_venue_specs` entrypoint.

use std::collections::{HashMap, HashSet};

use hft_core::{AssetClass, ProductType, Quantity, Side, TimeInForce, VenueId};
use ports::{
    intent_has_required_tokenized_compliance, AccountView, OrderIntent, OrderIntentEnvelope,
    RiskManager, RiskReviewContext, VenueSpec,
};
use rust_decimal::Decimal;
use tracing::{debug, info, warn};

use crate::default_risk_manager::{RiskClock, SystemClock};
use crate::exposure_projection::ExposureProjector;
use crate::fast_hash::{FnvHashMap, FnvHashSet};

/// Code-owned attestation source identity for tokenized securities.
pub const BINANCE_BSTOCKS_EVIDENCE_SOURCE: &str = "licensed-reference-feed";

/// Account-level risk reviewer whose net-position checks must be paired with
/// `ProjectedExposureRiskManager` before admitting orders in `Engine`.
pub trait AccountRiskReviewer: RiskManager {
    fn review_account_envelopes(
        &mut self,
        envelopes: Vec<OrderIntentEnvelope>,
        account: &AccountView,
        venue_specs: &HashMap<VenueId, VenueSpec>,
    ) -> Vec<OrderIntentEnvelope>;
}

pub(crate) fn resolve_venue_spec<'a>(
    intent: &OrderIntent,
    venue_specs: &'a HashMap<VenueId, VenueSpec>,
) -> Option<&'a VenueSpec> {
    if let Some(target_venue) = intent.target_venue {
        venue_specs.get(&target_venue)
    } else {
        venue_specs.values().next()
    }
}

#[derive(Default)]
struct ProjectionScratch {
    projector: ExposureProjector,
    non_passive_projector: ExposureProjector,
    filled_symbols: FnvHashSet<hft_core::Symbol>,
    active_non_passive_symbols: FnvHashSet<hft_core::Symbol>,
    active_passive_symbol_qty: FnvHashMap<hft_core::Symbol, Decimal>,
}

/// Enforces batch exposure on `venue + product + symbol` identities before account views can
/// net same-named instruments across venues, then delegates equity/loss/rate checks to the
/// underlying account reviewer against the real `Portfolio`.
pub struct ProjectedExposureRiskManager {
    base_risk_manager: Box<dyn AccountRiskReviewer>,
    max_position_per_symbol: Decimal,
    max_global_notional: Decimal,
    max_concurrent_positions: Option<usize>,
    max_pending_order_notional: Option<Decimal>,
    scratch: ProjectionScratch,
}

impl ProjectedExposureRiskManager {
    pub fn new(
        base_risk_manager: Box<dyn AccountRiskReviewer>,
        max_position_per_symbol: Decimal,
        max_global_notional: Decimal,
    ) -> Self {
        Self {
            base_risk_manager,
            max_position_per_symbol,
            max_global_notional,
            max_concurrent_positions: None,
            max_pending_order_notional: None,
            scratch: ProjectionScratch::default(),
        }
    }

    pub fn with_max_concurrent_positions(
        mut self,
        max_concurrent_positions: Option<usize>,
    ) -> Self {
        self.max_concurrent_positions = max_concurrent_positions;
        self
    }

    pub fn with_max_pending_order_notional(
        mut self,
        max_pending_order_notional: Option<Decimal>,
    ) -> Self {
        self.max_pending_order_notional = max_pending_order_notional;
        self
    }

    pub fn filter_envelopes(
        &self,
        envelopes: Vec<OrderIntentEnvelope>,
        exposure_account: &AccountView,
    ) -> Vec<OrderIntentEnvelope> {
        let mut scratch = ProjectionScratch::default();
        self.filter_envelopes_with_scratch(
            envelopes,
            exposure_account,
            exposure_account,
            &[],
            &mut scratch,
        )
    }

    #[cfg(test)]
    fn filter_envelopes_with_context(
        &self,
        envelopes: Vec<OrderIntentEnvelope>,
        exposure_account: &AccountView,
        real_account: &AccountView,
        pending_exposure: &[ports::PendingRiskExposure],
    ) -> Vec<OrderIntentEnvelope> {
        let mut scratch = ProjectionScratch::default();
        self.filter_envelopes_with_scratch(
            envelopes,
            exposure_account,
            real_account,
            pending_exposure,
            &mut scratch,
        )
    }

    fn filter_envelopes_with_scratch(
        &self,
        envelopes: Vec<OrderIntentEnvelope>,
        exposure_account: &AccountView,
        real_account: &AccountView,
        pending_exposure: &[ports::PendingRiskExposure],
        scratch: &mut ProjectionScratch,
    ) -> Vec<OrderIntentEnvelope> {
        if envelopes.is_empty() {
            return Vec::new();
        }
        if pending_exposure.is_empty() && !std::ptr::eq(exposure_account, real_account) {
            scratch.projector.reset_from_account(exposure_account);
        } else {
            scratch.projector.reset_from_account(real_account);
        }
        let track_concurrency = self.max_concurrent_positions.is_some();
        scratch.filled_symbols.clear();
        scratch.active_non_passive_symbols.clear();
        if track_concurrency {
            for (sym, pos) in &real_account.positions {
                if pos.quantity.0 != Decimal::ZERO {
                    scratch.filled_symbols.insert(sym.clone());
                    scratch.active_non_passive_symbols.insert(sym.clone());
                }
            }
        }
        let track_passive_cap = self.max_pending_order_notional.is_some();
        if track_passive_cap {
            scratch
                .non_passive_projector
                .reset_from_account(real_account);
        }
        let mut active_passive_pending_notional = Decimal::ZERO;
        scratch.active_passive_symbol_qty.clear();
        let mut pending_accounting_valid = true;

        if pending_exposure.is_empty() {
            if track_concurrency
                && !track_passive_cap
                && !std::ptr::eq(exposure_account, real_account)
            {
                for (sym, pos) in &exposure_account.positions {
                    if pos.quantity.0 != Decimal::ZERO {
                        scratch.active_non_passive_symbols.insert(sym.clone());
                    }
                }
            }
        } else {
            for pending in pending_exposure {
                // Resting reduce_only closing orders can only reduce existing filled inventory;
                // exclude them from opening notional, passive pending budget, and symbol caps.
                if pending.reduce_only {
                    continue;
                }
                if scratch.projector.reserve_pending(pending).is_err() {
                    pending_accounting_valid = false;
                    break;
                }
                if pending.is_passive_post_only {
                    if !pending.cancel_requested && track_passive_cap {
                        if pending.notional <= Decimal::ZERO || pending.quantity.0 <= Decimal::ZERO
                        {
                            pending_accounting_valid = false;
                            break;
                        }
                        let Some(next_notional) =
                            active_passive_pending_notional.checked_add(pending.notional)
                        else {
                            pending_accounting_valid = false;
                            break;
                        };
                        active_passive_pending_notional = next_notional;
                        if let Some(entry) =
                            scratch.active_passive_symbol_qty.get_mut(&pending.symbol)
                        {
                            let Some(next_qty) = entry.checked_add(pending.quantity.0) else {
                                pending_accounting_valid = false;
                                break;
                            };
                            *entry = next_qty;
                        } else {
                            scratch
                                .active_passive_symbol_qty
                                .insert(pending.symbol.clone(), pending.quantity.0);
                        }
                    }
                } else {
                    if track_concurrency && pending.quantity.0 != Decimal::ZERO {
                        scratch
                            .active_non_passive_symbols
                            .insert(pending.symbol.clone());
                    }
                    if track_passive_cap
                        && scratch
                            .non_passive_projector
                            .reserve_pending(pending)
                            .is_err()
                    {
                        pending_accounting_valid = false;
                        break;
                    }
                }
            }
        }

        let mut approved = Vec::with_capacity(envelopes.len());
        for envelope in envelopes {
            if envelope.lifecycle.reduce_only {
                let current_qty = real_account
                    .positions
                    .get(&envelope.intent.symbol)
                    .map(|p| p.quantity.0)
                    .unwrap_or(Decimal::ZERO);
                let opposite_side = (current_qty > Decimal::ZERO
                    && envelope.intent.side == Side::Sell)
                    || (current_qty < Decimal::ZERO && envelope.intent.side == Side::Buy);
                if current_qty != Decimal::ZERO
                    && opposite_side
                    && envelope.intent.quantity.0 > Decimal::ZERO
                    && envelope.intent.quantity.0 <= current_qty.abs()
                {
                    approved.push(envelope);
                } else {
                    warn!(
                        symbol = %envelope.intent.symbol,
                        current_qty = %current_qty,
                        side = ?envelope.intent.side,
                        qty = %envelope.intent.quantity.0,
                        "reduce_only 订单不满足严格平仓条件，拒绝"
                    );
                }
                continue;
            }

            let is_passive_post_only = envelope.intent.time_in_force == TimeInForce::PostOnly;
            if let Some(cap) = self.max_concurrent_positions {
                let symbol_set = if is_passive_post_only {
                    &scratch.filled_symbols
                } else {
                    &scratch.active_non_passive_symbols
                };
                if !symbol_set.contains(&envelope.intent.symbol) && symbol_set.len() >= cap {
                    warn!(
                        symbol = %envelope.intent.symbol,
                        active = symbol_set.len(),
                        cap,
                        passive_post_only = is_passive_post_only,
                        "超过最大并发持仓品种数，拒绝新开仓订单意图"
                    );
                    continue;
                }
            }

            if is_passive_post_only {
                if let Some(pending_cap) = self.max_pending_order_notional {
                    if !pending_accounting_valid || pending_cap <= Decimal::ZERO {
                        warn!(
                            symbol = %envelope.intent.symbol,
                            "被动挂单敞口状态或限额无效，fail-closed 拒绝订单意图"
                        );
                        continue;
                    }
                    let Some(order_price) = envelope
                        .intent
                        .price
                        .map(|p| p.0)
                        .filter(|p| *p > Decimal::ZERO)
                    else {
                        warn!(symbol = %envelope.intent.symbol, "被动挂单缺少有效价格，拒绝订单意图");
                        continue;
                    };
                    let order_qty = envelope.intent.quantity.0;
                    if order_qty <= Decimal::ZERO {
                        continue;
                    }
                    let Some(order_notional) = order_price.checked_mul(order_qty) else {
                        continue;
                    };
                    let Some(next_passive_notional) =
                        active_passive_pending_notional.checked_add(order_notional)
                    else {
                        continue;
                    };
                    if next_passive_notional > pending_cap {
                        warn!(
                            symbol = %envelope.intent.symbol,
                            next_passive_notional = %next_passive_notional,
                            pending_cap = %pending_cap,
                            "被动挂单总名义价值超过 max_pending_order_notional 限额"
                        );
                        continue;
                    }
                    let Ok(projected_filled) =
                        scratch.non_passive_projector.peek_project(&envelope.intent)
                    else {
                        warn!(symbol = %envelope.intent.symbol, "被动挂单无法投影至持仓敞口，拒绝订单意图");
                        continue;
                    };
                    let existing_passive_qty = scratch
                        .active_passive_symbol_qty
                        .get(&envelope.intent.symbol)
                        .copied()
                        .unwrap_or(Decimal::ZERO);
                    let Some(total_symbol_qty) = projected_filled
                        .symbol_gross_quantity
                        .checked_add(existing_passive_qty)
                    else {
                        continue;
                    };
                    if total_symbol_qty > self.max_position_per_symbol
                        || projected_filled.gross_notional > self.max_global_notional
                    {
                        warn!(
                            symbol = %envelope.intent.symbol,
                            projected_filled_notional = %projected_filled.gross_notional,
                            max_global_notional = %self.max_global_notional,
                            "被动挂单叠加已成交持仓超过全局或单品种限额"
                        );
                        continue;
                    }
                    active_passive_pending_notional = next_passive_notional;
                    if let Some(entry) = scratch
                        .active_passive_symbol_qty
                        .get_mut(&envelope.intent.symbol)
                    {
                        *entry += order_qty;
                    } else {
                        scratch
                            .active_passive_symbol_qty
                            .insert(envelope.intent.symbol.clone(), order_qty);
                    }
                    approved.push(envelope);
                    continue;
                }
            }

            if !pending_accounting_valid {
                warn!(
                    symbol = %envelope.intent.symbol,
                    "待成交敞口状态无效，fail-closed 拒绝订单意图"
                );
                continue;
            }
            match scratch.projector.try_project_within_limits(
                &envelope.intent,
                self.max_position_per_symbol,
                self.max_global_notional,
            ) {
                Err(_) => {
                    warn!(symbol = %envelope.intent.symbol, "全局敞口无法投影，拒绝订单意图");
                    continue;
                }
                Ok(false) => {
                    warn!(symbol = %envelope.intent.symbol, "跨 venue projected exposure 超过全局限额");
                    continue;
                }
                Ok(true) => {}
            }
            if !is_passive_post_only {
                if track_concurrency {
                    scratch
                        .active_non_passive_symbols
                        .insert(envelope.intent.symbol.clone());
                }
                if track_passive_cap {
                    let _ = scratch.non_passive_projector.project(&envelope.intent);
                }
            }
            approved.push(envelope);
        }
        approved
    }
}

impl RiskManager for ProjectedExposureRiskManager {
    fn review_envelopes_with_venue_specs(
        &mut self,
        envelopes: Vec<OrderIntentEnvelope>,
        context: RiskReviewContext<'_>,
        venue_specs: &HashMap<VenueId, VenueSpec>,
    ) -> Vec<OrderIntentEnvelope> {
        let mut scratch = std::mem::take(&mut self.scratch);
        let filtered = self.filter_envelopes_with_scratch(
            envelopes,
            context.exposure,
            context.account,
            context.pending_exposure,
            &mut scratch,
        );
        self.scratch = scratch;
        // Only the exposure gate consumes the gross projection. Equity and loss controls
        // must use the real Portfolio, even while unresolved orders reserve the whole budget.
        self.base_risk_manager
            .review_account_envelopes(filtered, context.account, venue_specs)
    }

    fn on_execution_event(&mut self, event: &ports::ExecutionEvent) {
        self.base_risk_manager.on_execution_event(event)
    }

    fn on_account_update(
        &mut self,
        account: &AccountView,
        realized_pnl_delta: Decimal,
        timestamp: hft_core::Timestamp,
    ) {
        self.base_risk_manager
            .on_account_update(account, realized_pnl_delta, timestamp);
    }

    fn on_unsent_intent_rejection(&mut self, reason: &str, timestamp: hft_core::Timestamp) {
        self.base_risk_manager
            .on_unsent_intent_rejection(reason, timestamp);
    }

    fn on_order_rejection_with_context(
        &mut self,
        reason: &str,
        context: &ports::SubmitRejectContext,
        is_unsent: bool,
    ) -> ports::RejectEscalationOutcome {
        self.base_risk_manager
            .on_order_rejection_with_context(reason, context, is_unsent)
    }

    fn on_order_accepted_or_filled(
        &mut self,
        venue: Option<VenueId>,
        symbol: &hft_core::Symbol,
        side: Side,
        timestamp: hft_core::Timestamp,
    ) {
        self.base_risk_manager
            .on_order_accepted_or_filled(venue, symbol, side, timestamp);
    }

    fn update_market_data_timestamp(
        &mut self,
        symbol: &hft_core::Symbol,
        timestamp_us: hft_core::Timestamp,
    ) {
        self.base_risk_manager
            .update_market_data_timestamp(symbol, timestamp_us);
    }

    fn emergency_stop(&mut self) -> Result<(), hft_core::HftError> {
        self.base_risk_manager.emergency_stop()
    }

    fn get_risk_metrics(&self) -> HashMap<String, Decimal> {
        self.base_risk_manager.get_risk_metrics()
    }

    fn should_halt_trading(&self, account: &AccountView) -> bool {
        self.base_risk_manager.should_halt_trading(account)
    }

    fn risk_metrics(&self) -> ports::RiskMetrics {
        self.base_risk_manager.risk_metrics()
    }

    fn update_config(&mut self, update: ports::RiskConfigUpdate) -> Result<(), hft_core::HftError> {
        self.base_risk_manager.update_config(update)
    }

    fn get_config_snapshot(&self) -> ports::RiskConfigSnapshot {
        self.base_risk_manager.get_config_snapshot()
    }
}

/// Fail-closed policy limits for tokenized securities.
#[derive(Debug, Clone)]
pub struct TokenizedSecuritiesPolicy {
    pub allow_trading: bool,
    pub evidence_max_age_us: u64,
    pub max_notional_per_symbol: Decimal,
    pub max_asset_class_notional: Decimal,
    pub min_top_depth_usd: Decimal,
    pub max_spread_bps: Decimal,
    pub freeze_on_corporate_action: bool,
    pub restricted_jurisdictions: Vec<String>,
}

impl Default for TokenizedSecuritiesPolicy {
    fn default() -> Self {
        Self {
            allow_trading: false,
            evidence_max_age_us: 0,
            max_notional_per_symbol: Decimal::ZERO,
            max_asset_class_notional: Decimal::ZERO,
            min_top_depth_usd: Decimal::ZERO,
            max_spread_bps: Decimal::ZERO,
            freeze_on_corporate_action: true,
            restricted_jurisdictions: vec!["US".to_string()],
        }
    }
}

/// Fail-closed runtime attestation gate for tokenized securities.
pub struct TokenizedSecuritiesRiskManager<C: RiskClock = SystemClock> {
    base_risk_manager: Box<dyn RiskManager>,
    config: TokenizedSecuritiesPolicy,
    clock: C,
}

impl TokenizedSecuritiesRiskManager<SystemClock> {
    pub fn new(base_risk_manager: Box<dyn RiskManager>, config: TokenizedSecuritiesPolicy) -> Self {
        Self::with_clock(base_risk_manager, config, SystemClock)
    }
}

impl<C: RiskClock> TokenizedSecuritiesRiskManager<C> {
    pub fn with_clock(
        base_risk_manager: Box<dyn RiskManager>,
        config: TokenizedSecuritiesPolicy,
        clock: C,
    ) -> Self {
        Self {
            base_risk_manager,
            config,
            clock,
        }
    }

    fn is_tokenized(intent: &OrderIntent) -> bool {
        matches!(intent.asset_class, AssetClass::TokenizedSecurity)
            || matches!(intent.product_type, ProductType::TokenizedSecuritySpot)
    }

    fn filter_envelopes(
        &self,
        envelopes: Vec<OrderIntentEnvelope>,
        account: &AccountView,
        pending: &[ports::PendingRiskExposure],
    ) -> Vec<OrderIntentEnvelope> {
        let mut filtered = Vec::with_capacity(envelopes.len());
        let mut pending_symbol_notionals = HashMap::new();
        let mut pending_asset_class_notional = Decimal::ZERO;
        for exposure in pending {
            if matches!(exposure.asset_class, AssetClass::TokenizedSecurity)
                || matches!(exposure.product_type, ProductType::TokenizedSecuritySpot)
            {
                if exposure.notional <= Decimal::ZERO {
                    return Vec::new();
                }
                let symbol_total = pending_symbol_notionals
                    .entry(exposure.symbol.clone())
                    .or_insert(Decimal::ZERO);
                let Some(next_symbol) = symbol_total.checked_add(exposure.notional) else {
                    return Vec::new();
                };
                let Some(next_asset_class) =
                    pending_asset_class_notional.checked_add(exposure.notional)
                else {
                    return Vec::new();
                };
                *symbol_total = next_symbol;
                pending_asset_class_notional = next_asset_class;
            }
        }
        let mut account_asset_class_notional = None;

        for mut envelope in envelopes {
            if !Self::is_tokenized(&envelope.intent) {
                if intent_has_required_tokenized_compliance(&envelope.intent) {
                    filtered.push(envelope);
                }
                continue;
            }

            let pending_symbol_notional = pending_symbol_notionals
                .get(&envelope.intent.symbol)
                .copied()
                .unwrap_or(Decimal::ZERO);
            if let Some((notional, attested_asset_class_notional)) = self.admit_tokenized_intent(
                &mut envelope.intent,
                account,
                pending_symbol_notional,
                pending_asset_class_notional,
                account_asset_class_notional,
            ) {
                *pending_symbol_notionals
                    .entry(envelope.intent.symbol.clone())
                    .or_insert(Decimal::ZERO) += notional;
                pending_asset_class_notional += notional;
                account_asset_class_notional = Some(attested_asset_class_notional);
                filtered.push(envelope);
            }
        }

        filtered
    }

    fn admit_tokenized_intent(
        &self,
        intent: &mut OrderIntent,
        account: &AccountView,
        pending_symbol_notional: Decimal,
        pending_asset_class_notional: Decimal,
        expected_account_asset_class_notional: Option<Decimal>,
    ) -> Option<(Decimal, Decimal)> {
        match self.runtime_attestation_context(
            intent,
            account,
            pending_symbol_notional,
            pending_asset_class_notional,
            expected_account_asset_class_notional,
        ) {
            Ok((context, notional, attested_asset_class_notional)) => {
                intent.compliance_context = context;
                Some((notional, attested_asset_class_notional))
            }
            Err(reason) => {
                warn!(
                    symbol = %intent.symbol,
                    %reason,
                    "证券 token 运行时证明不足，拒绝意图"
                );
                None
            }
        }
    }

    fn runtime_attestation_context(
        &self,
        intent: &OrderIntent,
        account: &AccountView,
        pending_symbol_notional: Decimal,
        pending_asset_class_notional: Decimal,
        expected_account_asset_class_notional: Option<Decimal>,
    ) -> Result<(hft_core::ComplianceContext, Decimal, Decimal), &'static str> {
        if !self.config.allow_trading {
            return Err("tokenized trading is disabled");
        }
        if !self.config.freeze_on_corporate_action {
            return Err("corporate-action freeze is not enabled");
        }
        if self.config.evidence_max_age_us == 0
            || self.config.max_notional_per_symbol <= Decimal::ZERO
            || self.config.max_asset_class_notional <= Decimal::ZERO
            || self.config.min_top_depth_usd <= Decimal::ZERO
            || self.config.max_spread_bps <= Decimal::ZERO
        {
            return Err("tokenized risk limits are not configured");
        }
        if intent.asset_class != AssetClass::TokenizedSecurity
            || intent.product_type != ProductType::TokenizedSecuritySpot
            || intent.target_venue != Some(VenueId::BINANCE_TOKENIZED_SECURITIES)
        {
            return Err("intent is not a Binance tokenized-security spot order");
        }

        let account_id = account
            .account_id
            .as_ref()
            .ok_or("runtime account identity is missing")?;
        let attestation_key = hft_core::InstrumentKey::tokenized_security_spot(
            intent.symbol.clone(),
            VenueId::BINANCE_TOKENIZED_SECURITIES,
        );
        let attestation = account
            .tokenized_securities_attestations
            .get(&attestation_key)
            .ok_or("runtime tokenized attestation is missing")?;
        if attestation.account_id != *account_id {
            return Err("attestation account does not match runtime account");
        }
        if attestation.venue != VenueId::BINANCE_TOKENIZED_SECURITIES
            || attestation.product_type != ProductType::TokenizedSecuritySpot
            || attestation.symbol != intent.symbol
        {
            return Err("attestation scope does not match intent");
        }
        if attestation.source_id != BINANCE_BSTOCKS_EVIDENCE_SOURCE {
            return Err("attestation source is not approved");
        }

        let now = self.clock.now_us();
        if attestation.observed_at > now
            || now.saturating_sub(attestation.observed_at) > self.config.evidence_max_age_us
        {
            return Err("attestation is stale or future dated");
        }

        let jurisdiction = attestation
            .jurisdiction
            .as_deref()
            .map(str::trim)
            .filter(|jurisdiction| !jurisdiction.is_empty())
            .ok_or("attestation jurisdiction is unknown")?;
        if self
            .config
            .restricted_jurisdictions
            .iter()
            .any(|restricted| restricted.trim().eq_ignore_ascii_case(jurisdiction))
        {
            return Err("attestation jurisdiction is restricted");
        }
        if attestation
            .account_capability
            .jurisdiction
            .as_deref()
            .map(str::trim)
            != Some(jurisdiction)
        {
            return Err("account jurisdiction does not match attestation");
        }
        let kyc_level = attestation
            .account_capability
            .kyc_level
            .as_deref()
            .unwrap_or_default();
        if !attestation.account_eligible
            || !attestation
                .account_capability
                .can_trade_tokenized_securities
            || kyc_level.trim().is_empty()
        {
            return Err("account is not eligible for tokenized trading");
        }
        if attestation.corporate_action_active {
            return Err("corporate action is active");
        }
        if attestation.top_depth_usd < self.config.min_top_depth_usd {
            return Err("top-of-book depth is insufficient");
        }
        if attestation.spread_bps < Decimal::ZERO
            || attestation.spread_bps > self.config.max_spread_bps
        {
            return Err("spread is too wide");
        }
        if attestation.account_symbol_notional < Decimal::ZERO
            || attestation.account_asset_class_notional < Decimal::ZERO
        {
            return Err("reconciled tokenized exposure is invalid");
        }
        if attestation.account_asset_class_notional < attestation.account_symbol_notional {
            return Err("tokenized asset-class exposure is inconsistent");
        }
        if let Some(expected) = expected_account_asset_class_notional {
            if attestation.account_asset_class_notional != expected {
                return Err("tokenized asset-class exposure is inconsistent");
            }
        }

        let price = intent
            .price
            .ok_or("tokenized admission requires a priced order")?
            .0;
        if price <= Decimal::ZERO || intent.quantity.0 <= Decimal::ZERO {
            return Err("tokenized admission requires positive price and quantity");
        }
        let notional = price * intent.quantity.0;
        let projected_symbol_notional =
            attestation.account_symbol_notional + pending_symbol_notional + notional;
        let projected_asset_class_notional =
            attestation.account_asset_class_notional + pending_asset_class_notional + notional;
        if projected_symbol_notional > self.config.max_notional_per_symbol
            || projected_asset_class_notional > self.config.max_asset_class_notional
        {
            return Err("order exceeds tokenized notional limit");
        }

        Ok((
            hft_core::ComplianceContext {
                jurisdiction: Some(jurisdiction.to_string()),
                eligibility_confirmed: true,
                allow_tokenized_securities: true,
                top_depth_usd: Some(attestation.top_depth_usd),
                spread_bps: Some(attestation.spread_bps),
                corporate_action_active: Some(false),
                evidence_source: Some(attestation.source_id.clone()),
                evidence_venue: Some(attestation.venue),
                evidence_observed_at: Some(attestation.observed_at),
                ..Default::default()
            },
            notional,
            attestation.account_asset_class_notional,
        ))
    }
}

impl<C: RiskClock> RiskManager for TokenizedSecuritiesRiskManager<C> {
    fn review_envelopes_with_venue_specs(
        &mut self,
        envelopes: Vec<OrderIntentEnvelope>,
        context: RiskReviewContext<'_>,
        venue_specs: &HashMap<VenueId, VenueSpec>,
    ) -> Vec<OrderIntentEnvelope> {
        let filtered = self.filter_envelopes(envelopes, context.account, context.pending_exposure);
        self.base_risk_manager
            .review_envelopes_with_venue_specs(filtered, context, venue_specs)
    }

    fn on_execution_event(&mut self, event: &ports::ExecutionEvent) {
        self.base_risk_manager.on_execution_event(event)
    }

    fn on_account_update(
        &mut self,
        account: &AccountView,
        realized_pnl_delta: Decimal,
        timestamp: hft_core::Timestamp,
    ) {
        self.base_risk_manager
            .on_account_update(account, realized_pnl_delta, timestamp);
    }

    fn on_unsent_intent_rejection(&mut self, reason: &str, timestamp: hft_core::Timestamp) {
        self.base_risk_manager
            .on_unsent_intent_rejection(reason, timestamp);
    }

    fn on_order_rejection_with_context(
        &mut self,
        reason: &str,
        context: &ports::SubmitRejectContext,
        is_unsent: bool,
    ) -> ports::RejectEscalationOutcome {
        self.base_risk_manager
            .on_order_rejection_with_context(reason, context, is_unsent)
    }

    fn on_order_accepted_or_filled(
        &mut self,
        venue: Option<VenueId>,
        symbol: &hft_core::Symbol,
        side: Side,
        timestamp: hft_core::Timestamp,
    ) {
        self.base_risk_manager
            .on_order_accepted_or_filled(venue, symbol, side, timestamp);
    }

    fn update_market_data_timestamp(
        &mut self,
        symbol: &hft_core::Symbol,
        timestamp_us: hft_core::Timestamp,
    ) {
        self.base_risk_manager
            .update_market_data_timestamp(symbol, timestamp_us);
    }

    fn emergency_stop(&mut self) -> Result<(), hft_core::HftError> {
        self.base_risk_manager.emergency_stop()
    }

    fn get_risk_metrics(&self) -> HashMap<String, Decimal> {
        self.base_risk_manager.get_risk_metrics()
    }

    fn should_halt_trading(&self, account: &AccountView) -> bool {
        self.base_risk_manager.should_halt_trading(account)
    }

    fn risk_metrics(&self) -> ports::RiskMetrics {
        self.base_risk_manager.risk_metrics()
    }

    fn update_config(&mut self, update: ports::RiskConfigUpdate) -> Result<(), hft_core::HftError> {
        self.base_risk_manager.update_config(update)
    }

    fn get_config_snapshot(&self) -> ports::RiskConfigSnapshot {
        self.base_risk_manager.get_config_snapshot()
    }
}

/// Per-strategy quantity/notional clamps applied before global risk review.
#[derive(Debug, Clone, Default)]
pub struct StrategyOverrideLimits {
    pub max_position: Option<Decimal>,
    pub max_notional: Option<Decimal>,
}

/// Strategy-aware risk manager wrapper that applies per-strategy quantity and notional caps.
pub struct StrategyAwareRiskManager {
    base_risk_manager: Box<dyn RiskManager>,
    strategy_overrides: HashMap<String, StrategyOverrideLimits>,
}

impl StrategyAwareRiskManager {
    pub fn new(
        base_risk_manager: Box<dyn RiskManager>,
        strategy_overrides: HashMap<String, StrategyOverrideLimits>,
    ) -> Self {
        info!(
            "创建策略感知风控管理器，包含 {} 个策略覆盖配置",
            strategy_overrides.len()
        );
        Self {
            base_risk_manager,
            strategy_overrides,
        }
    }

    fn apply_override(&self, intent: &mut OrderIntent) {
        let Some(overrides) = self.strategy_overrides.get(&intent.strategy_id) else {
            return;
        };
        debug!("应用策略 '{}' 的风控覆盖配置", intent.strategy_id);
        if let Some(max_position) = &overrides.max_position {
            if intent.quantity.0 > *max_position {
                warn!(
                    "策略 {} 订单数量 {} 超过策略限额 {}，调整至限额内",
                    intent.strategy_id, intent.quantity.0, max_position
                );
                intent.quantity = Quantity(*max_position);
            }
        }
        if let Some(max_notional) = &overrides.max_notional {
            if let Some(price) = &intent.price {
                let notional = price.0 * intent.quantity.0;
                if notional > *max_notional && price.0 > Decimal::ZERO {
                    let adjusted_qty = Quantity(*max_notional / price.0);
                    warn!(
                        "策略 {} 订单名义价值 {} 超过策略限额 {}，数量调整为 {}",
                        intent.strategy_id, notional, max_notional, adjusted_qty.0
                    );
                    intent.quantity = adjusted_qty;
                }
            }
        }
    }
}

impl RiskManager for StrategyAwareRiskManager {
    fn review_envelopes_with_venue_specs(
        &mut self,
        mut envelopes: Vec<OrderIntentEnvelope>,
        context: RiskReviewContext<'_>,
        venue_specs: &HashMap<VenueId, VenueSpec>,
    ) -> Vec<OrderIntentEnvelope> {
        for envelope in &mut envelopes {
            if !envelope.lifecycle.reduce_only {
                self.apply_override(&mut envelope.intent);
            }
        }
        self.base_risk_manager
            .review_envelopes_with_venue_specs(envelopes, context, venue_specs)
    }

    fn on_execution_event(&mut self, event: &ports::ExecutionEvent) {
        self.base_risk_manager.on_execution_event(event)
    }

    fn on_account_update(
        &mut self,
        account: &AccountView,
        realized_pnl_delta: Decimal,
        timestamp: hft_core::Timestamp,
    ) {
        self.base_risk_manager
            .on_account_update(account, realized_pnl_delta, timestamp);
    }

    fn on_unsent_intent_rejection(&mut self, reason: &str, timestamp: hft_core::Timestamp) {
        self.base_risk_manager
            .on_unsent_intent_rejection(reason, timestamp);
    }

    fn on_order_rejection_with_context(
        &mut self,
        reason: &str,
        context: &ports::SubmitRejectContext,
        is_unsent: bool,
    ) -> ports::RejectEscalationOutcome {
        self.base_risk_manager
            .on_order_rejection_with_context(reason, context, is_unsent)
    }

    fn on_order_accepted_or_filled(
        &mut self,
        venue: Option<VenueId>,
        symbol: &hft_core::Symbol,
        side: Side,
        timestamp: hft_core::Timestamp,
    ) {
        self.base_risk_manager
            .on_order_accepted_or_filled(venue, symbol, side, timestamp);
    }

    fn update_market_data_timestamp(
        &mut self,
        symbol: &hft_core::Symbol,
        timestamp_us: hft_core::Timestamp,
    ) {
        self.base_risk_manager
            .update_market_data_timestamp(symbol, timestamp_us);
    }

    fn emergency_stop(&mut self) -> Result<(), hft_core::HftError> {
        self.base_risk_manager.emergency_stop()
    }

    fn get_risk_metrics(&self) -> HashMap<String, Decimal> {
        self.base_risk_manager.get_risk_metrics()
    }

    fn should_halt_trading(&self, account: &AccountView) -> bool {
        self.base_risk_manager.should_halt_trading(account)
    }

    fn risk_metrics(&self) -> ports::RiskMetrics {
        self.base_risk_manager.risk_metrics()
    }

    fn update_config(&mut self, update: ports::RiskConfigUpdate) -> Result<(), hft_core::HftError> {
        self.base_risk_manager.update_config(update)
    }

    fn get_config_snapshot(&self) -> ports::RiskConfigSnapshot {
        self.base_risk_manager.get_config_snapshot()
    }
}

/// Cross-strategy portfolio budget specification.
#[derive(Debug, Clone, Default)]
pub struct PortfolioBudgetSpec {
    pub name: String,
    pub strategies: Vec<String>,
    pub max_notional: Option<Decimal>,
    pub max_position: Option<Decimal>,
}

/// Strategy-to-portfolio mapping for cross-strategy budget enforcement.
#[derive(Debug, Clone)]
pub struct PortfolioBudgetIndex {
    definitions: Vec<PortfolioBudgetSpec>,
    strategy_to_portfolio: HashMap<String, Vec<String>>,
    known_strategies: HashSet<String>,
}

impl PortfolioBudgetIndex {
    pub fn new(definitions: Vec<PortfolioBudgetSpec>, strategy_names: &[String]) -> Self {
        let mut strategy_to_portfolio: HashMap<String, Vec<String>> = HashMap::new();
        let known: HashSet<&str> = strategy_names.iter().map(String::as_str).collect();

        for spec in &definitions {
            for strategy_name in &spec.strategies {
                if !known.contains(strategy_name.as_str()) {
                    warn!(
                        "Portfolio '{}' 參考了未知策略 '{}'",
                        spec.name, strategy_name
                    );
                }
                strategy_to_portfolio
                    .entry(strategy_name.clone())
                    .or_default()
                    .push(spec.name.clone());
            }
        }

        let known_strategies = strategy_names
            .iter()
            .cloned()
            .chain(strategy_to_portfolio.keys().cloned())
            .collect();
        Self {
            definitions,
            strategy_to_portfolio,
            known_strategies,
        }
    }

    pub fn has_portfolios(&self) -> bool {
        !self.definitions.is_empty()
    }

    pub fn portfolio_specs(&self) -> &[PortfolioBudgetSpec] {
        &self.definitions
    }

    pub fn portfolios_for_strategy(&self, strategy_name: &str) -> Vec<String> {
        self.strategy_to_portfolio
            .get(strategy_name)
            .cloned()
            .unwrap_or_default()
    }
}

/// Applies configured cross-strategy portfolio budgets before the venue/global risk manager.
/// Until positions carry strategy attribution, existing account exposure is conservatively
/// charged to every portfolio instead of assuming that un-attributed exposure is harmless.
pub struct PortfolioBudgetRiskManager {
    base_risk_manager: Box<dyn RiskManager>,
    index: PortfolioBudgetIndex,
}

impl PortfolioBudgetRiskManager {
    pub fn new(
        base_risk_manager: Box<dyn RiskManager>,
        definitions: Vec<PortfolioBudgetSpec>,
        strategy_names: &[String],
    ) -> Self {
        Self::from_index(
            base_risk_manager,
            PortfolioBudgetIndex::new(definitions, strategy_names),
        )
    }

    pub fn from_index(
        base_risk_manager: Box<dyn RiskManager>,
        index: PortfolioBudgetIndex,
    ) -> Self {
        Self {
            base_risk_manager,
            index,
        }
    }

    fn filter_envelopes(
        &self,
        envelopes: Vec<OrderIntentEnvelope>,
        account: &AccountView,
        pending: &[ports::PendingRiskExposure],
    ) -> Vec<OrderIntentEnvelope> {
        let specs: HashMap<&str, &PortfolioBudgetSpec> = self
            .index
            .portfolio_specs()
            .iter()
            .map(|spec| (spec.name.as_str(), spec))
            .collect();
        let mut projectors: HashMap<String, ExposureProjector> = HashMap::new();
        let mut approved = Vec::with_capacity(envelopes.len());

        for envelope in envelopes {
            let intent = &envelope.intent;
            let portfolio_names = self.index.portfolios_for_strategy(&intent.strategy_id);
            if portfolio_names.is_empty() {
                approved.push(envelope);
                continue;
            }

            let mut projections = Vec::with_capacity(portfolio_names.len());
            let mut reject_reason = None;

            for portfolio_name in &portfolio_names {
                let Some(spec) = specs.get(portfolio_name.as_str()) else {
                    reject_reason = Some("missing portfolio definition");
                    break;
                };
                let mut projector = match projectors.get(portfolio_name) {
                    Some(projector) => projector.clone(),
                    None => match self.project_portfolio(account, pending, portfolio_name) {
                        Ok(projector) => projector,
                        Err(reason) => {
                            reject_reason = Some(reason);
                            break;
                        }
                    },
                };
                let projected = match projector.project(intent) {
                    Ok(projected) => projected,
                    Err(reason) => {
                        reject_reason = Some(reason);
                        break;
                    }
                };
                if spec
                    .max_position
                    .is_some_and(|limit| projected.symbol_gross_quantity > limit)
                {
                    reject_reason = Some("portfolio position budget exceeded");
                    break;
                }
                if spec
                    .max_notional
                    .is_some_and(|limit| projected.gross_notional > limit)
                {
                    reject_reason = Some("portfolio notional budget exceeded");
                    break;
                }
                projections.push((portfolio_name.clone(), projector));
            }

            if let Some(reason) = reject_reason {
                warn!(strategy = %intent.strategy_id, symbol = %intent.symbol, %reason, "投资组合预算拒绝订单意图");
                continue;
            }
            for (portfolio_name, projector) in projections {
                projectors.insert(portfolio_name, projector);
            }
            approved.push(envelope);
        }

        approved
    }

    fn project_portfolio(
        &self,
        account: &AccountView,
        pending: &[ports::PendingRiskExposure],
        portfolio: &str,
    ) -> Result<ExposureProjector, &'static str> {
        let mut projector = ExposureProjector::new(account);
        for exposure in pending {
            let belongs = !self.index.known_strategies.contains(&exposure.strategy_id)
                || self
                    .index
                    .strategy_to_portfolio
                    .get(&exposure.strategy_id)
                    .is_some_and(|names| names.iter().any(|name| name == portfolio));
            if belongs {
                projector.reserve_pending(exposure)?;
            }
        }
        Ok(projector)
    }
}

impl RiskManager for PortfolioBudgetRiskManager {
    fn review_envelopes_with_venue_specs(
        &mut self,
        envelopes: Vec<OrderIntentEnvelope>,
        context: RiskReviewContext<'_>,
        venue_specs: &HashMap<VenueId, VenueSpec>,
    ) -> Vec<OrderIntentEnvelope> {
        let filtered = self.filter_envelopes(envelopes, context.account, context.pending_exposure);
        self.base_risk_manager
            .review_envelopes_with_venue_specs(filtered, context, venue_specs)
    }

    fn on_execution_event(&mut self, event: &ports::ExecutionEvent) {
        self.base_risk_manager.on_execution_event(event)
    }

    fn on_account_update(
        &mut self,
        account: &AccountView,
        realized_pnl_delta: Decimal,
        timestamp: hft_core::Timestamp,
    ) {
        self.base_risk_manager
            .on_account_update(account, realized_pnl_delta, timestamp);
    }

    fn on_unsent_intent_rejection(&mut self, reason: &str, timestamp: hft_core::Timestamp) {
        self.base_risk_manager
            .on_unsent_intent_rejection(reason, timestamp);
    }

    fn on_order_rejection_with_context(
        &mut self,
        reason: &str,
        context: &ports::SubmitRejectContext,
        is_unsent: bool,
    ) -> ports::RejectEscalationOutcome {
        self.base_risk_manager
            .on_order_rejection_with_context(reason, context, is_unsent)
    }

    fn on_order_accepted_or_filled(
        &mut self,
        venue: Option<VenueId>,
        symbol: &hft_core::Symbol,
        side: Side,
        timestamp: hft_core::Timestamp,
    ) {
        self.base_risk_manager
            .on_order_accepted_or_filled(venue, symbol, side, timestamp);
    }

    fn update_market_data_timestamp(
        &mut self,
        symbol: &hft_core::Symbol,
        timestamp_us: hft_core::Timestamp,
    ) {
        self.base_risk_manager
            .update_market_data_timestamp(symbol, timestamp_us);
    }

    fn emergency_stop(&mut self) -> Result<(), hft_core::HftError> {
        self.base_risk_manager.emergency_stop()
    }

    fn get_risk_metrics(&self) -> HashMap<String, Decimal> {
        self.base_risk_manager.get_risk_metrics()
    }

    fn should_halt_trading(&self, account: &AccountView) -> bool {
        self.base_risk_manager.should_halt_trading(account)
    }

    fn risk_metrics(&self) -> ports::RiskMetrics {
        self.base_risk_manager.risk_metrics()
    }

    fn update_config(&mut self, update: ports::RiskConfigUpdate) -> Result<(), hft_core::HftError> {
        self.base_risk_manager.update_config(update)
    }

    fn get_config_snapshot(&self) -> ports::RiskConfigSnapshot {
        self.base_risk_manager.get_config_snapshot()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::default_risk_manager::{DefaultRiskManager, PreTradeRiskConfig};
    use hft_core::{OrderType, Price, Symbol};
    use ports::{OrderIntentLifecycle, OrderIntentSpec, PendingRiskExposure, Position};

    fn make_envelope(
        symbol: &str,
        side: Side,
        price: Decimal,
        qty: Decimal,
        tif: TimeInForce,
        reduce_only: bool,
    ) -> OrderIntentEnvelope {
        let mut intent = OrderIntent::crypto_spot(
            OrderIntentSpec {
                symbol: Symbol::new(symbol),
                side,
                quantity: Quantity(qty),
                order_type: OrderType::Limit,
                price: Some(Price(price)),
                time_in_force: tif,
                strategy_id: "strategy-b-v2".to_string(),
            },
            Some(VenueId::BYBIT_LINEAR),
        );
        intent.product_type = ProductType::Perp;
        let mut lifecycle = OrderIntentLifecycle::new(1_000, u64::MAX);
        lifecycle.reduce_only = reduce_only;
        OrderIntentEnvelope::new(intent, lifecycle)
    }

    fn make_position(symbol: &str, qty: Decimal, avg_price: Decimal) -> Position {
        Position {
            symbol: Symbol::new(symbol),
            quantity: Quantity(qty),
            avg_price: Price(avg_price),
            unrealized_pnl: Decimal::ZERO,
            realized_pnl: Decimal::ZERO,
        }
    }

    #[test]
    fn projected_exposure_fails_closed_on_invalid_reduce_only_and_strategy_aware_preserves_exit_qty(
    ) {
        let specs = HashMap::from([(VenueId::BYBIT_LINEAR, VenueSpec::bybit_linear())]);
        let base = Box::new(DefaultRiskManager::new(PreTradeRiskConfig {
            max_position_per_symbol: Quantity(Decimal::from(100)),
            max_global_notional: Decimal::from(10_000),
            max_orders_per_second: 100,
            order_cooldown_ms: 0,
            ..Default::default()
        }));
        let projected =
            ProjectedExposureRiskManager::new(base, Decimal::from(100), Decimal::from(10_000));

        let mut account = AccountView {
            cash_balance: Decimal::from(1_000),
            ..Default::default()
        };
        account.positions.insert(
            Symbol::new("BTCUSDT"),
            make_position("BTCUSDT", Decimal::from(2), Decimal::from(100)),
        );

        // Invalid reduce_only cases MUST be rejected immediately inside ProjectedExposureRiskManager
        // (never falling through to normal opening logic):
        // 1) flat symbol, 2) same-side BUY on long, 3) qty > abs(pos)
        let flat_close = make_envelope(
            "ETHUSDT",
            Side::Sell,
            Decimal::from(100),
            Decimal::ONE,
            TimeInForce::IOC,
            true,
        );
        let same_side_close = make_envelope(
            "BTCUSDT",
            Side::Buy,
            Decimal::from(100),
            Decimal::ONE,
            TimeInForce::IOC,
            true,
        );
        let over_close = make_envelope(
            "BTCUSDT",
            Side::Sell,
            Decimal::from(100),
            Decimal::from(3),
            TimeInForce::IOC,
            true,
        );
        assert!(projected
            .filter_envelopes(vec![flat_close, same_side_close, over_close], &account)
            .is_empty());

        // StrategyAwareRiskManager must NOT shrink reduce_only closing exit qty, even when exit
        // notional ($255.10) exceeds strategy override max_notional ($250) and qty > max_position.
        let overrides = HashMap::from([(
            "strategy-b-v2".to_string(),
            StrategyOverrideLimits {
                max_position: Some(Decimal::from(1)),
                max_notional: Some(Decimal::from(250)),
            },
        )]);
        let mut strategy_aware = StrategyAwareRiskManager::new(Box::new(projected), overrides);

        // Opening order IS clamped by StrategyAwareRiskManager.
        let open_bid = make_envelope(
            "ETHUSDT",
            Side::Buy,
            Decimal::from(100),
            Decimal::from(3),
            TimeInForce::PostOnly,
            false,
        );
        let approved_open = strategy_aware.review_envelopes_with_venue_specs(
            vec![open_bid],
            RiskReviewContext::from_account(&account),
            &specs,
        );
        assert_eq!(approved_open.len(), 1);
        assert_eq!(approved_open[0].intent.quantity.0, Decimal::ONE);

        // reduce_only closing order preserves its exact full position quantity (2.0)!
        let close_tp = make_envelope(
            "BTCUSDT",
            Side::Sell,
            Decimal::from(150), // 2 * 150 = $300 > $250 override
            Decimal::from(2),   // 2 > 1 max_position override
            TimeInForce::PostOnly,
            true,
        );
        let approved_close = strategy_aware.review_envelopes_with_venue_specs(
            vec![close_tp],
            RiskReviewContext::from_account(&account),
            &specs,
        );
        assert_eq!(approved_close.len(), 1);
        assert_eq!(approved_close[0].intent.quantity.0, Decimal::from(2));
    }

    #[test]
    fn projected_exposure_arms_36_passive_bids_across_requote_and_caps_4_filled_positions() {
        let specs = HashMap::from([(VenueId::BYBIT_LINEAR, VenueSpec::bybit_linear())]);
        let base = Box::new(DefaultRiskManager::new(PreTradeRiskConfig {
            max_position_per_symbol: Quantity(Decimal::from(100)),
            max_global_notional: Decimal::from(1_000),
            max_orders_per_second: 500,
            order_cooldown_ms: 0,
            max_concurrent_positions: Some(4),
            max_pending_order_notional: Some(Decimal::from(10_000)),
            starting_balance: Some(Decimal::from(1_000)),
            ..Default::default()
        }));
        let mut mgr =
            ProjectedExposureRiskManager::new(base, Decimal::from(100), Decimal::from(1_000))
                .with_max_concurrent_positions(Some(4))
                .with_max_pending_order_notional(Some(Decimal::from(10_000)));

        let account = AccountView {
            cash_balance: Decimal::from(1_000),
            ..Default::default()
        };

        // Minute T: all 36 passive PostOnly bids ($250 each = $9,000 <= $10,000) MUST pass!
        let mut pending_t = Vec::new();
        let mut exposure_t = account.clone();
        for i in 0..36usize {
            let sym = format!("SYM{i:02}USDT");
            let env = make_envelope(
                &sym,
                Side::Buy,
                Decimal::from(100),
                Decimal::new(25, 1), // $250
                TimeInForce::PostOnly,
                false,
            );
            let approved = mgr.review_envelopes_with_venue_specs(
                vec![env],
                RiskReviewContext {
                    account: &account,
                    exposure: &exposure_t,
                    pending_exposure: &pending_t,
                },
                &specs,
            );
            assert_eq!(approved.len(), 1, "minute T symbol {sym} must arm");
            pending_t.push(PendingRiskExposure {
                strategy_id: "strategy-b-v2".to_string(),
                symbol: Symbol::new(&sym),
                quantity: Quantity(Decimal::new(25, 1)),
                asset_class: AssetClass::Crypto,
                product_type: ProductType::Perp,
                notional: Decimal::from(250),
                is_passive_post_only: true,
                cancel_requested: false,
                reduce_only: false,
            });
            exposure_t.positions.insert(
                Symbol::new(&sym),
                make_position(&sym, Decimal::new(25, 1), Decimal::from(100)),
            );
        }

        // Minute T+1 requote: all 36 bids from minute T are still in-flight canceling
        // (`cancel_requested = true`). All 36 new replacement bids MUST pass with zero blackout!
        let mut pending_t1: Vec<PendingRiskExposure> = pending_t
            .into_iter()
            .map(|mut p| {
                p.cancel_requested = true;
                p
            })
            .collect();
        for i in 0..36usize {
            let sym = format!("SYM{i:02}USDT");
            let env = make_envelope(
                &sym,
                Side::Buy,
                Decimal::from(100),
                Decimal::new(25, 1),
                TimeInForce::PostOnly,
                false,
            );
            let approved = mgr.review_envelopes_with_venue_specs(
                vec![env],
                RiskReviewContext {
                    account: &account,
                    exposure: &exposure_t,
                    pending_exposure: &pending_t1,
                },
                &specs,
            );
            assert_eq!(
                approved.len(),
                1,
                "minute T+1 requote symbol {sym} must not blackout"
            );
            pending_t1.push(PendingRiskExposure {
                strategy_id: "strategy-b-v2".to_string(),
                symbol: Symbol::new(&sym),
                quantity: Quantity(Decimal::new(25, 1)),
                asset_class: AssetClass::Crypto,
                product_type: ProductType::Perp,
                notional: Decimal::from(250),
                is_passive_post_only: true,
                cancel_requested: false,
                reduce_only: false,
            });
        }

        // Once 4 distinct symbols have FILLED positions ($1,000), a 5th symbol bid MUST be blocked!
        let mut full_account = account.clone();
        for i in 0..4usize {
            let sym = format!("SYM{i:02}USDT");
            full_account.positions.insert(
                Symbol::new(&sym),
                make_position(&sym, Decimal::new(25, 1), Decimal::from(100)),
            );
        }
        let fifth_bid = make_envelope(
            "SYM04USDT",
            Side::Buy,
            Decimal::from(100),
            Decimal::new(25, 1),
            TimeInForce::PostOnly,
            false,
        );
        assert!(mgr
            .review_envelopes_with_venue_specs(
                vec![fifth_bid],
                RiskReviewContext::from_account(&full_account),
                &specs,
            )
            .is_empty());

        // Non-Strategy-B strict config (`max_pending_order_notional: None`) keeps strict gross cap.
        let strict_base = Box::new(DefaultRiskManager::new(PreTradeRiskConfig {
            max_position_per_symbol: Quantity(Decimal::from(100)),
            max_global_notional: Decimal::from(1_000),
            max_orders_per_second: 500,
            order_cooldown_ms: 0,
            ..Default::default()
        }));
        let strict_mgr = ProjectedExposureRiskManager::new(
            strict_base,
            Decimal::from(100),
            Decimal::from(1_000),
        );
        let strict_over = make_envelope(
            "SYM05USDT",
            Side::Buy,
            Decimal::from(100),
            Decimal::new(25, 1),
            TimeInForce::PostOnly,
            false,
        );
        // exposure_t already holds $9,000 gross -> strict manager must reject.
        assert!(strict_mgr
            .filter_envelopes_with_context(vec![strict_over], &exposure_t, &account, &[])
            .is_empty());
    }

    #[test]
    fn projected_exposure_excludes_resting_reduce_only_tps_and_enforces_non_reduce_only_fail_closed(
    ) {
        let specs = HashMap::from([(VenueId::BYBIT_LINEAR, VenueSpec::bybit_linear())]);
        let make_mgr = |pending_cap: Option<Decimal>, max_concurrent: Option<usize>| {
            let base = Box::new(DefaultRiskManager::new(PreTradeRiskConfig {
                max_position_per_symbol: Quantity(Decimal::from(100)),
                max_global_notional: Decimal::from(1_000),
                max_orders_per_second: 500,
                order_cooldown_ms: 0,
                max_concurrent_positions: max_concurrent,
                max_pending_order_notional: pending_cap,
                starting_balance: Some(Decimal::from(1_000)),
                ..Default::default()
            }));
            ProjectedExposureRiskManager::new(base, Decimal::from(100), Decimal::from(1_000))
                .with_max_concurrent_positions(max_concurrent)
                .with_max_pending_order_notional(pending_cap)
        };
        let make_pending = |sym: &str,
                            qty: Decimal,
                            notional: Decimal,
                            is_passive_post_only: bool,
                            reduce_only: bool| {
            PendingRiskExposure {
                strategy_id: "strategy-b-v2".to_string(),
                symbol: Symbol::new(sym),
                quantity: Quantity(qty),
                asset_class: AssetClass::Crypto,
                product_type: ProductType::Perp,
                notional,
                is_passive_post_only,
                cancel_requested: false,
                reduce_only,
            }
        };

        // 1. 4/4 filled $250 positions ($1,000) + 4 resting reduce_only TPs ($1,020 gross TP):
        //    - TPs must NOT inflate projected exposure or consume max_pending_order_notional.
        //    - 5th opening bid is still blocked at 4/4 full slots.
        //    - Valid reduce_only close passes; invalid reduce_only (over-close/same-side/flat) fails closed.
        let mut mgr = make_mgr(Some(Decimal::from(500)), Some(4));
        let mut four_filled = AccountView {
            cash_balance: Decimal::from(1_000),
            ..Default::default()
        };
        let mut four_tps = Vec::new();
        for i in 0..4usize {
            let sym = format!("SYM{i:02}USDT");
            four_filled.positions.insert(
                Symbol::new(&sym),
                make_position(&sym, Decimal::new(25, 1), Decimal::from(100)),
            );
            four_tps.push(make_pending(
                &sym,
                Decimal::new(25, 1),
                Decimal::from(255),
                false,
                true,
            ));
        }
        // Even if caller passes a conservatively inflated exposure account alongside pending_exposure,
        // ProjectedExposureRiskManager excludes reduce_only entries cleanly.
        let mut inflated_four = four_filled.clone();
        for pos in inflated_four.positions.values_mut() {
            pos.quantity.0 += Decimal::new(25, 1);
            pos.unrealized_pnl += Decimal::from(5);
        }
        let fifth_bid = make_envelope(
            "SYM04USDT",
            Side::Buy,
            Decimal::from(100),
            Decimal::new(25, 1),
            TimeInForce::PostOnly,
            false,
        );
        assert!(mgr
            .review_envelopes_with_venue_specs(
                vec![fifth_bid],
                RiskReviewContext {
                    account: &four_filled,
                    exposure: &inflated_four,
                    pending_exposure: &four_tps,
                },
                &specs,
            )
            .is_empty());

        let valid_sl = make_envelope(
            "SYM00USDT",
            Side::Sell,
            Decimal::from(92),
            Decimal::new(25, 1),
            TimeInForce::IOC,
            true,
        );
        let over_sl = make_envelope(
            "SYM00USDT",
            Side::Sell,
            Decimal::from(92),
            Decimal::new(26, 1),
            TimeInForce::IOC,
            true,
        );
        let same_side_ro = make_envelope(
            "SYM00USDT",
            Side::Buy,
            Decimal::from(100),
            Decimal::ONE,
            TimeInForce::IOC,
            true,
        );
        let flat_ro = make_envelope(
            "SYM04USDT",
            Side::Sell,
            Decimal::from(100),
            Decimal::ONE,
            TimeInForce::IOC,
            true,
        );
        let approved_ro = mgr.review_envelopes_with_venue_specs(
            vec![valid_sl, over_sl, same_side_ro, flat_ro],
            RiskReviewContext {
                account: &four_filled,
                exposure: &inflated_four,
                pending_exposure: &four_tps,
            },
            &specs,
        );
        assert_eq!(approved_ro.len(), 1);
        assert_eq!(approved_ro[0].intent.symbol, Symbol::new("SYM00USDT"));
        assert_eq!(approved_ro[0].intent.quantity.0, Decimal::new(25, 1));

        // 2. 1 slot closes -> 3/4 filled ($750) + 3 resting reduce_only TPs ($765):
        //    4th $250 passive opening bid MUST be approved (previously 3*$250 + 3*$255 = $1,515 > $1,000!).
        //    Also with 1 resting $250 passive opening bid + 3 resting reduce_only TPs ($765),
        //    a 2nd $250 passive bid clears tight max_pending_order_notional=$500 (proving TPs do NOT
        //    count toward max_pending_order_notional), while a 3rd $250 passive bid ($750 > $500) is rejected!
        let mut three_filled = four_filled.clone();
        three_filled.positions.remove(&Symbol::new("SYM03USDT"));
        let mut inflated_three = inflated_four.clone();
        inflated_three.positions.remove(&Symbol::new("SYM03USDT"));
        let three_tps: Vec<PendingRiskExposure> = four_tps.into_iter().take(3).collect();

        let fourth_passive_bid = make_envelope(
            "SYM03USDT",
            Side::Buy,
            Decimal::from(100),
            Decimal::new(25, 1),
            TimeInForce::PostOnly,
            false,
        );
        let approved_fourth = mgr.review_envelopes_with_venue_specs(
            vec![fourth_passive_bid],
            RiskReviewContext {
                account: &three_filled,
                exposure: &inflated_three,
                pending_exposure: &three_tps,
            },
            &specs,
        );
        assert_eq!(
            approved_fourth.len(),
            1,
            "4th $250 passive bid must clear $1,000 limit when 3 filled ($750) + 3 reduce_only TPs ($765)"
        );

        let mut three_tps_plus_one_passive = three_tps.clone();
        three_tps_plus_one_passive.push(make_pending(
            "SYM04USDT",
            Decimal::new(25, 1),
            Decimal::from(250),
            true,
            false,
        ));
        let batch_two_more = vec![
            make_envelope(
                "SYM03USDT",
                Side::Buy,
                Decimal::from(100),
                Decimal::new(25, 1),
                TimeInForce::PostOnly,
                false,
            ),
            make_envelope(
                "SYM05USDT",
                Side::Buy,
                Decimal::from(100),
                Decimal::new(25, 1),
                TimeInForce::PostOnly,
                false,
            ),
        ];
        let approved_under_pending_cap = mgr.review_envelopes_with_venue_specs(
            batch_two_more,
            RiskReviewContext {
                account: &three_filled,
                exposure: &inflated_three,
                pending_exposure: &three_tps_plus_one_passive,
            },
            &specs,
        );
        assert_eq!(
            approved_under_pending_cap.len(),
            1,
            "1 resting passive ($250) + 1 new passive ($250) = $500 <= $500 cap (3 reduce_only TPs excluded), 3rd ($750 > $500) must reject"
        );
        assert_eq!(
            approved_under_pending_cap[0].intent.symbol,
            Symbol::new("SYM03USDT")
        );

        // Strict / non-passive path also excludes resting reduce_only TPs on 3/4 filled -> 4th GTC bid.
        let mut strict_mgr = make_mgr(None, Some(4));
        let fourth_gtc = make_envelope(
            "SYM03USDT",
            Side::Buy,
            Decimal::from(100),
            Decimal::new(25, 1),
            TimeInForce::GTC,
            false,
        );
        let approved_gtc = strict_mgr.review_envelopes_with_venue_specs(
            vec![fourth_gtc],
            RiskReviewContext {
                account: &three_filled,
                exposure: &inflated_three,
                pending_exposure: &three_tps,
            },
            &specs,
        );
        assert_eq!(approved_gtc.len(), 1);

        // 3. Non-reduce_only resting orders MUST still reserve projected exposure & fail closed!
        let mut three_tps_plus_non_ro_gtc = three_tps;
        three_tps_plus_non_ro_gtc.push(make_pending(
            "SYM03USDT",
            Decimal::new(25, 1),
            Decimal::from(250),
            false,
            false,
        ));
        // 3 filled ($750) + 1 resting non-reduce_only GTC ($250) = $1,000 -> new $250 passive bid MUST reject!
        let over_passive = make_envelope(
            "SYM04USDT",
            Side::Buy,
            Decimal::from(100),
            Decimal::new(25, 1),
            TimeInForce::PostOnly,
            false,
        );
        assert!(
            mgr.review_envelopes_with_venue_specs(
                vec![over_passive],
                RiskReviewContext {
                    account: &three_filled,
                    exposure: &three_filled,
                    pending_exposure: &three_tps_plus_non_ro_gtc,
                },
                &specs,
            )
            .is_empty(),
            "non-reduce_only resting order must still reserve projected exposure against $1,000 cap"
        );
        // Same non-reduce_only resting GTC order also blocks a new GTC opening order fail-closed.
        let over_gtc = make_envelope(
            "SYM04USDT",
            Side::Buy,
            Decimal::from(100),
            Decimal::new(25, 1),
            TimeInForce::GTC,
            false,
        );
        assert!(strict_mgr
            .review_envelopes_with_venue_specs(
                vec![over_gtc],
                RiskReviewContext {
                    account: &three_filled,
                    exposure: &three_filled,
                    pending_exposure: &three_tps_plus_non_ro_gtc,
                },
                &specs,
            )
            .is_empty());
    }

    #[test]
    fn market_data_timestamp_forwards_through_risk_decorators_to_enforce_staleness() {
        let specs = HashMap::from([(VenueId::BYBIT_LINEAR, VenueSpec::bybit_linear())]);
        let clock_now = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(10_000_000));
        #[derive(Clone)]
        struct FixedClock(std::sync::Arc<std::sync::atomic::AtomicU64>);
        impl RiskClock for FixedClock {
            fn now_us(&self) -> hft_core::Timestamp {
                self.0.load(std::sync::atomic::Ordering::Relaxed)
            }
        }
        let base = Box::new(DefaultRiskManager::with_clock(
            PreTradeRiskConfig {
                max_position_per_symbol: Quantity(Decimal::from(100)),
                max_global_notional: Decimal::from(10_000),
                max_orders_per_second: 100,
                order_cooldown_ms: 0,
                staleness_threshold_us: 1_000_000,
                ..Default::default()
            },
            FixedClock(std::sync::Arc::clone(&clock_now)),
        ));
        let projected =
            ProjectedExposureRiskManager::new(base, Decimal::from(100), Decimal::from(10_000));
        let strategy_aware = StrategyAwareRiskManager::new(Box::new(projected), HashMap::new());
        let mut stack = PortfolioBudgetRiskManager::new(Box::new(strategy_aware), Vec::new(), &[]);

        let account = AccountView {
            cash_balance: Decimal::from(5_000),
            ..Default::default()
        };
        let sym = Symbol::new("BTCUSDT");
        stack.update_market_data_timestamp(&sym, 9_500_000);
        let fresh = make_envelope(
            "BTCUSDT",
            Side::Buy,
            Decimal::from(100),
            Decimal::ONE,
            TimeInForce::PostOnly,
            false,
        );
        assert_eq!(
            stack
                .review_envelopes_with_venue_specs(
                    vec![fresh],
                    RiskReviewContext::from_account(&account),
                    &specs,
                )
                .len(),
            1
        );

        // Advance clock past staleness_threshold_us (1s) -> fail-closed rejection!
        clock_now.store(12_000_000, std::sync::atomic::Ordering::Relaxed);
        let stale = make_envelope(
            "BTCUSDT",
            Side::Buy,
            Decimal::from(100),
            Decimal::ONE,
            TimeInForce::PostOnly,
            false,
        );
        assert!(
            stack
                .review_envelopes_with_venue_specs(
                    vec![stale],
                    RiskReviewContext::from_account(&account),
                    &specs,
                )
                .is_empty(),
            "stale market data timestamp forwarded through decorators must reject orders"
        );
    }
}
