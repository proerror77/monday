//! Risk Manager Factory - Wires runtime `SystemRiskConfig` into canonical `hft-risk`
//! managers and fail-closed decorators.

use chrono::{DateTime, Utc, Weekday};
use hft_core::Quantity;
use ports::RiskManager;
use risk::{
    AccountRiskReviewer, CircuitBreakerPolicy, DefaultRiskManager, PortfolioBudgetRiskManager,
    PreTradeRiskConfig, ProjectedExposureRiskManager, StalenessPolicy, StrategyAwareRiskManager,
    StrategyOverrideLimits, TokenizedSecuritiesPolicy, TokenizedSecuritiesRiskManager,
    TradingWindow,
};

use crate::portfolio_manager::{to_budget_specs, to_strategy_names};
use crate::{
    PortfolioSpec, RiskConfig as SystemRiskConfig, RuntimeStrategyConfig, TradingWindowConfig,
};

/// Risk Manager Factory that maps runtime YAML configuration onto `hft-risk` types.
pub struct RiskManagerFactory;

impl RiskManagerFactory {
    fn create_account_reviewer(
        system_risk_config: &SystemRiskConfig,
    ) -> Box<dyn AccountRiskReviewer> {
        let mut risk_config = PreTradeRiskConfig {
            max_position_per_symbol: Quantity(system_risk_config.global_position_limit),
            max_global_notional: system_risk_config.global_notional_limit,
            max_orders_per_second: system_risk_config.max_orders_per_second,
            order_cooldown_ms: 100,
            staleness_threshold_us: system_risk_config.staleness_threshold_us,
            max_daily_loss: system_risk_config.max_daily_loss,
            max_drawdown_pct: system_risk_config.max_drawdown_pct,
            starting_balance: system_risk_config.starting_balance,
            max_concurrent_positions: system_risk_config.max_concurrent_positions,
            max_pending_order_notional: system_risk_config.max_pending_order_notional,
            ..Default::default()
        };

        if let Some(enhanced) = system_risk_config.enhanced.as_ref() {
            if enhanced.max_position_per_symbol > rust_decimal::Decimal::ZERO {
                risk_config.max_position_per_symbol = Quantity(enhanced.max_position_per_symbol);
            }
            if enhanced.max_order_notional > rust_decimal::Decimal::ZERO {
                risk_config.max_order_notional = Some(enhanced.max_order_notional);
            }
            if enhanced.max_orders_per_minute > 0 {
                risk_config.max_orders_per_minute = Some(enhanced.max_orders_per_minute);
            }
            if enhanced.max_orders_per_hour > 0 {
                risk_config.max_orders_per_hour = Some(enhanced.max_orders_per_hour);
            }
            risk_config.order_cooldown_ms = enhanced.symbol_order_cooldown_ms;
            risk_config.global_order_cooldown_ms = enhanced.global_order_cooldown_ms;
            risk_config.failed_order_penalty_ms = enhanced.failed_order_penalty_ms;

            if enhanced.market_data_staleness_us > 0 {
                risk_config.staleness_threshold_us = enhanced.market_data_staleness_us;
            }
            if enhanced.market_data_staleness_us > 0
                || enhanced.inference_staleness_us > 0
                || enhanced.execution_report_staleness_us > 0
            {
                risk_config.staleness_policy = Some(StalenessPolicy {
                    market_data_staleness_us: if enhanced.market_data_staleness_us > 0 {
                        enhanced.market_data_staleness_us
                    } else {
                        system_risk_config.staleness_threshold_us
                    },
                    inference_staleness_us: enhanced.inference_staleness_us,
                    execution_report_staleness_us: enhanced.execution_report_staleness_us,
                });
            }

            if enhanced.max_daily_loss > rust_decimal::Decimal::ZERO {
                risk_config.max_daily_loss = enhanced.max_daily_loss;
            }
            if enhanced.max_drawdown_pct > 0.0 {
                risk_config.max_drawdown_pct = enhanced.max_drawdown_pct;
            }
            if enhanced.starting_balance.is_some() {
                risk_config.starting_balance = enhanced.starting_balance;
            }
            if enhanced.max_concurrent_positions.is_some() {
                risk_config.max_concurrent_positions = enhanced.max_concurrent_positions;
            }
            if enhanced.max_pending_order_notional.is_some() {
                risk_config.max_pending_order_notional = enhanced.max_pending_order_notional;
            }
            if enhanced.circuit_breaker_enabled {
                let starting_balance = risk_config
                    .starting_balance
                    .filter(|bal| *bal > rust_decimal::Decimal::ZERO)
                    .unwrap_or(rust_decimal::Decimal::ZERO);
                risk_config.circuit_breaker = Some(CircuitBreakerPolicy {
                    daily_loss_threshold: enhanced.cb_daily_loss_threshold,
                    drawdown_threshold_pct: enhanced.cb_drawdown_threshold,
                    consecutive_losses: enhanced.cb_consecutive_losses,
                    recovery_time_minutes: enhanced.cb_recovery_time_minutes,
                    starting_balance,
                });
            }
            risk_config.trading_window = Self::convert_trading_window(&enhanced.trading_window);
            risk_config.aggressive_mode = enhanced.aggressive_mode;
            risk_config.dry_run_mode = enhanced.dry_run_mode;
        }

        Box::new(DefaultRiskManager::new(risk_config))
    }

