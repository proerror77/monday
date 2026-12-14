//! Venue-wide protective bridge. Ordinary matches never release a fault.
#![forbid(unsafe_code)]

mod recovery;

use super::{
    decode_polygon_head, PolygonBlock, PolygonStartup, PolymarketExpectedState, WalletBalances,
    POLYGON,
};
use crate::{
    apply_onchain_fault_to_engine, clear_onchain_fault_on_engine, BlockTag, ChainFeedEvent,
    ChainFinalityProfile, EvmBlockHeader, EvmFeedError, EvmRpcTransport, OnchainFeedFault,
    OnchainFeedMetricsAtomic, SpeculativeHeadProcessor, StateCheckOutcome, WindowStateVerifier,
};
use alloy_primitives::{Bytes, B256, U256};
use engine::Engine;
use hft_core::{Timestamp, VenueId};
use hft_governance_contracts::cold_telemetry::{
    ColdTelemetryError, ExecutionQualityRollup, OnchainStateCheck,
};
use serde::Serialize;
use std::collections::BTreeSet;
use std::sync::Arc;

#[derive(Debug, Clone)]
pub struct PendingSettlement {
    pub submitted_at_block: u64,
    pub grace_blocks: u32,
    pub before: WalletBalances,
}

#[derive(Debug, Clone, Serialize)]
pub struct PolygonWindow {
    pub(super) block: u64,
    pub(super) hash: B256,
    pub(super) expected: PolymarketExpectedState,
    /// Exact RPC return bytes in the deterministic query order, including any tolerated differences.
    return_data: Vec<Bytes>,
    pub(super) drift: Option<String>,
    pub(super) metrics: OnchainStateCheck,
}

impl PolygonWindow {
    pub fn outcome(&self) -> StateCheckOutcome {
        match &self.drift {
            Some(reason) => StateCheckOutcome::DriftDetected {
                chain_id: POLYGON,
                block_number: self.block,
                reason: reason.clone(),
            },
            None => StateCheckOutcome::Verified {
                chain_id: POLYGON,
                block_number: self.block,
            },
        }
    }
    pub fn metrics(&self) -> &OnchainStateCheck {
        &self.metrics
    }
}

