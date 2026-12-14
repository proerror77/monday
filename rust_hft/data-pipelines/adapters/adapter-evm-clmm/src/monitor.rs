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

struct Discard;
impl BackfillCommitSink for Discard {
    fn promote(&self, _: BackfillBatch) -> Result<(), EvmFeedError> {
        Ok(())
    }
}

pub struct ClmmMonitor<T: EvmRpcTransport> {
    rpc: Arc<T>,
    config: Startup,
    profile: ChainFinalityProfile,
    processor: SpeculativeHeadProcessor<T>,
    metrics: Arc<OnchainFeedMetricsAtomic>,
    state: Option<ClmmPoolState>,
    tip: Option<(u64, B256)>,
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
            processor,
            metrics,
            state: None,
            tip: None,
            latched: false,
        })
    }

    pub fn state(&self) -> Option<&ClmmPoolState> {
        if self.latched {
            None
        } else {
            self.state.as_ref()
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
        let (sequence, hash) = self.tip.ok_or(Error::Invalid("no verified tip"))?;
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
                block_number: self.tip.map_or(0, |t| t.0),
                reason: error.to_string(),
            },
        };
        apply_onchain_fault_to_engine(engine, &fault, key.venue, Some(&key.symbol), now);
    }

    /// Replay all verified receipts from the configured initialization block. Never accept
    /// caller-supplied tick maps as recovery evidence. Publish only after a finalized check.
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

    async fn rebuild(&mut self) -> Result<(), Error> {
        if self.rpc.eth_chain_id().await? != self.profile.chain_id {
            return Err(Error::Invalid("wrong recovery chain"));
        }
        let finalized = self
            .rpc
            .eth_get_block_by_number(BlockTag::Finalized)
            .await?
            .ok_or(Error::Invalid("missing finalized header"))?;
        if self.tip.is_some_and(|(n, _)| n > finalized.number) {
            return Err(Error::Invalid("finality behind local tip"));
        }
        let backfill = BlockBackfillCoordinator::new(self.profile.clone(), self.rpc.clone(), 64)?;
        let mut staged = None;
        let mut tip = None;
        backfill
            .backfill_range(
                self.config.initialize_block,
                finalized.number,
                None,
                &Discard,
                |blocks| {
                    for block in blocks {
                        if block.header.transactions.is_none() {
                            return Err("missing transaction list".into());
                        }
                        replay(self.config.spec, &mut staged, &block.receipts)
                            .map_err(|e| e.to_string())?;
                        if staged.is_none() {
                            return Err("missing initialization at configured height".into());
                        }
                        tip = Some((block.header.number, block.header.hash));
                    }
                    Ok(())
                },
            )
            .await?;
        let anchor = (finalized.number, finalized.hash);
        if tip != Some(anchor) {
            return Err(Error::Invalid("finalized history changed"));
        }
        let pool = staged.ok_or(Error::Invalid("uninitialized pool"))?;
        self.verify(&pool, anchor).await?;
        self.processor = SpeculativeHeadProcessor::new(
            self.profile.clone(),
            self.rpc.clone(),
            self.metrics.clone(),
        )?;
        self.state = Some(pool);
        self.tip = tip;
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
        if let Err(error) = self.advance(header).await {
            self.trip(engine, now, &error);
            return Err(error);
        }
        Ok(())
    }

    async fn advance(&mut self, header: EvmBlockHeader) -> Result<(), Error> {
        let (number, hash) = self.tip.ok_or(Error::Invalid("missing anchor"))?;
        let events = self.processor.process_new_head(header).await?;
        for event in events {
            if let Some(f) = OnchainFeedFault::from_feed_event(&event) {
                return Err(Error::Fault(f));
            }
            match event {
                ChainFeedEvent::SpeculativeBlock {
                    header, receipts, ..
                } => {
                    if Some(header.number) != number.checked_add(1) || header.parent_hash != hash {
                        self.metrics.record_reorg_resync();
                        return Err(Error::Fault(OnchainFeedFault::ReorgResyncRequired {
                            chain_id: self.profile.chain_id,
                            common_ancestor_block: None,
                            old_tip_hash: hash,
                            new_tip_hash: header.hash,
                        }));
                    }
                    // On any error the latch discards this state until a full replay.
                    let mut staged = self.state.take();
                    replay(self.config.spec, &mut staged, &receipts)?;
                    self.state = staged;
                    self.tip = Some((header.number, header.hash));
                }
                _ => return Err(Error::Invalid("unexpected feed event")),
            }
        }
        Ok(())
    }

    pub async fn check_window(&mut self, engine: &mut Engine, now: Timestamp) -> Result<(), Error> {
        let pool = self.state().ok_or(Error::Invalid("resync required"))?;
        let tip = self.tip.ok_or(Error::Invalid("missing anchor"))?;
        if let Err(error) = self.verify(pool, tip).await {
            self.trip(engine, now, &error);
            return Err(error);
        }
        Ok(())
    }

    async fn verify(&self, pool: &ClmmPoolState, (number, hash): (u64, B256)) -> Result<(), Error> {
        let expected = ClmmExpectedState::new(pool, number)?;
        let block = BlockTag::Number(number);
        let queries = expected.queries(block);
        let responses = retry_on_state_lag(&self.profile.state_lag_backoff_ms, || {
            self.rpc.batch_state_queries(&queries)
        })
        .await?;
        let header = self.rpc.eth_get_block_by_number(block).await?;
        if !header.is_some_and(|h| h.number == number && h.hash == hash) {
            self.metrics.record_reorg_resync();
            return Err(Error::Invalid("window hash changed"));
        }
        if let Err(reason) = expected.verify(number, &responses) {
            self.metrics.record_window_drift();
            return Err(Error::Drift(reason));
        }
        self.metrics.record_verified_block(number);
        Ok(())
    }
}