    /// Create an unwrapped account-level risk manager (must be wrapped in
    /// `ProjectedExposureRiskManager` before Engine admission).
    pub fn create_risk_manager(system_risk_config: &SystemRiskConfig) -> Box<dyn RiskManager> {
        Self::create_account_reviewer(system_risk_config)
    }

    /// Create the canonical production risk stack (`ProjectedExposure` -> `StrategyAware` ->
    /// `TokenizedSecurities`).
    pub fn create_strategy_aware_risk_manager(
        system_risk_config: &SystemRiskConfig,
    ) -> Box<dyn RiskManager> {
        let base_risk_manager = Self::create_account_reviewer(system_risk_config);
        let max_position = system_risk_config
            .enhanced
            .as_ref()
            .map(|config| config.max_position_per_symbol)
            .filter(|limit| *limit > rust_decimal::Decimal::ZERO)
            .unwrap_or(system_risk_config.global_position_limit);
        let max_concurrent_positions = system_risk_config
            .enhanced
            .as_ref()
            .and_then(|config| config.max_concurrent_positions)
            .or(system_risk_config.max_concurrent_positions);
        let max_pending_order_notional = system_risk_config
            .enhanced
            .as_ref()
            .and_then(|config| config.max_pending_order_notional)
            .or(system_risk_config.max_pending_order_notional);
        let base_risk_manager: Box<dyn RiskManager> = Box::new(
            ProjectedExposureRiskManager::new(
                base_risk_manager,
                max_position,
                system_risk_config.global_notional_limit,
            )
            .with_max_concurrent_positions(max_concurrent_positions)
            .with_max_pending_order_notional(max_pending_order_notional),
        );

        let strategy_aware = if system_risk_config.strategy_overrides.is_empty() {
            base_risk_manager
        } else {
            let overrides = system_risk_config
                .strategy_overrides
                .iter()
                .map(|(name, cfg)| {
                    (
                        name.clone(),
                        StrategyOverrideLimits {
                            max_position: cfg.max_position,
                            max_notional: cfg.max_notional,
                        },
                    )
                })
                .collect();
            Box::new(StrategyAwareRiskManager::new(base_risk_manager, overrides))
        };

        let ts = &system_risk_config.tokenized_securities;
        Box::new(TokenizedSecuritiesRiskManager::new(
            strategy_aware,
            TokenizedSecuritiesPolicy {
                allow_trading: ts.allow_trading,
                evidence_max_age_us: ts.evidence_max_age_us,
                max_notional_per_symbol: ts.max_notional_per_symbol,
                max_asset_class_notional: ts.max_asset_class_notional,
                min_top_depth_usd: ts.min_top_depth_usd,
                max_spread_bps: ts.max_spread_bps,
                freeze_on_corporate_action: ts.freeze_on_corporate_action,
                restricted_jurisdictions: ts.restricted_jurisdictions.clone(),
            },
        ))
    }

    /// Wrap an existing risk manager with cross-strategy portfolio budget enforcement.
    pub fn create_portfolio_budget_risk_manager(
        base_risk_manager: Box<dyn RiskManager>,
        definitions: &[PortfolioSpec],
        strategies: &[RuntimeStrategyConfig],
    ) -> PortfolioBudgetRiskManager {
        PortfolioBudgetRiskManager::new(
            base_risk_manager,
            to_budget_specs(definitions),
            &to_strategy_names(strategies),
        )
    }

