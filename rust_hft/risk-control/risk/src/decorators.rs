//! Composable fail-closed pre-trade risk decorators.
//!
//! All concrete risk managers and decorators implement the single canonical
//! `ports::RiskManager::review_envelopes_with_venue_specs` entrypoint.

use std::collections::{HashMap, HashSet};

use hft_core::{AssetClass, Price, ProductType, Quantity, Side, VenueId};
use ports::{
    intent_has_required_tokenized_compliance, AccountView, OrderIntent, OrderIntentEnvelope,
    Position, RiskManager, RiskReviewContext, VenueSpec,
};
use rust_decimal::Decimal;
use tracing::{debug, info, warn};

use crate::default_risk_manager::{RiskClock, SystemClock};
use crate::exposure_projection::ExposureProjector;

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

pub(crate) fn record_projected_fill_position(account: &mut AccountView, approved: &OrderIntent) {
    let signed_quantity = match approved.side {
        Side::Buy => approved.quantity.0,
        Side::Sell => -approved.quantity.0,
    };
    let position = account
        .positions
        .entry(approved.symbol.clone())
        .or_insert_with(|| Position {
            symbol: approved.symbol.clone(),
            quantity: Quantity::zero(),
            avg_price: approved.price.unwrap_or_else(Price::zero),
            unrealized_pnl: Decimal::ZERO,
            realized_pnl: Decimal::ZERO,
        });
    position.quantity.0 += signed_quantity;
    if let Some(price) = approved.price {
        position.avg_price = price;
    }
}

/// Enforces batch exposure on `venue + product + symbol` identities before account views can
/// net same-named instruments across venues, then delegates equity/loss/rate checks to the
/// underlying account reviewer against the real `Portfolio`.
pub struct ProjectedExposureRiskManager {
    base_risk_manager: Box<dyn AccountRiskReviewer>,
    max_position_per_symbol: Decimal,
    max_global_notional: Decimal,
    max_concurrent_positions: Option<usize>,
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
        }
    }

    pub fn with_max_concurrent_positions(mut self, max_concurrent_positions: Option<usize>) -> Self {
        self.max_concurrent_positions = max_concurrent_positions;
        self
    }

    pub fn filter_envelopes(
        &self,
        envelopes: Vec<OrderIntentEnvelope>,
        exposure_account: &AccountView,
    ) -> Vec<OrderIntentEnvelope> {
        self.filter_envelopes_with_account(envelopes, exposure_account, exposure_account)
    }

    fn filter_envelopes_with_account(
        &self,
        envelopes: Vec<OrderIntentEnvelope>,
        exposure_account: &AccountView,
        real_account: &AccountView,
    ) -> Vec<OrderIntentEnvelope> {
        let mut projector = ExposureProjector::new(exposure_account);
        let mut active_symbols: HashSet<hft_core::Symbol> = exposure_account
            .positions
            .iter()
            .filter(|(_, pos)| pos.quantity.0 != Decimal::ZERO)
            .map(|(sym, _)| sym.clone())
            .collect();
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
                    continue;
                }
            }
            if let Some(cap) = self.max_concurrent_positions {
                if !active_symbols.contains(&envelope.intent.symbol) && active_symbols.len() >= cap
                {
                    warn!(
                        symbol = %envelope.intent.symbol,
                        active = active_symbols.len(),
                        cap,
                        "超过最大并发持仓品种数，拒绝新开仓订单意图"
                    );
                    continue;
                }
            }
            let mut next_projector = projector.clone();
            let Ok(projected) = next_projector.project(&envelope.intent) else {
                warn!(symbol = %envelope.intent.symbol, "全局敞口无法投影，拒绝订单意图");
                continue;
            };
            if projected.symbol_gross_quantity > self.max_position_per_symbol
                || projected.gross_notional > self.max_global_notional
            {
                warn!(symbol = %envelope.intent.symbol, "跨 venue projected exposure 超过全局限额");
                continue;
            }
            projector = next_projector;
            active_symbols.insert(envelope.intent.symbol.clone());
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
        let filtered =
            self.filter_envelopes_with_account(envelopes, context.exposure, context.account);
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
            self.apply_override(&mut envelope.intent);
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
