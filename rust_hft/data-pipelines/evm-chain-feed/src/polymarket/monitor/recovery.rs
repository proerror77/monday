//! Build a separate, contiguous ring. Publish it only after strict state verification.
#![forbid(unsafe_code)]

use super::*;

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
            .finalized()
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
        let mut window = self.check(block.number, block.hash, expected, None).await?;
        if let Some(fault) = window.outcome().into_fault() {
            self.latch(engine, block.number, fault, now);
            return Ok((block, window));
        }

        let head = self
            .startup
            .transport
            .eth_get_block_by_number(BlockTag::Latest)
            .await?
            .ok_or_else(|| EvmFeedError::RpcProtocol("missing latest Polygon block".into()))?;
        let minimum = self
            .heads
            .reorg_ring()
            .tip()
            .map_or(block.number, |tip| tip.number.max(block.number));
        if head.number < minimum
            || head.number - block.number >= fresh.reorg_ring().capacity() as u64
        {
            return Err(integrity(
                head.number,
                "stale head or Polygon catch-up exceeds ring capacity",
            ));
        }
        if head.number > block.number {
            self.catch_up(&mut fresh, &block, &head).await?;
            window = self.check(block.number, block.hash, expected, None).await?;
            let current = self
                .startup
                .transport
                .eth_get_block_by_number(BlockTag::Number(head.number))
                .await?;
            if !current.is_some_and(|h| h.number == head.number && h.hash == head.hash) {
                return Err(integrity(
                    head.number,
                    "Polygon head changed during state recheck",
                ));
            }
        } else if head.hash != block.hash {
            return Err(integrity(
                head.number,
                "latest conflicts with finalized anchor",
            ));
        }
        if let Some(fault) = window.outcome().into_fault() {
            self.latch(engine, block.number, fault, now);
        } else {
            self.heads = fresh;
            self.recovery_floor = None;
            clear_onchain_fault_on_engine(engine, VenueId::POLYMARKET, None, now);
        }
        Ok((block, window))
    }

    async fn catch_up(
        &self,
        fresh: &mut SpeculativeHeadProcessor<T>,
        anchor: &PolygonBlock,
        head: &EvmBlockHeader,
    ) -> Result<(), EvmFeedError> {
        let mut parent = anchor.hash;
        for number in anchor.number + 1..=head.number {
            let header = self
                .startup
                .transport
                .eth_get_block_by_number(BlockTag::Number(number))
                .await?
                .filter(|h| h.number == number && h.parent_hash == parent)
                .ok_or_else(|| {
                    integrity(number, "missing or discontinuous Polygon catch-up block")
                })?;
            parent = ingest(fresh, header).await?.hash;
        }
        if parent != head.hash {
            return Err(integrity(
                head.number,
                "Polygon head changed during catch-up",
            ));
        }
        Ok(())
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
