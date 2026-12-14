//! Window-boundary batched RPC state self-check (`WindowStateVerifier`) and fail-closed
//! `FeedValidityGate` / `Engine` escalation bridge helpers.
//!
//! Drift detected against canonical on-chain state NEVER silently mutates or repairs local
//! state — it increments `window_drift_count` and escalates to `FeedValidityGate` (`Gapped`
//! + synchronous protective cancel-all + explicit resync required).

#![forbid(unsafe_code)]

use crate::profile::{BlockTag, ChainFinalityProfile};
use crate::rpc::{retry_on_state_lag, EvmRpcTransport};
use crate::types::{
    BatchRpcRequest, BatchRpcResponse, EvmFeedError, OnchainFeedFault, OnchainFeedMetricsAtomic,
};
use std::sync::Arc;

/// Caller-supplied on-chain invariant checker (implemented by P2-3 Polymarket settlement
/// balance/allowance/resolution checks and P2-4 Uni v3/v4 `slot0`/`liquidity`/`ticks`).
pub trait ExpectedOnchainState: Send + Sync {
    /// Builds the ordered batch of read-only `eth_call` / `eth_getStorageAt` queries for `block`.
    fn queries(&self, block: BlockTag) -> Vec<BatchRpcRequest>;

    /// Verifies returned RPC state values against local projected state (`Err(reason)` = drift).
    fn verify(&self, block_number: u64, responses: &[BatchRpcResponse]) -> Result<(), String>;
}

/// Outcome of one window-boundary batched RPC state self-check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StateCheckOutcome {
    Verified {
        chain_id: u64,
        block_number: u64,
    },
    DriftDetected {
        chain_id: u64,
        block_number: u64,
        reason: String,
    },
}

impl StateCheckOutcome {
    /// Converts a detected drift into an [`OnchainFeedFault`] for `FeedValidityGate` escalation.
    pub fn into_fault(self) -> Option<OnchainFeedFault> {
        match self {
            Self::Verified { .. } => None,
            Self::DriftDetected {
                chain_id,
                block_number,
                reason,
            } => Some(OnchainFeedFault::WindowStateDrift {
                chain_id,
                block_number,
                reason,
            }),
        }
    }
}

/// Executes batched RPC state self-checks at window boundaries with state-lag retry backoff.
#[derive(Debug)]
pub struct WindowStateVerifier<T: EvmRpcTransport> {
    profile: ChainFinalityProfile,
    transport: Arc<T>,
    metrics: Arc<OnchainFeedMetricsAtomic>,
}

impl<T: EvmRpcTransport> WindowStateVerifier<T> {
    pub fn new(
        profile: ChainFinalityProfile,
        transport: Arc<T>,
        metrics: Arc<OnchainFeedMetricsAtomic>,
    ) -> Result<Self, EvmFeedError> {
        profile.validate()?;
        Ok(Self {
            profile,
            transport,
            metrics,
        })
    }

    pub fn metrics(&self) -> &Arc<OnchainFeedMetricsAtomic> {
        &self.metrics
    }

    /// Runs batched `eth_call` / `eth_getStorageAt` queries pinned to `block_number`, advancing
    /// `last_verified_block` monotonically on match or incrementing `window_drift_count` on drift.
    pub async fn verify_window_boundary<E: ExpectedOnchainState + ?Sized>(
        &self,
        block_number: u64,
        expected: &E,
    ) -> Result<StateCheckOutcome, EvmFeedError> {
        let responses = self.query_at(block_number, expected, None).await?;
        let outcome = self.evaluate_unpublished(block_number, expected, &responses);
        if matches!(outcome, StateCheckOutcome::Verified { .. }) {
            self.metrics.record_verified_block(block_number);
        }
        Ok(outcome)
    }

