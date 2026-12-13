//! Deterministic summary and cryptographic trace hashers for replay runs.

#![forbid(unsafe_code)]

use engine::aggregation::TopNSnapshot;
use engine::FillMarkoutSnapshot;
use hft_core::{Timestamp, VenueSymbol};
use ports::ExecutionEvent;
use std::collections::HashMap;
use std::hash::BuildHasher;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::system_builder::L2QueueTelemetrySnapshot;

/// Complete, bit-exact audit summary emitted by [`super::ReplayDriver`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplaySummary {
    pub fixture_sha256: String,
    pub frame_count: u64,
    pub event_count: u64,
    pub min_event_ts_us: Timestamp,
    pub max_event_ts_us: Timestamp,
    pub crossed_frames: u64,
    pub gapped_frames: u64,
    pub stale_frames: u64,
    pub order_count: u64,
    pub fill_count: u64,
    pub cancel_count: u64,
    pub packet_end_count: u64,
    pub bbo_trace_sha256: String,
    pub execution_events_sha256: String,
    pub ledger_checkpoint_digest: String,
    #[serde(default)]
    pub l2_queue_telemetry: L2QueueTelemetrySnapshot,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fill_markouts_bps: Option<FillMarkoutSnapshot>,
}

/// Deterministic incremental SHA-256 hasher over post-frame BBO snapshots.
#[derive(Debug, Clone)]
pub struct BboTraceHasher {
    hasher: Sha256,
}

impl Default for BboTraceHasher {
    fn default() -> Self {
        Self::new()
    }
}

impl BboTraceHasher {
    pub fn new() -> Self {
        let mut hasher = Sha256::new();
        hasher.update(b"monday.replay.bbo_trace.v1\n");
        Self { hasher }
    }

    /// Observe post-frame orderbooks in deterministic `(venue, symbol)` order.
    ///
    /// Returns `true` if any active non-synthetic book is crossed (`best_bid >= best_ask`).
    pub fn record_orderbooks<S: BuildHasher>(
        &mut self,
        frame_ts_us: Timestamp,
        orderbooks: &HashMap<VenueSymbol, Arc<TopNSnapshot>, S>,
    ) -> bool {
        let mut keys: Vec<&VenueSymbol> = orderbooks.keys().collect();
        keys.sort_unstable_by(|a, b| {
            (a.venue.as_str(), a.symbol.as_str()).cmp(&(b.venue.as_str(), b.symbol.as_str()))
        });
        let mut any_crossed = false;
        for key in keys {
            let book = &orderbooks[key];
            if book.is_synthetic {
                continue;
            }
            let best_bid = book.bid_prices.first().copied();
            let best_bid_qty = book.bid_quantities.first().copied();
            let best_ask = book.ask_prices.first().copied();
            let best_ask_qty = book.ask_quantities.first().copied();
            if let (Some(bid), Some(ask)) = (best_bid, best_ask) {
                if bid.0 >= ask.0 {
                    any_crossed = true;
                }
            }
            self.hasher.update(frame_ts_us.to_le_bytes());
            self.hasher.update(b"|");
            self.hasher.update(key.venue.as_str().as_bytes());
            self.hasher.update(b"|");
            self.hasher.update(key.symbol.as_str().as_bytes());
            self.hasher.update(b"|");
            if let (Some(bp), Some(bq)) = (best_bid, best_bid_qty) {
                self.hasher.update(bp.0.normalize().to_string().as_bytes());
                self.hasher.update(b"@");
                self.hasher.update(bq.0.normalize().to_string().as_bytes());
            } else {
                self.hasher.update(b"-");
            }
            self.hasher.update(b"|");
            if let (Some(ap), Some(aq)) = (best_ask, best_ask_qty) {
                self.hasher.update(ap.0.normalize().to_string().as_bytes());
                self.hasher.update(b"@");
                self.hasher.update(aq.0.normalize().to_string().as_bytes());
            } else {
                self.hasher.update(b"-");
            }
            self.hasher.update(b"\n");
        }
        any_crossed
    }

    pub fn finalize_hex(self) -> String {
        hex::encode(self.hasher.finalize())
    }
}

/// Deterministic incremental SHA-256 hasher and event counter over canonical execution reports.
#[derive(Debug, Clone)]
pub struct ExecutionTraceHasher {
    hasher: Sha256,
    pub order_count: u64,
    pub fill_count: u64,
    pub cancel_count: u64,
}

impl Default for ExecutionTraceHasher {
    fn default() -> Self {
        Self::new()
    }
}

impl ExecutionTraceHasher {
    pub fn new() -> Self {
        let mut hasher = Sha256::new();
        hasher.update(b"monday.replay.execution_trace.v1\n");
        Self {
            hasher,
            order_count: 0,
            fill_count: 0,
            cancel_count: 0,
        }
    }

