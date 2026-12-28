//! ReplayDriver dispatches market packets, not periodic strategy timers.
//! Fire a due timer on the first packet at or after its epoch boundary.
//! For a late packet, sample the preceding book before observing this packet.
//! Risk, submission and fills still run at the actual packet time.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use hft_core::TOP5_DEPTH;
use hft_factor_dsl::{FactorAst, FactorTerminal};
use ports::{
    AccountView, ExecutionEvent, LedgerReadView, MarketEvent, OrderIntent, Strategy,
    StrategyContext,
};
use strategy_formula::FormulaStrategy;

use super::Request;

// The native validator has already restricted this tree to registered book fields.
fn needs_top5(ast: &FactorAst) -> bool {
    match ast {
        FactorAst::Terminal(FactorTerminal::Field(name)) => name.contains("_top5"),
        FactorAst::Terminal(FactorTerminal::Constant(_)) => false,
        FactorAst::Call { args, .. } => args.iter().any(needs_top5),
    }
}

pub(super) struct ClockedFormula {
    pub(super) depth_fault: Option<Arc<AtomicBool>>,
    inner: FormulaStrategy,
    interval: u64,
    to_us: u64,
    latency_us: u64,
    last_bucket: Option<u64>,
}

impl ClockedFormula {
    pub(super) fn new(inner: FormulaStrategy, request: &Request) -> Self {
        Self {
            depth_fault: needs_top5(&request.formula).then(Arc::default),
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
        // Inspect the assembled book, since a delta can remove the fifth level.
        // The driver owns the boxed strategy, so retain a fault for receipt validation.
        if let Some(fault) = &self.depth_fault {
            if context.book.is_none_or(|book| {
                book.bid_prices.len() < TOP5_DEPTH || book.ask_prices.len() < TOP5_DEPTH
            }) {
                fault.store(true, Ordering::Relaxed);
                return Vec::new();
            }
        }
        // Do not let the simulator's final deadline drain imply fills outside the split.
        if now + self.latency_us >= self.to_us {
            return Vec::new();
        }
        let boundary = now - now % self.interval;
        let previous = self.last_bucket.replace(boundary);
        let due = previous != Some(boundary);
        if due && boundary < now {
            let intents = self.inner.on_clock_with_ledger(boundary, ledger);
            self.inner.on_market_event_with_context(event, context);
            return intents;
        }
        // On an exact boundary after a gap, let the native clock reset the
        // stale series before recording the new sample. Skip all empty buckets.
        if previous.is_some_and(|last| boundary - last > self.interval) {
            self.inner.on_clock_with_ledger(boundary, ledger);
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
