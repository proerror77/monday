//! Wait-free `rtrb` SPSC structured telemetry event ring for off-hot-path NDJSON persistence.

#![forbid(unsafe_code)]

use crate::telemetry::{EngineTelemetry, SelectivityCountersSnapshot};
use serde::{Deserialize, Serialize};
use std::sync::atomic::Ordering;
use std::sync::Arc;

/// Default capacity for the wait-free SPSC structured telemetry event ring.
pub const DEFAULT_TELEMETRY_EVENT_RING_CAPACITY: usize = 16_384;

/// Typed cold execution telemetry record streamed over a wait-free `rtrb` SPSC ring
/// for off-hot-path NDJSON persistence and downstream cold rollup ingestion.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TelemetryEventRecord {
    OrderSubmitted {
        timestamp_us: u64,
        order_id: String,
        symbol: String,
        venue: Option<String>,
        strategy_id: String,
        side: String,
        quantity: String,
        price: Option<String>,
    },
    OrderAck {
        timestamp_us: u64,
        order_id: String,
        ack_latency_us: Option<u64>,
    },
    OrderFill {
        timestamp_us: u64,
        order_id: String,
        fill_id: String,
        price: String,
        quantity: String,
        fill_latency_us: Option<u64>,
        end_to_end_latency_us: Option<u64>,
    },
    OrderReject {
        timestamp_us: u64,
        order_id: String,
        reason: String,
    },
    OrderCancel {
        timestamp_us: u64,
        order_id: String,
    },
    SelectivitySnapshot {
        timestamp_us: u64,
        counters: SelectivityCountersSnapshot,
    },
    FillMarkout {
        timestamp_us: u64,
        fill_ts_us: u64,
        order_id: String,
        fill_id: String,
        venue: String,
        symbol: String,
        side: String,
        fill_price: String,
        fill_qty: String,
        fee_bps: String,
        h0s: String,
        h1s: String,
        h2s: String,
        h4s: String,
        h8s: String,
        h16s: String,
    },
}

/// Wait-free SPSC producer end for cold structured telemetry records.
/// Never blocks; increments `telemetry.counters.telemetry_events_dropped` when full.
pub struct TelemetryEventProducer {
    producer: rtrb::Producer<TelemetryEventRecord>,
    telemetry: Arc<EngineTelemetry>,
}

impl TelemetryEventProducer {
    #[inline]
    pub fn try_push(&mut self, record: TelemetryEventRecord) -> bool {
        match self.producer.push(record) {
            Ok(()) => true,
            Err(_) => {
                self.telemetry
                    .counters
                    .telemetry_events_dropped
                    .fetch_add(1, Ordering::Relaxed);
                false
            }
        }
    }

    #[inline]
    pub fn is_abandoned(&self) -> bool {
        self.producer.is_abandoned()
    }
}

/// Wait-free SPSC consumer end drained on a dedicated cold OS writer thread.
pub struct TelemetryEventConsumer {
    consumer: rtrb::Consumer<TelemetryEventRecord>,
}

impl TelemetryEventConsumer {
    pub fn drain_batch(&mut self, out: &mut Vec<TelemetryEventRecord>, max_items: usize) -> usize {
        let mut count = 0;
        while count < max_items {
            match self.consumer.pop() {
                Ok(record) => {
                    out.push(record);
                    count += 1;
                }
                Err(_) => break,
            }
        }
        count
    }

    #[inline]
    pub fn is_abandoned(&self) -> bool {
        self.consumer.is_abandoned()
    }
}

/// Create a bounded wait-free SPSC ring for structured cold telemetry records.
pub fn create_telemetry_event_ring(
    capacity: usize,
    telemetry: Arc<EngineTelemetry>,
) -> (TelemetryEventProducer, TelemetryEventConsumer) {
    let (producer, consumer) = rtrb::RingBuffer::new(capacity.max(1));
    (
        TelemetryEventProducer {
            producer,
            telemetry,
        },
        TelemetryEventConsumer { consumer },
    )
}