enum WindowMode<'a> {
    Live(Option<&'a PendingSettlement>),
    Recovery(&'a mut Vec<(u64, B256)>),
}

pub struct PolygonMonitor<T: EvmRpcTransport> {
    startup: PolygonStartup<T>,
    heads: SpeculativeHeadProcessor<T>,
    verifier: WindowStateVerifier<T>,
    highest_known_finalized_block: u64,
    recovery_floor: Option<u64>,
    neg_risk_adapter_required: bool,
    // A later window cannot silently drop faulted assets or loosen the recovery threshold.
    tokens: BTreeSet<U256>,
    conditions: BTreeSet<B256>,
    tolerance: U256,
}

impl<T: EvmRpcTransport> PolygonMonitor<T> {
    pub fn new(startup: PolygonStartup<T>) -> Result<Self, EvmFeedError> {
        let metrics = Arc::new(OnchainFeedMetricsAtomic::new());
        let profile = ChainFinalityProfile::polygon_pos();
        Ok(Self {
            heads: SpeculativeHeadProcessor::new(
                profile.clone(),
                startup.transport.clone(),
                metrics.clone(),
            )?,
            verifier: WindowStateVerifier::new(profile, startup.transport.clone(), metrics)?,
            highest_known_finalized_block: 0,
            neg_risk_adapter_required: startup.neg_risk_adapter_enabled(),
            startup,
            recovery_floor: None,
            tokens: BTreeSet::new(),
            conditions: BTreeSet::new(),
            tolerance: U256::MAX,
        })
    }

    pub fn snapshot(&self) -> OnchainStateCheck {
        self.verifier.metrics().snapshot(POLYGON, "polymarket")
    }

    /// Add this venue before finalizing the rollup digest. Preserve all other chains.
    pub fn finalize_rollup(
        &self,
        mut rollup: ExecutionQualityRollup,
    ) -> Result<ExecutionQualityRollup, ColdTelemetryError> {
        let checks = rollup.onchain_state_checks.get_or_insert_with(Vec::new);
        checks.retain(|row| row.chain_id != POLYGON || row.venue != "polymarket");
        checks.push(self.snapshot());
        rollup.finalize()
    }

    fn latch(&mut self, engine: &mut Engine, height: u64, fault: OnchainFeedFault, now: Timestamp) {
        self.recovery_floor = Some(
            height
                .max(self.recovery_floor.unwrap_or_default())
                .max(self.snapshot().last_verified_block),
        );
        apply_onchain_fault_to_engine(engine, &fault, VenueId::POLYMARKET, None, now);
    }

    fn fail(
        &mut self,
        engine: &mut Engine,
        height: u64,
        error: EvmFeedError,
        now: Timestamp,
    ) -> EvmFeedError {
        self.latch(
            engine,
            height,
            OnchainFeedFault::WindowStateDrift {
                chain_id: POLYGON,
                block_number: height,
                reason: error.to_string(),
            },
            now,
        );
        error
    }

    /// A duplicate has no new events. Reorgs and timeouts return their fault after cancellation.
    pub async fn process_head(
        &mut self,
        header: EvmBlockHeader,
        engine: &mut Engine,
        now: Timestamp,
    ) -> Result<PolygonHead, EvmFeedError> {
        let height = header.number;
        let events = self
            .heads
            .process_new_head(header)
            .await
            .map_err(|e| self.fail(engine, height, e, now))?;
        self.handle_events(events, engine, height, now)
    }

    pub async fn verify_canonical(
        &mut self,
        engine: &mut Engine,
        now: Timestamp,
    ) -> Result<PolygonHead, EvmFeedError> {
        let height = self.heads.reorg_ring().tip().map_or(0, |b| b.number);
        let result = self.heads.verify_canonical_head().await;
        if let Some(number) = self.heads.reorg_ring().last_verified_canonical_block() {
            self.highest_known_finalized_block = self.highest_known_finalized_block.max(number);
        }
        let events = result.map_err(|e| self.fail(engine, height, e, now))?;
        self.handle_events(events, engine, height, now)
    }

    fn handle_events(
        &mut self,
        events: Vec<ChainFeedEvent>,
        engine: &mut Engine,
        height: u64,
        now: Timestamp,
    ) -> Result<PolygonHead, EvmFeedError> {
        let Some(event) = events.into_iter().next() else {
            return Ok(PolygonHead::NoChange);
        };
        if let Some(fault) = OnchainFeedFault::from_feed_event(&event) {
            self.latch(engine, height, fault, now);
            return Ok(PolygonHead::Fault(event));
        }
        if let ChainFeedEvent::CanonicalBlockVerified {
            block_number,
            block_hash,
            ..
        } = event
        {
            return Ok(PolygonHead::Finalized {
                block_number,
                block_hash,
            });
        }
        decode_polygon_head(&event)
            .map(PolygonHead::Block)
            .map_err(|e| self.fail(engine, height, e, now))
    }

    fn retain_scope(&mut self, expected: &PolymarketExpectedState) {
        if self.recovery_floor.is_none() {
            self.neg_risk_adapter_required = self.startup.neg_risk_adapter_enabled();
            self.tokens.clear();
            self.conditions.clear();
            self.tolerance = expected.tolerance;
        }
        self.tokens.extend(expected.balances.tokens.keys().copied());
        self.conditions.extend(expected.resolved.keys().copied());
        self.tolerance = self.tolerance.min(expected.tolerance);
        self.neg_risk_adapter_required |= expected.neg_risk_adapter_enabled;
    }

    async fn finalized(
        &mut self,
        mode: &mut WindowMode<'_>,
    ) -> Result<Option<EvmBlockHeader>, EvmFeedError> {
        let header = self
            .startup
            .transport
            .eth_get_block_by_number(BlockTag::Finalized)
            .await?;
        if let Some(header) = &header {
            match mode {
                WindowMode::Live(_) => {
                    self.highest_known_finalized_block =
                        self.highest_known_finalized_block.max(header.number);
                }
                WindowMode::Recovery(observed) => observed.push((header.number, header.hash)),
            }
        }
        Ok(header)
    }

    /// Check the tracked tip. A pre-settlement projection expires on finality or at its deadline.
    pub async fn check_window(
        &mut self,
        engine: &mut Engine,
        expected: &PolymarketExpectedState,
        pending: Option<&PendingSettlement>,
        now: Timestamp,
    ) -> Result<PolygonWindow, EvmFeedError> {
        self.retain_scope(expected);
        let Some(tip) = self.heads.reorg_ring().tip() else {
            return Err(self.fail(
                engine,
                0,
                EvmFeedError::InvalidConfig("missing verified Polygon tip".into()),
                now,
            ));
        };
        let (height, hash) = (tip.number, tip.hash);
        let checked = self
            .check(height, hash, expected, WindowMode::Live(pending))
            .await
            .map_err(|e| {
                if matches!(e, EvmFeedError::BackfillIntegrity { .. }) {
                    self.verifier.metrics().record_reorg_resync();
                }
                self.fail(engine, height, e, now)
            })?;
        if let Some(fault) = checked.outcome().into_fault() {
            self.latch(engine, height, fault, now);
        }
        Ok(checked)
    }

    async fn check(
        &mut self,
        height: u64,
        hash: B256,
        expected: &PolymarketExpectedState,
        mut mode: WindowMode<'_>,
    ) -> Result<PolygonWindow, EvmFeedError> {
        if expected.wallet != self.startup.wallet || height < self.snapshot().last_verified_block {
            return Err(EvmFeedError::InvalidConfig(
                "wallet mismatch or stale window".into(),
            ));
        }
        let rpc = &self.startup.transport;
        let chain = rpc.eth_chain_id().await?;
        if chain != POLYGON {
            return Err(EvmFeedError::ChainIdMismatch {
                expected: POLYGON,
                actual: chain,
            });
        }
        let current = rpc
            .eth_get_block_by_number(BlockTag::Number(height))
            .await?;
        if !current.is_some_and(|b| b.number == height && b.hash == hash) {
            return Err(EvmFeedError::BackfillIntegrity {
                block_number: height,
                reason: "noncanonical window tip".into(),
            });
        }
        let mut expected = expected.clone();
        expected.neg_risk_adapter_enabled |= self.neg_risk_adapter_required;
        expected.alternate = None;
        let pre = self.finalized(&mut mode).await?;
        let responses = self
            .verifier
            .query_at(height, &expected, Some(hash))
            .await?;
        let post = self.finalized(&mut mode).await?;
        // Both observations must exist. Never grant grace once the submission itself finalized.
        if let WindowMode::Live(Some(pending)) = mode {
            let start = pending.submitted_at_block;
            if height >= start
                && height - start < u64::from(pending.grace_blocks)
                && pre.is_some()
                && post.is_some()
                && self.highest_known_finalized_block < start
            {
                expected.alternate = Some(pending.before.clone());
            }
        }
        let outcome = self
            .verifier
            .evaluate_unpublished(height, &expected, &responses);
        let drift = match outcome {
            StateCheckOutcome::Verified { .. } => {
                if matches!(mode, WindowMode::Live(_)) {
                    self.verifier.metrics().record_verified_block(height);
                }
                None
            }
            StateCheckOutcome::DriftDetected { reason, .. } => Some(reason),
        };
        Ok(PolygonWindow {
            block: height,
            hash,
            expected,
            return_data: responses
                .into_iter()
                .map(|reply| match reply {
                    crate::BatchRpcResponse::Bytes(bytes) => bytes,
                    crate::BatchRpcResponse::Storage(value) => {
                        Bytes::copy_from_slice(value.as_slice())
                    }
                })
                .collect(),
            drift,
            metrics: self.snapshot(),
        })
    }
}

#[derive(Debug)]
pub enum PolygonHead {
    NoChange,
    Block(PolygonBlock),
    Finalized { block_number: u64, block_hash: B256 },
    Fault(ChainFeedEvent),
}