    pub fn record_event(&mut self, event: &ExecutionEvent) {
        match event {
            ExecutionEvent::OrderNew {
                order_id,
                client_order_id,
                account_id,
                symbol,
                side,
                quantity,
                requested_price,
                arrival_price,
                timestamp,
                venue,
                strategy_id,
            } => {
                self.order_count = self.order_count.saturating_add(1);
                self.hasher.update(b"NEW|");
                self.hasher.update(order_id.0.as_bytes());
                self.hasher.update(b"|");
                self.hasher
                    .update(client_order_id.as_deref().unwrap_or("").as_bytes());
                self.hasher.update(b"|");
                self.hasher
                    .update(account_id.as_ref().map_or("", |a| a.0.as_str()).as_bytes());
                self.hasher.update(b"|");
                self.hasher.update(symbol.as_str().as_bytes());
                self.hasher.update(b"|");
                self.hasher.update(format!("{side:?}").as_bytes());
                self.hasher.update(b"|");
                self.hasher
                    .update(quantity.0.normalize().to_string().as_bytes());
                self.hasher.update(b"|");
                if let Some(p) = requested_price {
                    self.hasher.update(p.0.normalize().to_string().as_bytes());
                }
                self.hasher.update(b"|");
                if let Some(p) = arrival_price {
                    self.hasher.update(p.0.normalize().to_string().as_bytes());
                }
                self.hasher.update(b"|");
                self.hasher.update(timestamp.to_le_bytes());
                self.hasher.update(b"|");
                self.hasher
                    .update(venue.map_or("", |v| v.as_str()).as_bytes());
                self.hasher.update(b"|");
                self.hasher.update(strategy_id.as_bytes());
                self.hasher.update(b"\n");
            }
            ExecutionEvent::OrderAck {
                order_id,
                timestamp,
            } => {
                self.hasher.update(b"ACK|");
                self.hasher.update(order_id.0.as_bytes());
                self.hasher.update(b"|");
                self.hasher.update(timestamp.to_le_bytes());
                self.hasher.update(b"\n");
            }
            ExecutionEvent::OrderReject {
                order_id,
                reason,
                timestamp,
            } => {
                self.hasher.update(b"REJ|");
                self.hasher.update(order_id.0.as_bytes());
                self.hasher.update(b"|");
                self.hasher.update(reason.as_bytes());
                self.hasher.update(b"|");
                self.hasher.update(timestamp.to_le_bytes());
                self.hasher.update(b"\n");
            }
            ExecutionEvent::Fill {
                order_id,
                price,
                quantity,
                timestamp,
                fill_id,
            } => {
                self.fill_count = self.fill_count.saturating_add(1);
                self.hasher.update(b"FILL|");
                self.hasher.update(order_id.0.as_bytes());
                self.hasher.update(b"|");
                self.hasher
                    .update(price.0.normalize().to_string().as_bytes());
                self.hasher.update(b"|");
                self.hasher
                    .update(quantity.0.normalize().to_string().as_bytes());
                self.hasher.update(b"|");
                self.hasher.update(timestamp.to_le_bytes());
                self.hasher.update(b"|");
                self.hasher.update(fill_id.as_bytes());
                self.hasher.update(b"\n");
            }
            ExecutionEvent::FeeCharged {
                order_id,
                amount,
                timestamp,
                fill_id,
            } => {
                self.hasher.update(b"FEE|");
                self.hasher.update(order_id.0.as_bytes());
                self.hasher.update(b"|");
                self.hasher
                    .update(amount.normalize().to_string().as_bytes());
                self.hasher.update(b"|");
                self.hasher.update(timestamp.to_le_bytes());
                self.hasher.update(b"|");
                self.hasher.update(fill_id.as_bytes());
                self.hasher.update(b"\n");
            }
            ExecutionEvent::OrderCanceled {
                order_id,
                timestamp,
            } => {
                self.cancel_count = self.cancel_count.saturating_add(1);
                self.hasher.update(b"CXL|");
                self.hasher.update(order_id.0.as_bytes());
                self.hasher.update(b"|");
                self.hasher.update(timestamp.to_le_bytes());
                self.hasher.update(b"\n");
            }
            ExecutionEvent::CancelRejected {
                order_id,
                client_order_id,
                reason,
                kind,
                timestamp,
            } => {
                self.hasher.update(b"CXL_REJ|");
                self.hasher.update(order_id.0.as_bytes());
                self.hasher.update(b"|");
                self.hasher
                    .update(client_order_id.as_deref().unwrap_or("").as_bytes());
                self.hasher.update(b"|");
                self.hasher.update(reason.as_bytes());
                self.hasher.update(b"|");
                self.hasher.update(format!("{kind:?}").as_bytes());
                self.hasher.update(b"|");
                self.hasher.update(timestamp.to_le_bytes());
                self.hasher.update(b"\n");
            }
            ExecutionEvent::OrderCompleted {
                order_id,
                final_price,
                total_filled,
                timestamp,
            } => {
                self.hasher.update(b"DONE|");
                self.hasher.update(order_id.0.as_bytes());
                self.hasher.update(b"|");
                self.hasher
                    .update(final_price.0.normalize().to_string().as_bytes());
                self.hasher.update(b"|");
                self.hasher
                    .update(total_filled.0.normalize().to_string().as_bytes());
                self.hasher.update(b"|");
                self.hasher.update(timestamp.to_le_bytes());
                self.hasher.update(b"\n");
            }
            ExecutionEvent::OrderModified {
                order_id,
                new_quantity,
                new_price,
                timestamp,
            } => {
                self.hasher.update(b"MOD|");
                self.hasher.update(order_id.0.as_bytes());
                self.hasher.update(b"|");
                if let Some(q) = new_quantity {
                    self.hasher.update(q.0.normalize().to_string().as_bytes());
                }
                self.hasher.update(b"|");
                if let Some(p) = new_price {
                    self.hasher.update(p.0.normalize().to_string().as_bytes());
                }
                self.hasher.update(b"|");
                self.hasher.update(timestamp.to_le_bytes());
                self.hasher.update(b"\n");
            }
            other => {
                self.hasher.update(format!("OTHER|{other:?}\n").as_bytes());
            }
        }
    }

    pub fn finalize_hex(self) -> String {
        hex::encode(self.hasher.finalize())
    }
}