    /// Bind the number-pinned batch to a previously verified header before advancing metrics.
    pub(crate) async fn query_at<E: ExpectedOnchainState + ?Sized>(
        &self,
        block_number: u64,
        expected: &E,
        expected_hash: Option<alloy_primitives::B256>,
    ) -> Result<Vec<BatchRpcResponse>, EvmFeedError> {
        let queries = expected.queries(BlockTag::Number(block_number));
        let responses = retry_on_state_lag(&self.profile.state_lag_backoff_ms, || async {
            self.transport.batch_state_queries(&queries).await
        })
        .await?;

        if responses.len() != queries.len() {
            return Err(EvmFeedError::RpcProtocol(format!(
                "batch state check returned {} responses for {} queries",
                responses.len(),
                queries.len()
            )));
        }

        if let Some(hash) = expected_hash {
            let header = self
                .transport
                .eth_get_block_by_number(BlockTag::Number(block_number))
                .await?;
            if !header.is_some_and(|h| h.number == block_number && h.hash == hash) {
                return Err(EvmFeedError::BackfillIntegrity {
                    block_number,
                    reason: "window block changed during state check".into(),
                });
            }
        }
        Ok(responses)
    }

    /// Count drift immediately. The caller publishes a successful watermark at commit.
    pub(crate) fn evaluate_unpublished<E: ExpectedOnchainState + ?Sized>(
        &self,
        block_number: u64,
        expected: &E,
        responses: &[BatchRpcResponse],
    ) -> StateCheckOutcome {
        match expected.verify(block_number, responses) {
            Ok(()) => StateCheckOutcome::Verified {
                chain_id: self.profile.chain_id,
                block_number,
            },
            Err(reason) => {
                self.metrics.record_window_drift();
                StateCheckOutcome::DriftDetected {
                    chain_id: self.profile.chain_id,
                    block_number,
                    reason,
                }
            }
        }
    }
}

/// Bridges an on-chain fault (`ReorgResyncRequired`, `BloomVerificationTimeout`, or
/// `WindowStateDrift`) directly into `P0-1` [`engine::FeedValidityGate`], latching an external
/// fault (`Gapped` + synchronous protective cancel-all) that cannot auto-clear on ordinary
/// market snapshots until [`clear_onchain_fault_on_feed_validity`] is invoked post-resync.
#[cfg(feature = "engine-bridge")]
pub fn apply_onchain_fault_to_feed_validity(
    gate: &mut engine::FeedValidityGate,
    _fault: &OnchainFeedFault,
    venue: hft_core::VenueId,
    symbol: Option<&hft_core::Symbol>,
    now_us: hft_core::Timestamp,
) -> engine::FeedTransitionOutcome {
    gate.trip_external_fault(Some(venue), symbol, now_us)
}

/// Clears a latched on-chain fault on [`engine::FeedValidityGate`] after backfill resync and
/// state verification succeed. Recovery still requires a fresh post-resync market seed.
#[cfg(feature = "engine-bridge")]
pub fn clear_onchain_fault_on_feed_validity(
    gate: &mut engine::FeedValidityGate,
    venue: hft_core::VenueId,
    symbol: Option<&hft_core::Symbol>,
    now_us: hft_core::Timestamp,
) -> usize {
    gate.clear_external_fault(Some(venue), symbol, now_us)
}

/// Bridges an on-chain fault directly into [`engine::Engine`], latching `FeedValidityGate` into
/// `Gapped`, updating atomic transition counters, and dispatching synchronous protective
/// cancel-all for all affected open orders.
#[cfg(feature = "engine-bridge")]
pub fn apply_onchain_fault_to_engine(
    engine: &mut engine::Engine,
    fault: &OnchainFeedFault,
    venue: hft_core::VenueId,
    symbol: Option<&hft_core::Symbol>,
    now_us: hft_core::Timestamp,
) -> engine::FeedTransitionOutcome {
    engine.trigger_external_feed_fault(venue, symbol, now_us, fault.reason_label())
}

/// Clears a latched on-chain fault on [`engine::Engine`] after resync and state verification
/// succeed, re-enabling normal post-resync market seed recovery.
#[cfg(feature = "engine-bridge")]
pub fn clear_onchain_fault_on_engine(
    engine: &mut engine::Engine,
    venue: hft_core::VenueId,
    symbol: Option<&hft_core::Symbol>,
    now_us: hft_core::Timestamp,
) -> usize {
    engine.clear_external_feed_fault(venue, symbol, now_us)
}
