#![allow(unused_imports)]
use crate::aggregation::MarketView;
use crate::engine_dedup::AccountingEventDeduper;
use crate::*;
use hft_core::{
    now_micros, HftError, LatencyCaptureBoundary, LatencyStage, MarketDataTimestamps, OrderType,
    Price, Quantity, Side, Symbol, VenueId, VenueSymbol,
};
use ports::{
    AggregateTradeMetadata, AggregatedBar, ExecutionEvent, MarketEvent, OrderIntent,
    OrderIntentEnvelope, OrderIntentLifecycle, Trade, TradeStreamMode,
};
use rust_decimal::Decimal;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::sync::Arc;

mod dispatch;
mod lifecycle;
mod recovery;
mod risk_admission;

pub(super) struct ClockCaptureStrategy {
    pub(super) interval: u64,
    pub(super) calls: std::sync::Arc<std::sync::Mutex<Vec<u64>>>,
}

impl ports::Strategy for ClockCaptureStrategy {
    fn on_market_event(
        &mut self,
        _event: &ports::MarketEvent,
        _account: &ports::AccountView,
    ) -> Vec<ports::OrderIntent> {
        Vec::new()
    }

    fn clock_interval_micros(&self) -> Option<u64> {
        Some(self.interval)
    }

    fn on_clock(
        &mut self,
        timestamp: u64,
        _account: &ports::AccountView,
    ) -> Vec<ports::OrderIntent> {
        self.calls.lock().unwrap().push(timestamp);
        Vec::new()
    }

    fn on_execution_event(
        &mut self,
        _event: &ports::ExecutionEvent,
        _account: &ports::AccountView,
    ) -> Vec<ports::OrderIntent> {
        Vec::new()
    }

    fn name(&self) -> &str {
        "clock-capture"
    }
}

pub(super) struct SingleVenueStub {
    pub(super) id: String,
    pub(super) calls: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
}

impl SingleVenueStub {
    pub(super) fn new(id: &str, calls: std::sync::Arc<std::sync::Mutex<Vec<String>>>) -> Self {
        Self {
            id: id.to_string(),
            calls,
        }
    }
}

impl ports::Strategy for SingleVenueStub {
    fn on_market_event(
        &mut self,
        _event: &ports::MarketEvent,
        _account: &ports::AccountView,
    ) -> Vec<ports::OrderIntent> {
        self.calls.lock().unwrap().push(self.id.clone());
        Vec::new()
    }
    fn on_execution_event(
        &mut self,
        _event: &ports::ExecutionEvent,
        _account: &ports::AccountView,
    ) -> Vec<ports::OrderIntent> {
        Vec::new()
    }
    fn name(&self) -> &str {
        &self.id
    }
    fn venue_scope(&self) -> ports::VenueScope {
        ports::VenueScope::Single
    }
}

pub(super) struct CrossVenueStub {
    pub(super) id: String,
    pub(super) calls: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
}

impl CrossVenueStub {
    pub(super) fn new(id: &str, calls: std::sync::Arc<std::sync::Mutex<Vec<String>>>) -> Self {
        Self {
            id: id.to_string(),
            calls,
        }
    }
}

impl ports::Strategy for CrossVenueStub {
    fn on_market_event(
        &mut self,
        _event: &ports::MarketEvent,
        _account: &ports::AccountView,
    ) -> Vec<ports::OrderIntent> {
        self.calls.lock().unwrap().push(self.id.clone());
        Vec::new()
    }
    fn on_execution_event(
        &mut self,
        _event: &ports::ExecutionEvent,
        _account: &ports::AccountView,
    ) -> Vec<ports::OrderIntent> {
        Vec::new()
    }
    fn name(&self) -> &str {
        &self.id
    }
    fn venue_scope(&self) -> ports::VenueScope {
        ports::VenueScope::Cross
    }
}

