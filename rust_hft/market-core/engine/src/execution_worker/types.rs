use futures::{
    stream::{FuturesUnordered, StreamFuture},
    StreamExt,
};
use hft_core::{AccountId, HftError, Price, Quantity, Symbol, VenueId};
use ports::{ExecutionEvent, OrderIntentEnvelope};
use std::collections::HashSet;
use std::pin::Pin;
use tokio::time::{Duration, Instant};

pub(super) enum IndexedExecutionStreamItem {
    Event {
        client_idx: usize,
        result: Result<ExecutionEvent, HftError>,
    },
    Completed {
        client_idx: usize,
    },
}

pub(super) type IndexedExecutionStream =
    Pin<Box<dyn futures::Stream<Item = IndexedExecutionStreamItem> + Send>>;

/// Select one source at a time and return it with the item. A held item parks only
/// its own source. Polling that source again acknowledges a replayable batch.
#[derive(Default)]
pub(super) struct PrivateStreams(FuturesUnordered<StreamFuture<IndexedExecutionStream>>);

impl PrivateStreams {
    pub(super) fn clear(&mut self) {
        self.0.clear();
    }

    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(super) fn push(&mut self, stream: IndexedExecutionStream) {
        self.0.push(stream.into_future());
    }

    pub(super) async fn next_with_source(
        &mut self,
    ) -> Option<(IndexedExecutionStreamItem, IndexedExecutionStream)> {
        while let Some((item, source)) = self.0.next().await {
            if let Some(item) = item {
                return Some((item, source));
            }
        }
        None
    }

    pub(super) async fn next(&mut self) -> Option<IndexedExecutionStreamItem> {
        let (item, source) = self.next_with_source().await?;
        self.push(source);
        Some(item)
    }
}

pub(super) const STREAM_RECOVERY_RETRY_INTERVAL: Duration = Duration::from_secs(1);

pub(super) fn arrival_price(envelope: &OrderIntentEnvelope) -> Option<Price> {
    envelope.lifecycle.arrival_price
}

/// 客户端选择策略
#[derive(Debug, Clone, Copy, Default)]
pub enum ClientSelectionStrategy {
    /// 基于符号名称的一致性哈希（确保同一品种总是路由到同一客户端）
    #[default]
    ConsistentHash,
    /// 轮询策略（负载均衡，但可能将同品种分散到不同客户端）
    RoundRobin,
}

#[derive(Debug, Clone)]
pub(super) struct TrackedOrder {
    pub(super) symbol: Symbol,
    pub(super) strategy_id: String,
    pub(super) venue: Option<VenueId>,
    pub(super) account_id: Option<AccountId>,
    pub(super) side: hft_core::Side,
    pub(super) limit_price: Option<Price>,
    pub(super) remaining_quantity: Quantity,
    pub(super) processed_fill_ids: HashSet<String>,
}

#[derive(Debug, Clone)]
pub(super) struct PendingAck {
    pub(super) symbol: Symbol,
    pub(super) submitted_at: Instant,
    pub(super) cancel_sent: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct ExecutionSpanSnapshot {
    pub(super) intent_to_risk_us: Option<u64>,
    pub(super) risk_to_write_us: Option<u64>,
    pub(super) userspace_write_us: Option<u64>,
    pub(super) write_to_response_us: Option<u64>,
    pub(super) write_to_private_ack_us: Option<u64>,
    pub(super) write_to_private_report_us: Option<u64>,
    pub(super) intent_to_private_report_us: Option<u64>,
}

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct ExecutionTimeline {
    pub(super) client_idx: usize,
    pub(super) intent_emitted_mono_us: Option<u64>,
    pub(super) risk_completed_mono_us: Option<u64>,
    pub(super) write_started_mono_us: Option<u64>,
    pub(super) write_returned_mono_us: Option<u64>,
    pub(super) response_received_mono_us: Option<u64>,
    pub(super) private_ack_received_mono_us: Option<u64>,
    pub(super) private_report_received_mono_us: Option<u64>,
}

impl ExecutionTimeline {
    pub(super) fn from_lifecycle(
        lifecycle: &ports::OrderIntentLifecycle,
        client_idx: usize,
    ) -> Self {
        Self {
            client_idx,
            intent_emitted_mono_us: lifecycle.timing.intent_emitted_mono_us,
            risk_completed_mono_us: lifecycle.timing.risk_completed_mono_us,
            ..Self::default()
        }
    }

    pub(super) fn apply_submission(&mut self, attempt: &ports::ExecutionSubmissionAttempt) {
        self.write_started_mono_us = attempt.userspace_write_started_mono_us;
        self.write_returned_mono_us = attempt.userspace_write_returned_mono_us;
        self.response_received_mono_us = attempt.response_received_mono_us;
    }

    pub(super) fn apply_private(
        &mut self,
        kind: ports::PrivateOrderEventKind,
        received_mono_us: u64,
    ) {
        match kind {
            ports::PrivateOrderEventKind::Ack => {
                self.private_ack_received_mono_us = Some(received_mono_us)
            }
            ports::PrivateOrderEventKind::Report => {
                self.private_report_received_mono_us = Some(received_mono_us)
            }
        }
    }

    pub(super) fn spans(&self) -> ExecutionSpanSnapshot {
        let elapsed = |start: Option<u64>, end: Option<u64>| {
            start
                .zip(end)
                .and_then(|(start, end)| end.checked_sub(start))
        };
        ExecutionSpanSnapshot {
            intent_to_risk_us: elapsed(self.intent_emitted_mono_us, self.risk_completed_mono_us),
            risk_to_write_us: elapsed(self.risk_completed_mono_us, self.write_started_mono_us),
            userspace_write_us: elapsed(self.write_started_mono_us, self.write_returned_mono_us),
            write_to_response_us: elapsed(
                self.write_returned_mono_us,
                self.response_received_mono_us,
            ),
            write_to_private_ack_us: elapsed(
                self.write_returned_mono_us,
                self.private_ack_received_mono_us,
            ),
            write_to_private_report_us: elapsed(
                self.write_returned_mono_us,
                self.private_report_received_mono_us,
            ),
            intent_to_private_report_us: elapsed(
                self.intent_emitted_mono_us,
                self.private_report_received_mono_us,
            ),
        }
    }
}
