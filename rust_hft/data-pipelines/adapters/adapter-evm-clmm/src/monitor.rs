#![forbid(unsafe_code)]
use super::{events::replay, ClmmExpectedState, Error, Startup};
use alloy_primitives::B256;
use engine::Engine;
use hft_clmm_book::{project_l2_book, ClmmPoolState, Depth, PoolSpec};
use hft_core::Timestamp;
use hft_evm_chain_feed::*;
use hft_governance_contracts::cold_telemetry::{
    ColdTelemetryError, ExecutionQualityRollup, OnchainStateCheck,
};
use ports::{MarketSnapshot, ProviderBookIdentity};
use std::sync::Arc;

mod recovery;

type BlockId = (u64, B256);

struct ReplayState<T: EvmRpcTransport> {
    processor: SpeculativeHeadProcessor<T>,
    pool: Option<ClmmPoolState>,
    tip: Option<BlockId>,
    finalized: Option<BlockId>,
}

pub struct ClmmMonitor<T: EvmRpcTransport> {
    rpc: Arc<T>,
    config: Startup,
    profile: ChainFinalityProfile,
    metrics: Arc<OnchainFeedMetricsAtomic>,
    live: ReplayState<T>,
    latched: bool,
}

impl<T: EvmRpcTransport> ClmmMonitor<T> {
    pub(super) fn new(
        rpc: Arc<T>,
        profile: ChainFinalityProfile,
        config: Startup,
    ) -> Result<Self, Error> {
        let metrics = Arc::new(OnchainFeedMetricsAtomic::default());
        let processor =
            SpeculativeHeadProcessor::new(profile.clone(), rpc.clone(), metrics.clone())?;
        Ok(Self {
            rpc,
            config,
            profile,
            metrics,
            live: ReplayState::new(processor),
            latched: false,
        })
    }

    pub fn state(&self) -> Option<&ClmmPoolState> {
        if self.latched {
            None
        } else {
            self.live.pool.as_ref()
        }
    }

    pub fn metrics(&self) -> OnchainStateCheck {
        let venue = match self.config.spec {
            PoolSpec::V3(_) => "uniswap_v3",
            PoolSpec::V4 { .. } => "uniswap_v4",
        };
        self.metrics.snapshot(self.profile.chain_id, venue)
    }

    pub fn append_check(
        &self,
        mut rollup: ExecutionQualityRollup,
    ) -> Result<ExecutionQualityRollup, ColdTelemetryError> {
        rollup
            .onchain_state_checks
            .get_or_insert_default()
            .push(self.metrics());
        rollup.finalize()
    }

    pub fn snapshot(&self, depth: Depth, now: Timestamp) -> Result<MarketSnapshot, Error> {
        let pool = self.state().ok_or(Error::Invalid("resync required"))?;
        let (sequence, hash) = self.live.tip.ok_or(Error::Invalid("no verified tip"))?;
        let book = project_l2_book(pool, depth)?;
        let key = &self.config.instrument;
        let spec = self.config.spec;
        let market = match spec {
            PoolSpec::V3(s) => format!("{}:{}", s.chain_id, s.pool_address),
            PoolSpec::V4 { chain_id, key, .. } => {
                format!("{}:{}:{}", chain_id, key.pool_manager, key.pool_id()?)
            }
        };
        Ok(MarketSnapshot {
            symbol: key.symbol.clone(),
            timestamp: now,
            bids: book.bids,
            asks: book.asks,
            sequence,
            source_venue: Some(key.venue),
            timestamps: Default::default(),
            provider_identity: Some(ProviderBookIdentity {
                market,
                book_hash: Some(hash.to_string()),
            }),
            is_synthetic: true,
        })
    }

    fn trip(&mut self, engine: &mut Engine, now: Timestamp, error: &Error) {
        self.latched = true;
        let key = &self.config.instrument;
        let fault = match error {
            Error::Fault(f) => f.clone(),
            _ => OnchainFeedFault::WindowStateDrift {
                chain_id: self.profile.chain_id,
                block_number: self.live.tip.map_or(0, |t| t.0),
                reason: error.to_string(),
            },
        };
        apply_onchain_fault_to_engine(engine, &fault, key.venue, Some(&key.symbol), now);
    }