    fn convert_trading_window(config: &Option<TradingWindowConfig>) -> Option<TradingWindow> {
        config.as_ref().map(|tw| TradingWindow {
            start_hour_utc: tw.start_hour_utc,
            end_hour_utc: tw.end_hour_utc,
            allowed_weekdays: tw
                .allowed_weekdays
                .iter()
                .filter_map(|day| match day.as_str() {
                    "Monday" => Some(Weekday::Mon),
                    "Tuesday" => Some(Weekday::Tue),
                    "Wednesday" => Some(Weekday::Wed),
                    "Thursday" => Some(Weekday::Thu),
                    "Friday" => Some(Weekday::Fri),
                    "Saturday" => Some(Weekday::Sat),
                    "Sunday" => Some(Weekday::Sun),
                    _ => None,
                })
                .collect(),
            market_holidays: tw
                .market_holidays
                .iter()
                .filter_map(|date_str| {
                    DateTime::parse_from_rfc3339(&format!("{}T00:00:00Z", date_str))
                        .ok()
                        .map(|dt| dt.with_timezone(&Utc))
                })
                .collect(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{EnhancedRiskSettings, StrategyRiskOverride, TokenizedSecuritiesRiskConfig};
    use hft_core::{
        AccountCapability, AccountId, AssetClass, ComplianceContext, InstrumentKey, OrderType,
        Price, ProductType, RegulatoryProfile, Side, Symbol, TimeInForce, VenueId,
    };
    use risk::BINANCE_BSTOCKS_EVIDENCE_SOURCE;
    use rust_decimal::Decimal;
    use std::collections::HashMap;

    fn to_envelopes(intents: Vec<ports::OrderIntent>, now: u64) -> Vec<ports::OrderIntentEnvelope> {
        intents
            .into_iter()
            .map(|intent| {
                ports::OrderIntentEnvelope::new(
                    intent,
                    ports::OrderIntentLifecycle::new(now, u64::MAX),
                )
            })
            .collect()
    }

    #[test]
    fn pending_gross_exposure_does_not_hide_real_enhanced_drawdown() {
        let config = SystemRiskConfig {
            risk_type: "Enhanced".into(),
            global_position_limit: Decimal::from(1_000),
            global_notional_limit: Decimal::from(100_000),
            enhanced: Some(EnhancedRiskSettings {
                max_position_per_symbol: Decimal::from(1_000),
                circuit_breaker_enabled: true,
                cb_daily_loss_threshold: Decimal::from(3_000),
                cb_drawdown_threshold: 2.0,
                starting_balance: Some(Decimal::from(100_000)),
                ..Default::default()
            }),
            strategy_overrides: HashMap::from([(
                "pending-risk".into(),
                StrategyRiskOverride::default(),
            )]),
            ..Default::default()
        };
        let account = ports::AccountView {
            cash_balance: Decimal::from(95_000),
            ..Default::default()
        };
        let mut exposure = account.clone();
        exposure.positions.insert(
            Symbol::new("BTCUSDT"),
            ports::Position {
                symbol: Symbol::new("BTCUSDT"),
                quantity: Quantity(Decimal::from(100)),
                avg_price: Price(Decimal::from(300)),
                unrealized_pnl: Decimal::ZERO,
                realized_pnl: Decimal::ZERO,
            },
        );
        let envelope = ports::OrderIntentEnvelope::new(
            ports::OrderIntent::crypto_spot(
                ports::OrderIntentSpec {
                    symbol: Symbol::new("ETHUSDT"),
                    side: Side::Buy,
                    quantity: Quantity(Decimal::ONE),
                    order_type: OrderType::Limit,
                    price: Some(Price(Decimal::from(10))),
                    time_in_force: TimeInForce::GTC,
                    strategy_id: "pending-risk".into(),
                },
                Some(VenueId::BINANCE),
            ),
            ports::OrderIntentLifecycle::new(hft_core::now_micros(), u64::MAX),
        );
        let specs = ports::VenueSpec::build_default_venue_specs();
        let mut manager = RiskManagerFactory::create_strategy_aware_risk_manager(&config);
        let approved = manager.review_envelopes_with_venue_specs(
            vec![envelope],
            ports::RiskReviewContext {
                account: &account,
                exposure: &exposure,
                pending_exposure: &[],
            },
            &specs,
        );
        assert!(approved.is_empty());
        assert!(
            manager.should_halt_trading(&account),
            "real equity must trigger the breaker"
        );
        assert_eq!(account.equity(), Decimal::from(95_000));
        assert_eq!(exposure.equity(), Decimal::from(125_000));
    }

    #[test]
    fn test_risk_manager_factory_default() {
        let risk_config = SystemRiskConfig {
            risk_type: "Default".to_string(),
            global_position_limit: Decimal::from(1000),
            global_notional_limit: Decimal::from(100000),
            max_daily_trades: 100,
            max_orders_per_second: 10,
            staleness_threshold_us: 5000,
            max_daily_loss: Decimal::from(1234),
            max_drawdown_pct: 3.5,
            starting_balance: None,
            max_concurrent_positions: None,
            max_pending_order_notional: None,
            enhanced: None,
            strategy_overrides: HashMap::new(),
            tokenized_securities: Default::default(),
        };

        let manager = RiskManagerFactory::create_risk_manager(&risk_config);

        assert_eq!(risk_config.risk_type, "Default");
        assert_eq!(manager.get_config_snapshot().max_drawdown_pct, 3.5);
        let losing_account = ports::AccountView {
            realized_pnl: Decimal::from(-1234),
            ..Default::default()
        };
        assert!(manager.should_halt_trading(&losing_account));
    }

    #[test]
    fn test_risk_manager_factory_enhanced() {
        let enhanced_settings = EnhancedRiskSettings::default();
        let risk_config = SystemRiskConfig {
            risk_type: "Enhanced".to_string(),
            global_position_limit: Decimal::from(1000),
            global_notional_limit: Decimal::from(100000),
            max_daily_trades: 100,
            max_orders_per_second: 10,
            staleness_threshold_us: 5000,
            max_daily_loss: Decimal::from(10000),
            max_drawdown_pct: 5.0,
            starting_balance: None,
            max_concurrent_positions: None,
            max_pending_order_notional: None,
            enhanced: Some(enhanced_settings),
            strategy_overrides: HashMap::new(),
            tokenized_securities: Default::default(),
        };

        let risk_manager = RiskManagerFactory::create_risk_manager(&risk_config);

        assert_eq!(risk_config.risk_type, "Enhanced");
        let _ = risk_manager as Box<dyn RiskManager>;
    }

    #[test]
    fn test_strategy_aware_risk_manager() {
        let base_config = SystemRiskConfig {
            risk_type: "Default".to_string(),
            global_position_limit: Decimal::from(1000),
            global_notional_limit: Decimal::from(100000),
            max_daily_trades: 100,
            max_orders_per_second: 10,
            staleness_threshold_us: 5000,
            max_daily_loss: Decimal::from(10000),
            max_drawdown_pct: 5.0,
            starting_balance: None,
            max_concurrent_positions: None,
            max_pending_order_notional: None,
            enhanced: None,
            strategy_overrides: HashMap::new(),
            tokenized_securities: Default::default(),
        };

        let mut overrides = HashMap::new();
        overrides.insert(
            "strategy1".to_string(),
            StrategyRiskOverride {
                max_position: Some(Decimal::from(50)),
                max_notional: Some(Decimal::from(25000)),
                max_orders_per_second: Some(5),
                order_cooldown_ms: Some(200),
                staleness_threshold_us: Some(3000),
                max_daily_loss: Some(Decimal::from(5000)),
                aggressive_mode: Some(false),
                enhanced_overrides: None,
            },
        );

        let config_with_overrides = SystemRiskConfig {
            strategy_overrides: overrides,
            ..base_config
        };

        let strategy_aware_manager =
            RiskManagerFactory::create_strategy_aware_risk_manager(&config_with_overrides);

        assert_eq!(config_with_overrides.strategy_overrides.len(), 1);
        let _ = strategy_aware_manager as Box<dyn RiskManager>;
    }

    #[test]
    fn tokenized_security_requires_runtime_owned_attestation() {
        let risk_config = SystemRiskConfig {
            risk_type: "Default".to_string(),
            global_position_limit: Decimal::from(1000),
            global_notional_limit: Decimal::from(100_000),
            max_daily_trades: 100,
            max_orders_per_second: 10,
            staleness_threshold_us: 60_000_000,
            max_daily_loss: Decimal::from(10_000),
            max_drawdown_pct: 5.0,
            starting_balance: None,
            max_concurrent_positions: None,
            max_pending_order_notional: None,
            enhanced: None,
            strategy_overrides: HashMap::new(),
            tokenized_securities: TokenizedSecuritiesRiskConfig {
                allow_trading: true,
                evidence_max_age_us: 60_000_000,
                max_notional_per_symbol: Decimal::from(1_000),
                max_asset_class_notional: Decimal::from(2_000),
                min_top_depth_usd: Decimal::from(10_000),
                max_spread_bps: Decimal::from(10),
                freeze_on_corporate_action: true,
                restricted_jurisdictions: vec!["US".to_string()],
            },
        };

        let intent = ports::OrderIntent::crypto_spot(
            ports::OrderIntentSpec {
                symbol: Symbol::new("TSLAUSDT"),
                side: Side::Buy,
                quantity: Quantity(Decimal::from(1)),
                order_type: OrderType::Limit,
                price: Some(Price(Decimal::from(100))),
                time_in_force: TimeInForce::GTC,
                strategy_id: "token-alpha".to_string(),
            },
            Some(VenueId::BINANCE_TOKENIZED_SECURITIES),
        )
        .tokenized_security_spot(ComplianceContext {
            regulatory_profile: RegulatoryProfile::AdgmTokenizedSecurity,
            jurisdiction: Some("US".to_string()),
            eligibility_confirmed: true,
            allow_tokenized_securities: true,
            top_depth_usd: Some(Decimal::from(1_000_000)),
            spread_bps: Some(Decimal::ZERO),
            corporate_action_active: Some(false),
            evidence_source: Some("strategy-self-report".to_string()),
            evidence_venue: Some(VenueId::BINANCE_TOKENIZED_SECURITIES),
            evidence_observed_at: Some(0),
        });
        let specs = HashMap::from([(
            VenueId::BINANCE_TOKENIZED_SECURITIES,
            ports::VenueSpec::binance_spot(),
        )]);
        let account_id = AccountId::from("binance-testnet-spot");
        let attestation_key = InstrumentKey::tokenized_security_spot(
            Symbol::new("TSLAUSDT"),
            VenueId::BINANCE_TOKENIZED_SECURITIES,
        );
        let now = hft_core::now_micros();
        let valid_attestation = ports::TokenizedSecuritiesRuntimeAttestation {
            account_id: account_id.clone(),
            venue: VenueId::BINANCE_TOKENIZED_SECURITIES,
            product_type: ProductType::TokenizedSecuritySpot,
            symbol: Symbol::new("TSLAUSDT"),
            source_id: BINANCE_BSTOCKS_EVIDENCE_SOURCE.to_string(),
            observed_at: now,
            jurisdiction: Some("AE".to_string()),
            account_eligible: true,
            account_capability: AccountCapability {
                can_trade_tokenized_securities: true,
                jurisdiction: Some("AE".to_string()),
                kyc_level: Some("verified".to_string()),
                ..Default::default()
            },
            account_symbol_notional: Decimal::ZERO,
            account_asset_class_notional: Decimal::ZERO,
            corporate_action_active: false,
            top_depth_usd: Decimal::from(20_000),
            spread_bps: Decimal::from(5),
        };
        let review_with_config =
            |config: &SystemRiskConfig,
             attestation: Option<ports::TokenizedSecuritiesRuntimeAttestation>| {
                let account = ports::AccountView {
                    account_id: Some(account_id.clone()),
                    tokenized_securities_attestations: attestation
                        .map(|attestation| HashMap::from([(attestation_key.clone(), attestation)]))
                        .unwrap_or_default(),
                    ..Default::default()
                };
                let mut manager = RiskManagerFactory::create_strategy_aware_risk_manager(config);
                manager
                    .review_envelopes_with_venue_specs(
                        to_envelopes(vec![intent.clone()], now),
                        ports::RiskReviewContext::from_account(&account),
                        &specs,
                    )
                    .into_iter()
                    .map(|envelope| envelope.intent)
                    .collect::<Vec<_>>()
            };
        let review = |attestation| review_with_config(&risk_config, attestation);

        let approved = review(Some(valid_attestation.clone()));
        assert_eq!(approved.len(), 1);
        let pending_account = ports::AccountView {
            account_id: Some(account_id.clone()),
            tokenized_securities_attestations: HashMap::from([(
                attestation_key.clone(),
                valid_attestation.clone(),
            )]),
            ..Default::default()
        };
        let mut pending_manager =
            RiskManagerFactory::create_strategy_aware_risk_manager(&risk_config);
        assert!(
            pending_manager
                .review_envelopes_with_venue_specs(
                    to_envelopes(vec![intent.clone()], now),
                    ports::RiskReviewContext {
                        account: &pending_account,
                        exposure: &pending_account,
                        pending_exposure: &[ports::PendingRiskExposure {
                            strategy_id: intent.strategy_id.clone(),
                            symbol: intent.symbol.clone(),
                            quantity: Quantity(Decimal::ONE),
                            asset_class: AssetClass::TokenizedSecurity,
                            product_type: ProductType::TokenizedSecuritySpot,
                            notional: Decimal::from(950),
                            is_passive_post_only: false,
                            cancel_requested: false,
                            reduce_only: false,
                        }],
                    },
                    &specs,
                )
                .is_empty(),
            "pending securities exposure must not reset the securities budget"
        );
        assert_eq!(
            approved[0].compliance_context.regulatory_profile,
            RegulatoryProfile::None
        );
        assert_eq!(
            approved[0].compliance_context.jurisdiction.as_deref(),
            Some("AE")
        );
        assert_eq!(
            approved[0].compliance_context.evidence_source.as_deref(),
            Some(BINANCE_BSTOCKS_EVIDENCE_SOURCE)
        );
        assert!(review(None).is_empty(), "missing runtime attestation");

        let mut stale = valid_attestation.clone();
        stale.observed_at = now.saturating_sub(60_000_001);
        assert!(review(Some(stale)).is_empty(), "stale attestation");

        let mut future_dated = valid_attestation.clone();
        future_dated.observed_at = now.saturating_add(60_000_000);
        assert!(
            review(Some(future_dated)).is_empty(),
            "future-dated attestation"
        );

        let mut wrong_venue = valid_attestation.clone();
        wrong_venue.venue = VenueId::BINANCE;
        assert!(review(Some(wrong_venue)).is_empty(), "wrong venue");

        let mut wrong_product = valid_attestation.clone();
        wrong_product.product_type = ProductType::Spot;
        assert!(review(Some(wrong_product)).is_empty(), "wrong product");

        let mut wrong_account = valid_attestation.clone();
        wrong_account.account_id = AccountId::from("other-account");
        assert!(review(Some(wrong_account)).is_empty(), "wrong account");

        let mut wrong_symbol = valid_attestation.clone();
        wrong_symbol.symbol = Symbol::new("AAPLUSDT");
        assert!(review(Some(wrong_symbol)).is_empty(), "wrong symbol");

        let mut unapproved_source = valid_attestation.clone();
        unapproved_source.source_id = "unapproved".to_string();
        assert!(
            review(Some(unapproved_source)).is_empty(),
            "unapproved source"
        );

        let mut restricted_jurisdiction = valid_attestation.clone();
        restricted_jurisdiction.jurisdiction = Some("US".to_string());
        restricted_jurisdiction.account_capability.jurisdiction = Some("US".to_string());
        assert!(
            review(Some(restricted_jurisdiction)).is_empty(),
            "restricted jurisdiction"
        );

        let mut padded_restricted_jurisdiction = valid_attestation.clone();
        padded_restricted_jurisdiction.jurisdiction = Some(" US ".to_string());
        padded_restricted_jurisdiction
            .account_capability
            .jurisdiction = Some(" US ".to_string());
        assert!(
            review(Some(padded_restricted_jurisdiction)).is_empty(),
            "whitespace must not bypass restricted jurisdiction"
        );

        let mut padded_allowed_jurisdiction = valid_attestation.clone();
        padded_allowed_jurisdiction.jurisdiction = Some(" AE ".to_string());
        padded_allowed_jurisdiction.account_capability.jurisdiction = Some(" AE ".to_string());
        let padded_allowed = review(Some(padded_allowed_jurisdiction));
        assert_eq!(padded_allowed.len(), 1);
        assert_eq!(
            padded_allowed[0].compliance_context.jurisdiction.as_deref(),
            Some("AE"),
            "runtime context must emit the normalized jurisdiction"
        );

        let mut unknown_jurisdiction = valid_attestation.clone();
        unknown_jurisdiction.jurisdiction = None;
        unknown_jurisdiction.account_capability.jurisdiction = None;
        assert!(
            review(Some(unknown_jurisdiction)).is_empty(),
            "unknown jurisdiction"
        );

        let mut ineligible = valid_attestation.clone();
        ineligible.account_eligible = false;
        assert!(review(Some(ineligible)).is_empty(), "ineligible account");

        let mut capability_disabled = valid_attestation.clone();
        capability_disabled
            .account_capability
            .can_trade_tokenized_securities = false;
        assert!(
            review(Some(capability_disabled)).is_empty(),
            "tokenized capability disabled"
        );

        let mut corporate_action = valid_attestation.clone();
        corporate_action.corporate_action_active = true;
        assert!(
            review(Some(corporate_action)).is_empty(),
            "corporate action active"
        );

        let mut insufficient_depth = valid_attestation.clone();
        insufficient_depth.top_depth_usd = Decimal::from(9_999);
        assert!(
            review(Some(insufficient_depth)).is_empty(),
            "insufficient depth"
        );

        let mut wide_spread = valid_attestation.clone();
        wide_spread.spread_bps = Decimal::from(11);
        assert!(review(Some(wide_spread)).is_empty(), "wide spread");

        let mut negative_spread = valid_attestation.clone();
        negative_spread.spread_bps = Decimal::from(-1);
        assert!(review(Some(negative_spread)).is_empty(), "negative spread");

        let mut negative_symbol_exposure = valid_attestation.clone();
        negative_symbol_exposure.account_symbol_notional = Decimal::from(-1);
        assert!(
            review(Some(negative_symbol_exposure)).is_empty(),
            "negative symbol exposure"
        );

        let mut negative_asset_class_exposure = valid_attestation.clone();
        negative_asset_class_exposure.account_asset_class_notional = Decimal::from(-1);
        assert!(
            review(Some(negative_asset_class_exposure)).is_empty(),
            "negative asset-class exposure"
        );

        let mut unpriced_intent = intent.clone();
        unpriced_intent.price = None;
        let unpriced_account = ports::AccountView {
            account_id: Some(account_id.clone()),
            tokenized_securities_attestations: HashMap::from([(
                attestation_key.clone(),
                valid_attestation.clone(),
            )]),
            ..Default::default()
        };
        assert!(
            RiskManagerFactory::create_strategy_aware_risk_manager(&risk_config)
                .review_envelopes_with_venue_specs(
                    to_envelopes(vec![unpriced_intent], now),
                    ports::RiskReviewContext::from_account(&unpriced_account),
                    &specs,
                )
                .is_empty(),
            "unpriced tokenized intent"
        );

        let mut symbol_near_limit = valid_attestation.clone();
        symbol_near_limit.account_symbol_notional = Decimal::from(950);
        assert!(
            review(Some(symbol_near_limit)).is_empty(),
            "existing symbol exposure must count toward the cap"
        );

        let mut asset_class_near_limit = valid_attestation.clone();
        asset_class_near_limit.account_asset_class_notional = Decimal::from(1_950);
        assert!(
            review(Some(asset_class_near_limit)).is_empty(),
            "existing asset-class exposure must count toward the cap"
        );

        let mut sell_near_limit = intent.clone();
        sell_near_limit.side = Side::Sell;
        let mut sell_near_limit_attestation = valid_attestation.clone();
        sell_near_limit_attestation.account_symbol_notional = Decimal::from(950);
        sell_near_limit_attestation.account_asset_class_notional = Decimal::from(1_950);
        let sell_near_limit_account = ports::AccountView {
            account_id: Some(account_id.clone()),
            tokenized_securities_attestations: HashMap::from([(
                attestation_key.clone(),
                sell_near_limit_attestation,
            )]),
            ..Default::default()
        };
        assert!(
            RiskManagerFactory::create_strategy_aware_risk_manager(&risk_config)
                .review_envelopes_with_venue_specs(
                    to_envelopes(vec![sell_near_limit], now),
                    ports::RiskReviewContext::from_account(&sell_near_limit_account),
                    &specs,
                )
                .is_empty(),
            "attestation-only admission must not infer covered sells"
        );

        let mut inconsistent_asset_class_exposure = valid_attestation.clone();
        inconsistent_asset_class_exposure.account_symbol_notional = Decimal::from(900);
        assert!(
            review(Some(inconsistent_asset_class_exposure)).is_empty(),
            "asset-class exposure cannot be below one symbol exposure"
        );

        let mut batched_envelope_intent = intent.clone();
        batched_envelope_intent.quantity = Quantity(Decimal::from(6));
        let batched_account = ports::AccountView {
            account_id: Some(account_id.clone()),
            tokenized_securities_attestations: HashMap::from([(
                attestation_key.clone(),
                valid_attestation.clone(),
            )]),
            ..Default::default()
        };
        assert_eq!(
            RiskManagerFactory::create_strategy_aware_risk_manager(&risk_config)
                .review_envelopes_with_venue_specs(
                    to_envelopes(
                        vec![batched_envelope_intent.clone(), batched_envelope_intent],
                        now
                    ),
                    ports::RiskReviewContext::from_account(&batched_account),
                    &specs,
                )
                .len(),
            1,
            "envelope admission must retain the tokenized batch cap"
        );

        let mut second_intent = intent.clone();
        second_intent.symbol = Symbol::new("AAPLUSDT");
        let second_key = InstrumentKey::tokenized_security_spot(
            second_intent.symbol.clone(),
            VenueId::BINANCE_TOKENIZED_SECURITIES,
        );
        let mut inconsistent_asset_class_attestation = valid_attestation.clone();
        inconsistent_asset_class_attestation.symbol = second_intent.symbol.clone();
        inconsistent_asset_class_attestation.account_asset_class_notional = Decimal::ONE;
        let inconsistent_asset_class_account = ports::AccountView {
            account_id: Some(account_id.clone()),
            tokenized_securities_attestations: HashMap::from([
                (attestation_key.clone(), valid_attestation.clone()),
                (second_key, inconsistent_asset_class_attestation),
            ]),
            ..Default::default()
        };
        assert_eq!(
            RiskManagerFactory::create_strategy_aware_risk_manager(&risk_config)
                .review_envelopes_with_venue_specs(
                    to_envelopes(vec![intent.clone(), second_intent], now),
                    ports::RiskReviewContext::from_account(&inconsistent_asset_class_account),
                    &specs,
                )
                .len(),
            1,
            "batch attestation must agree on asset-class exposure"
        );

        let non_tokenized = ports::OrderIntent::crypto_spot(
            ports::OrderIntentSpec {
                symbol: Symbol::new("BTCUSDT"),
                side: Side::Buy,
                quantity: Quantity(Decimal::from(1)),
                order_type: OrderType::Limit,
                price: Some(Price(Decimal::from(100))),
                time_in_force: TimeInForce::GTC,
                strategy_id: "crypto-alpha".to_string(),
            },
            Some(VenueId::BINANCE),
        );
        let non_tokenized_specs =
            HashMap::from([(VenueId::BINANCE, ports::VenueSpec::binance_spot())]);
        let empty_account = ports::AccountView::default();
        assert_eq!(
            RiskManagerFactory::create_strategy_aware_risk_manager(&risk_config)
                .review_envelopes_with_venue_specs(
                    to_envelopes(vec![non_tokenized], now),
                    ports::RiskReviewContext::from_account(&empty_account),
                    &non_tokenized_specs,
                )
                .len(),
            1
        );

        let no_corporate_action_freeze = SystemRiskConfig {
            tokenized_securities: TokenizedSecuritiesRiskConfig {
                freeze_on_corporate_action: false,
                ..risk_config.tokenized_securities.clone()
            },
            ..risk_config.clone()
        };
        assert!(
            review_with_config(&no_corporate_action_freeze, Some(valid_attestation.clone()),)
                .is_empty(),
            "corporate-action freeze must be configured"
        );

        let unconfigured_limit = SystemRiskConfig {
            tokenized_securities: TokenizedSecuritiesRiskConfig {
                min_top_depth_usd: Decimal::ZERO,
                ..risk_config.tokenized_securities.clone()
            },
            ..risk_config.clone()
        };
        assert!(
            review_with_config(&unconfigured_limit, Some(valid_attestation.clone())).is_empty(),
            "all tokenized limits must be configured"
        );

        let unconfigured_evidence_age = SystemRiskConfig {
            tokenized_securities: TokenizedSecuritiesRiskConfig {
                evidence_max_age_us: 0,
                ..risk_config.tokenized_securities.clone()
            },
            ..risk_config.clone()
        };
        assert!(
            review_with_config(&unconfigured_evidence_age, Some(valid_attestation.clone()))
                .is_empty(),
            "attestation freshness limit must be configured"
        );

        let independent_evidence_age = SystemRiskConfig {
            staleness_threshold_us: u64::MAX,
            ..risk_config.clone()
        };
        let mut stale_with_fresh_market_data = valid_attestation.clone();
        stale_with_fresh_market_data.observed_at = now.saturating_sub(60_000_001);
        assert!(
            review_with_config(
                &independent_evidence_age,
                Some(stale_with_fresh_market_data)
            )
            .is_empty(),
            "market-data staleness must not extend attestation freshness"
        );

        let disabled_config = SystemRiskConfig {
            tokenized_securities: TokenizedSecuritiesRiskConfig {
                allow_trading: false,
                ..risk_config.tokenized_securities.clone()
            },
            ..risk_config.clone()
        };
        assert!(
            review_with_config(
                &disabled_config,
                Some(ports::TokenizedSecuritiesRuntimeAttestation {
                    observed_at: hft_core::now_micros(),
                    ..valid_attestation
                }),
            )
            .is_empty(),
            "allow_trading remains a fail-closed gate"
        );
    }

    #[test]
    fn projected_exposure_does_not_net_opposite_orders_across_venues() {
        let config = SystemRiskConfig {
            risk_type: "Default".to_string(),
            global_position_limit: Decimal::from(100),
            global_notional_limit: Decimal::from(1_000),
            max_orders_per_second: 100,
            staleness_threshold_us: u64::MAX,
            max_daily_loss: Decimal::from(10_000),
            max_drawdown_pct: 5.0,
            ..Default::default()
        };
        let base = RiskManagerFactory::create_account_reviewer(&config);
        let manager = ProjectedExposureRiskManager::new(
            base,
            config.global_position_limit,
            config.global_notional_limit,
        );
        let now = hft_core::now_micros();
        let intent = |venue, side| {
            ports::OrderIntent::crypto_spot(
                ports::OrderIntentSpec {
                    symbol: Symbol::new("BTCUSDT"),
                    side,
                    quantity: Quantity(Decimal::from(60)),
                    order_type: OrderType::Limit,
                    price: Some(Price(Decimal::ONE)),
                    time_in_force: TimeInForce::GTC,
                    strategy_id: "cross-venue".to_string(),
                },
                Some(venue),
            )
        };

        let approved = manager.filter_envelopes(
            to_envelopes(
                vec![
                    intent(VenueId::BINANCE, Side::Buy),
                    intent(VenueId::BITGET, Side::Sell),
                ],
                now,
            ),
            &ports::AccountView::default(),
        );

        assert_eq!(approved.len(), 1);
    }
}