pub(super) fn test_intent() -> OrderIntent {
    OrderIntent {
        symbol: Symbol::new("BTCUSDT"),
        asset_class: hft_core::AssetClass::Crypto,
        product_type: hft_core::ProductType::Spot,
        compliance_context: hft_core::ComplianceContext::default(),
        side: hft_core::Side::Buy,
        quantity: Quantity::from_f64(1.0).unwrap(),
        order_type: hft_core::OrderType::Limit,
        price: Some(Price::from_f64(100.0).unwrap()),
        time_in_force: hft_core::TimeInForce::GTC,
        strategy_id: "test".to_string(),
        target_venue: Some(VenueId::MOCK),
    }
}

pub(super) fn execution_test_market_for_venue(
    received_at: u64,
    ask: f64,
    venue: VenueId,
) -> MarketView {
    let symbol = Symbol::new("BTCUSDT");
    let mut book = aggregation::TopNSnapshot::new(symbol.clone(), 5);
    book.update_from_snapshot(&ports::MarketSnapshot {
        symbol: symbol.clone(),
        timestamp: received_at,
        bids: vec![ports::BookLevel::new_unchecked(ask - 0.01, 10.0)],
        asks: vec![ports::BookLevel::new_unchecked(ask, 10.0)],
        sequence: 7,
        source_venue: Some(venue),
        timestamps: hft_core::MarketDataTimestamps::local_only(
            hft_core::LocalReceiveTimestamp::new(received_at),
        ),

        provider_identity: None,
    });
    MarketView {
        orderbooks: [(VenueSymbol::new(venue, symbol), Arc::new(book))]
            .into_iter()
            .collect(),
        arbitrage_opportunities: Vec::new(),
        timestamp: received_at,
        version: 1,
    }
}

pub(crate) fn execution_test_market(received_at: u64, ask: f64) -> MarketView {
    execution_test_market_for_venue(received_at, ask, VenueId::MOCK)
}

pub(super) struct RecordingPortfolio {
    pub(super) account_snapshot: SnapshotContainer<AccountView>,
    pub(super) updates: std::sync::Arc<std::sync::Mutex<Vec<HashMap<Symbol, Price>>>>,
}

impl RecordingPortfolio {
    pub(super) fn new(
        updates: std::sync::Arc<std::sync::Mutex<Vec<HashMap<Symbol, Price>>>>,
    ) -> Self {
        Self {
            account_snapshot: SnapshotContainer::new(AccountView::default()),
            updates,
        }
    }
}

impl ports::PortfolioManager for RecordingPortfolio {
    fn register_order(
        &mut self,
        _order_id: hft_core::OrderId,
        _symbol: Symbol,
        _side: hft_core::Side,
    ) -> bool {
        true
    }

    fn on_execution_event(&mut self, _event: &ports::ExecutionEvent) {}

    fn reader(&self) -> Arc<dyn snapshot::SnapshotReader<AccountView>> {
        self.account_snapshot.reader()
    }

    fn update_market_prices(&mut self, prices: &HashMap<Symbol, Price>) {
        self.updates.lock().unwrap().push(prices.clone());
    }

    fn export_state(&self) -> ports::PortfolioState {
        ports::PortfolioState {
            account_view: AccountView::default(),
            total_fees: Decimal::ZERO,
            order_meta: HashMap::new(),
            market_prices: HashMap::new(),
            processed_fill_ids: HashMap::new(),
            processed_fee_ids: HashMap::new(),
            recent_accounting_event_ids: Vec::new(),
            reconciliation_exceptions: Vec::new(),
            canonical_state_digest: None,
        }
    }

    fn import_state(&mut self, _state: ports::PortfolioState) {}
}

