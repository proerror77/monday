//! Build a separate, contiguous ring. Publish it only after strict state verification.
#![forbid(unsafe_code)]

use super::*;

const MAX_RECOVERY_CATCHUP_ROUNDS: usize = 4;

impl<T: EvmRpcTransport> PolygonMonitor<T> {
    /// Re-seed the receipt ring from a fresh finalized block and recheck without grace.
    /// The engine still needs a fresh market snapshot after the latch clears.
    pub async fn resync(
        &mut self,
        engine: &mut Engine,
        expected: &PolymarketExpectedState,
        now: Timestamp,
    ) -> Result<(PolygonBlock, PolygonWindow), EvmFeedError> {
        let floor = self
            .recovery_floor
            .ok_or_else(|| EvmFeedError::InvalidConfig("no outstanding Polygon fault".into()))?;
        // Persist the union even if scope validation, RPC, or verification fails.
        self.retain_scope(expected);
        if !self
            .tokens
            .iter()
            .all(|id| expected.balances.tokens.contains_key(id))
            || !self
                .conditions
                .iter()
                .all(|id| expected.resolved.contains_key(id))
            || expected.tolerance > self.tolerance
        {
            return Err(EvmFeedError::InvalidConfig(
                "incomplete or weaker recovery check".into(),
            ));
        }
        let header = self
            .startup
            .transport
            .eth_get_block_by_number(BlockTag::Finalized)
            .await?
            .filter(|h| h.number >= floor && h.number >= self.highest_known_finalized_block)
            .ok_or_else(|| EvmFeedError::RpcProtocol("finalized tip has not caught up".into()))?;
        let mut fresh = SpeculativeHeadProcessor::new(
            ChainFinalityProfile::polygon_pos(),
            self.startup.transport.clone(),
            self.verifier.metrics().clone(),
        )?;
        let block = ingest(&mut fresh, header.clone()).await?;
        if !fresh.verify_canonical_block(&header).await? {
            return Err(integrity(header.number, "invalid finalized anchor"));
        }
        let mut observed = vec![(header.number, header.hash)];
        let window = self
            .check(
                block.number,
                block.hash,
                expected,
                WindowMode::Recovery(&mut observed),
            )
            .await?;
        if let Some(fault) = window.outcome().into_fault() {
            self.latch(engine, block.number, fault, now);
            return Ok((block, window));
        }

        let head = self.catch_up(&mut fresh, block).await?;
        let mut window = self
            .check(
                head.number,
                head.hash,
                expected,
                WindowMode::Recovery(&mut observed),
            )
            .await?;
        if let Some(fault) = window.outcome().into_fault() {
            // A speculative fault must not require the head itself to finalize before retry.
            self.latch(engine, header.number, fault, now);
        } else {
            // A later matching read cannot erase an earlier fork or rollback.
            let mut finalized = header.number;
            for (number, hash) in observed {
                if !(header.number..=head.number).contains(&number) {
                    return Err(integrity(
                        number,
                        "finalized Polygon block outside recovery range",
                    ));
                }
                if fresh.reorg_ring().get_by_number(number).map(|b| b.hash) != Some(hash) {
                    return Err(integrity(
                        number,
                        "finalized Polygon hash conflicts with recovery ring",
                    ));
                }
                finalized = finalized.max(number);
            }
            // No fallible work or suspension between publication and release.
            self.heads = fresh;
            self.highest_known_finalized_block = finalized;
            self.verifier.metrics().record_verified_block(head.number);
            window.metrics = self.snapshot();
            self.recovery_floor = None;
            clear_onchain_fault_on_engine(engine, VenueId::POLYMARKET, None, now);
        }
        Ok((head, window))
    }

    async fn latest(&self) -> Result<EvmBlockHeader, EvmFeedError> {
        self.startup
            .transport
            .eth_get_block_by_number(BlockTag::Latest)
            .await?
            .ok_or_else(|| EvmFeedError::RpcProtocol("missing latest Polygon block".into()))
    }

    async fn catch_up(
        &self,
        fresh: &mut SpeculativeHeadProcessor<T>,
        mut tip: PolygonBlock,
    ) -> Result<PolygonBlock, EvmFeedError> {
        let anchor = tip.number;
        let capacity = fresh.reorg_ring().capacity() as u64;
        let mut target = self.latest().await?;
        if self
            .heads
            .reorg_ring()
            .tip()
            .is_some_and(|old| target.number < old.number)
        {
            return Err(integrity(target.number, "stale Polygon head"));
        }
        for _ in 0..MAX_RECOVERY_CATCHUP_ROUNDS {
            if target.number < tip.number || target.number - anchor >= capacity {
                return Err(integrity(
                    target.number,
                    "Polygon rollback or catch-up exceeds ring capacity",
                ));
            }
            while tip.number < target.number {
                let number = tip.number + 1;
                let header = self
                    .startup
                    .transport
                    .eth_get_block_by_number(BlockTag::Number(number))
                    .await?
                    .filter(|h| h.number == number && h.parent_hash == tip.hash)
                    .ok_or_else(|| {
                        integrity(number, "missing or discontinuous Polygon catch-up block")
                    })?;
                tip = ingest(fresh, header).await?;
            }
            if tip.hash != target.hash {
                return Err(integrity(
                    tip.number,
                    "Polygon head changed during catch-up",
                ));
            }
            target = self.latest().await?;
            if target.number == tip.number && target.hash == tip.hash {
                return Ok(tip);
            }
            if target.number <= tip.number {
                return Err(integrity(
                    target.number,
                    "Polygon head replaced during catch-up",
                ));
            }
        }
        Err(integrity(
            target.number,
            "Polygon catch-up round limit exceeded",
        ))
    }
}

async fn ingest<T: EvmRpcTransport>(
    fresh: &mut SpeculativeHeadProcessor<T>,
    header: EvmBlockHeader,
) -> Result<PolygonBlock, EvmFeedError> {
    let number = header.number;
    let events = fresh.process_new_head(header).await?;
    match events.as_slice() {
        [event @ ChainFeedEvent::SpeculativeBlock { .. }] => decode_polygon_head(event),
        _ => Err(integrity(
            number,
            "Polygon recovery receipt or continuity failure",
        )),
    }
}

fn integrity(block_number: u64, reason: &str) -> EvmFeedError {
    EvmFeedError::BackfillIntegrity {
        block_number,
        reason: reason.into(),
    }
}
