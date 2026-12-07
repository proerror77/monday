use risk::{PortfolioBudgetIndex, PortfolioBudgetSpec};

use crate::system_builder::{PortfolioSpec, RuntimeStrategyConfig};

pub use risk::PortfolioBudgetRiskManager;

pub(crate) fn to_budget_specs(definitions: &[PortfolioSpec]) -> Vec<PortfolioBudgetSpec> {
    definitions
        .iter()
        .map(|spec| PortfolioBudgetSpec {
            name: spec.name.clone(),
            strategies: spec.strategies.clone(),
            max_notional: spec.max_notional,
            max_position: spec.max_position,
        })
        .collect()
}

pub(crate) fn to_strategy_names(strategies: &[RuntimeStrategyConfig]) -> Vec<String> {
    strategies.iter().map(|s| s.name.clone()).collect()
}

/// Strategy-to-portfolio metadata view retained on `SystemRuntime`.
#[derive(Debug, Clone)]
pub struct PortfolioManager {
    definitions: Vec<PortfolioSpec>,
    index: PortfolioBudgetIndex,
}

impl PortfolioManager {
    pub fn new(definitions: Vec<PortfolioSpec>, strategies: &[RuntimeStrategyConfig]) -> Self {
        let index = PortfolioBudgetIndex::new(
            to_budget_specs(&definitions),
            &to_strategy_names(strategies),
        );
        Self { definitions, index }
    }

    pub fn has_portfolios(&self) -> bool {
        self.index.has_portfolios()
    }

    pub fn portfolio_specs(&self) -> &[PortfolioSpec] {
        &self.definitions
    }

    pub fn portfolios_for_strategy(&self, strategy_name: &str) -> Vec<String> {
        self.index.portfolios_for_strategy(strategy_name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hft_core::{OrderType, Price, Quantity, Side, Symbol, TimeInForce, VenueId};
    use ports::RiskManager;
    use rust_decimal::Decimal;
    use std::collections::HashMap;

    #[test]
    fn shared_portfolio_budget_accumulates_across_strategies() {
        let base =
            crate::RiskManagerFactory::create_strategy_aware_risk_manager(&crate::RiskConfig {
                risk_type: "Default".to_string(),
                global_position_limit: Decimal::from(1_000),
                global_notional_limit: Decimal::from(100_000),
                max_orders_per_second: 100,
                staleness_threshold_us: u64::MAX,
                max_daily_loss: Decimal::from(10_000),
                max_drawdown_pct: 5.0,
                ..Default::default()
            });
        let mut manager = crate::RiskManagerFactory::create_portfolio_budget_risk_manager(
            base,
            &[PortfolioSpec {
                name: "shared".to_string(),
                strategies: vec!["alpha-a".to_string(), "alpha-b".to_string()],
                max_notional: Some(Decimal::from(100)),
                max_position: None,
                ..Default::default()
            }],
            &[],
        );
        let intent = |strategy: &str| {
            ports::OrderIntent::crypto_spot(
                ports::OrderIntentSpec {
                    symbol: Symbol::new("BTCUSDT"),
                    side: Side::Buy,
                    quantity: Quantity(Decimal::from(60)),
                    order_type: OrderType::Limit,
                    price: Some(Price(Decimal::ONE)),
                    time_in_force: TimeInForce::GTC,
                    strategy_id: strategy.to_string(),
                },
                Some(VenueId::BINANCE),
            )
        };

        let envelope = |intent, emitted_at| {
            let mut lifecycle = ports::OrderIntentLifecycle::default();
            lifecycle.timing.intent_emitted_mono_us = Some(emitted_at);
            ports::OrderIntentEnvelope::new(intent, lifecycle)
        };
        let specs = HashMap::from([(VenueId::BINANCE, ports::VenueSpec::binance_spot())]);
        let account = ports::AccountView::default();
        let approved = manager.review_envelopes_with_venue_specs(
            vec![
                envelope(intent("alpha-a"), 1),
                envelope(intent("alpha-b"), 2),
            ],
            ports::RiskReviewContext::from_account(&account),
            &specs,
        );

        assert_eq!(approved.len(), 1);
        assert_eq!(approved[0].lifecycle.timing.intent_emitted_mono_us, Some(1));
    }
}