pub(super) fn venue_snapshot(venue: VenueId, sequence: u64, bid: f64, ask: f64) -> MarketEvent {
    MarketEvent::Snapshot(ports::MarketSnapshot {
        symbol: Symbol::new("BTCUSDT"),
        timestamp: now_micros(),
        bids: vec![ports::BookLevel::new_unchecked(bid, 10.0)],
        asks: vec![ports::BookLevel::new_unchecked(ask, 10.0)],
        sequence,
        source_venue: Some(venue),
        timestamps: Default::default(),

        provider_identity: None,
    })
}

pub(super) struct EmittingStrategy {
    pub(super) id: String,
    pub(super) emitted_strategy_id: Option<String>,
    pub(super) delay: std::time::Duration,
}

impl ports::Strategy for EmittingStrategy {
    fn on_market_event(
        &mut self,
        _event: &ports::MarketEvent,
        _account: &ports::AccountView,
    ) -> Vec<ports::OrderIntent> {
        std::thread::sleep(self.delay);
        let mut intent = test_intent();
        intent.strategy_id = self
            .emitted_strategy_id
            .clone()
            .unwrap_or_else(|| self.id.clone());
        vec![intent]
    }

    fn on_execution_event(
        &mut self,
        _event: &ports::ExecutionEvent,
        _account: &ports::AccountView,
    ) -> Vec<ports::OrderIntent> {
        Vec::new()
    }

    fn name(&self) -> &str {
        &self.id
    }
}

pub(super) struct AccountingEventCounter(pub(super) std::sync::Arc<std::sync::atomic::AtomicUsize>);

pub(super) struct TighteningRisk;

impl ports::RiskManager for TighteningRisk {
    fn review_envelopes_with_venue_specs(
        &mut self,
        mut envelopes: Vec<OrderIntentEnvelope>,
        _: ports::RiskReviewContext<'_>,
        _: &HashMap<VenueId, VenueSpec>,
    ) -> Vec<OrderIntentEnvelope> {
        for envelope in &mut envelopes {
            envelope.lifecycle.max_order_quantity = Some(rust_decimal::Decimal::new(5, 1));
        }
        envelopes
    }
    fn on_execution_event(&mut self, _: &ExecutionEvent) {}
    fn emergency_stop(&mut self) -> Result<(), HftError> {
        Ok(())
    }
    fn get_risk_metrics(&self) -> HashMap<String, rust_decimal::Decimal> {
        HashMap::new()
    }
    fn should_halt_trading(&self, _: &AccountView) -> bool {
        false
    }
    fn risk_metrics(&self) -> ports::RiskMetrics {
        ports::RiskManager::risk_metrics(&AccountingEventCounter(Default::default()))
    }
}

impl ports::RiskManager for AccountingEventCounter {
    fn review_envelopes_with_venue_specs(
        &mut self,
        envelopes: Vec<OrderIntentEnvelope>,
        _context: ports::RiskReviewContext<'_>,
        _venue_specs: &HashMap<VenueId, VenueSpec>,
    ) -> Vec<OrderIntentEnvelope> {
        envelopes
    }

    fn on_execution_event(&mut self, event: &ExecutionEvent) {
        if matches!(
            event,
            ExecutionEvent::Fill { .. } | ExecutionEvent::FeeCharged { .. }
        ) {
            self.0.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        }
    }

    fn emergency_stop(&mut self) -> Result<(), HftError> {
        Ok(())
    }

    fn get_risk_metrics(&self) -> HashMap<String, rust_decimal::Decimal> {
        HashMap::new()
    }

    fn should_halt_trading(&self, _account: &AccountView) -> bool {
        false
    }

    fn risk_metrics(&self) -> ports::RiskMetrics {
        ports::RiskMetrics {
            max_drawdown: rust_decimal::Decimal::ZERO,
            current_drawdown: rust_decimal::Decimal::ZERO,
            var_1d: rust_decimal::Decimal::ZERO,
            leverage: rust_decimal::Decimal::ZERO,
            concentration_risk: rust_decimal::Decimal::ZERO,
            order_rate: rust_decimal::Decimal::ZERO,
            last_update: 0,
        }
    }
}
