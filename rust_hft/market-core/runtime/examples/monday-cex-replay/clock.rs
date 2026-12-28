//! ReplayDriver dispatches market packets, not periodic strategy timers.
//! Fire a due timer on the first packet at or after its epoch boundary.
//! For a late packet, sample the preceding book before observing this packet.
//! Risk, submission and fills still run at the actual packet time.

use ports::{
    AccountView, ExecutionEvent, LedgerReadView, MarketEvent, OrderIntent, Strategy,
    StrategyContext,
};
use strategy_formula::FormulaStrategy;

use super::Request;

pub(super) struct ClockedFormula {
    inner: FormulaStrategy,
    interval: u64,
    to_us: u64,
    latency_us: u64,
    last_bucket: Option<u64>,
}

impl ClockedFormula {
    pub(super) fn new(inner: FormulaStrategy, request: &Request) -> Self {
        Self {
            inner,
            interval: request.interval_ms * 1_000,
            to_us: request.to_us,
            latency_us: request.latency_ms * 1_000,
            last_bucket: None,
        }
    }
}

impl Strategy for ClockedFormula {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn clock_interval_micros(&self) -> Option<u64> {
        Some(self.interval)
    }

    fn on_market_event_with_context(
        &mut self,
        event: &MarketEvent,
        context: &StrategyContext<'_>,
    ) -> Vec<OrderIntent> {
        let Some(now) = event
            .timestamps()
            .and_then(|ts| ts.local_receive)
            .map(|t| t.as_micros())
        else {
            return Vec::new();
        };
        let Some(ledger) = context.ledger else {
            return Vec::new();
        };
        // Do not let the simulator's final deadline drain imply fills outside the split.
        if now + self.latency_us >= self.to_us {
            return Vec::new();
        }
        let boundary = now - now % self.interval;
        let due = self.last_bucket.replace(boundary) != Some(boundary);
        if due && boundary < now {
            let intents = self.inner.on_clock_with_ledger(boundary, ledger);
            self.inner.on_market_event_with_context(event, context);
            return intents;
        }
        self.inner.on_market_event_with_context(event, context);
        if due {
            self.inner.on_clock_with_ledger(boundary, ledger)
        } else {
            Vec::new()
        }
    }

    fn on_market_event(&mut self, event: &MarketEvent, account: &AccountView) -> Vec<OrderIntent> {
        self.inner.on_market_event(event, account)
    }

    fn on_execution_event(
        &mut self,
        event: &ExecutionEvent,
        account: &AccountView,
    ) -> Vec<OrderIntent> {
        self.inner.on_execution_event(event, account)
    }

    fn observe_execution_state_with_ledger(
        &mut self,
        event: &ExecutionEvent,
        ledger: &dyn LedgerReadView,
    ) {
        self.inner
            .observe_execution_state_with_ledger(event, ledger);
    }
}