    /// Replay all verified receipts from the configured initialization block. Never accept
    /// caller-supplied tick maps as recovery evidence. Verify the caught-up tip before publication.
    pub async fn resync(&mut self, engine: &mut Engine, now: Timestamp) -> Result<(), Error> {
        if let Err(error) = self.rebuild().await {
            self.trip(engine, now, &error);
            return Err(error);
        }
        let key = &self.config.instrument;
        if self.latched {
            clear_onchain_fault_on_engine(engine, key.venue, Some(&key.symbol), now);
            self.latched = false;
        }
        Ok(())
    }

    pub async fn process_head(
        &mut self,
        header: EvmBlockHeader,
        engine: &mut Engine,
        now: Timestamp,
    ) -> Result<(), Error> {
        if self.state().is_none() {
            return Err(Error::Invalid("resync required"));
        }
        if let Err(error) = self.live.advance(self.config.spec, header).await {
            self.trip(engine, now, &error);
            return Err(error);
        }
        Ok(())
    }

    pub async fn check_window(&mut self, engine: &mut Engine, now: Timestamp) -> Result<(), Error> {
        let pool = self.state().ok_or(Error::Invalid("resync required"))?;
        let tip = self.live.tip.ok_or(Error::Invalid("missing anchor"))?;
        if let Err(error) = self.verify(pool, tip).await {
            self.trip(engine, now, &error);
            return Err(error);
        }
        self.metrics.record_verified_block(tip.0);
        Ok(())
    }

    async fn verify(&self, pool: &ClmmPoolState, (number, hash): (u64, B256)) -> Result<(), Error> {
        let expected = ClmmExpectedState::new(pool, number)?;
        let block = BlockTag::Number(number);
        let queries = expected.queries(block);
        self.check_hash((number, hash)).await?;
        let responses = retry_on_state_lag(&self.profile.state_lag_backoff_ms, || {
            self.rpc.batch_state_queries(&queries)
        })
        .await?;
        self.check_hash((number, hash)).await?;
        if let Err(reason) = expected.verify(number, &responses) {
            self.metrics.record_window_drift();
            return Err(Error::Drift(reason));
        }
        Ok(())
    }

    async fn check_hash(&self, (number, hash): BlockId) -> Result<(), Error> {
        let header = self
            .rpc
            .eth_get_block_by_number(BlockTag::Number(number))
            .await?;
        if !header.is_some_and(|h| h.number == number && h.hash == hash) {
            self.metrics.record_reorg_resync();
            return Err(Error::Invalid("window hash changed"));
        }
        Ok(())
    }
}

impl<T: EvmRpcTransport> ReplayState<T> {
    fn new(processor: SpeculativeHeadProcessor<T>) -> Self {
        Self {
            processor,
            pool: None,
            tip: None,
            finalized: None,
        }
    }

    fn apply_block(
        &mut self,
        spec: PoolSpec,
        header: &EvmBlockHeader,
        receipts: &[EvmTransactionReceipt],
    ) -> Result<(), Error> {
        // An invalid live block stays behind the fault latch until a full replay.
        replay(spec, &mut self.pool, receipts)?;
        if self.pool.is_none() {
            return Err(Error::Invalid(
                "missing initialization at configured height",
            ));
        }
        self.tip = Some((header.number, header.hash));
        Ok(())
    }

    async fn advance(&mut self, spec: PoolSpec, header: EvmBlockHeader) -> Result<(), Error> {
        let events = self.processor.process_new_head(header).await?;
        for event in events {
            if let Some(f) = OnchainFeedFault::from_feed_event(&event) {
                return Err(Error::Fault(f));
            }
            match event {
                ChainFeedEvent::SpeculativeBlock {
                    header, receipts, ..
                } => {
                    if let Some((number, hash)) = self.tip {
                        if Some(header.number) != number.checked_add(1)
                            || header.parent_hash != hash
                        {
                            self.processor.metrics().record_reorg_resync();
                            return Err(Error::Fault(OnchainFeedFault::ReorgResyncRequired {
                                chain_id: self.processor.profile().chain_id,
                                common_ancestor_block: None,
                                old_tip_hash: hash,
                                new_tip_hash: header.hash,
                            }));
                        }
                    }
                    self.apply_block(spec, &header, &receipts)?;
                }
                _ => return Err(Error::Invalid("unexpected feed event")),
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
