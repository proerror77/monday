#![forbid(unsafe_code)]

use super::*;

const MAX_RECOVERY_CATCHUP_ROUNDS: usize = 4;

struct Discard;
impl BackfillCommitSink for Discard {
    fn promote(&self, _: BackfillBatch) -> Result<(), EvmFeedError> {
        Ok(())
    }
}

impl<T: EvmRpcTransport> ClmmMonitor<T> {
    pub(super) async fn rebuild(&mut self) -> Result<(), Error> {
        if self.rpc.eth_chain_id().await? != self.profile.chain_id {
            return Err(Error::Invalid("wrong recovery chain"));
        }
        let anchor = self.block_id(BlockTag::Finalized).await?;
        if anchor.0 < self.config.initialize_block
            || self.live.tip.is_some_and(|(n, _)| n > anchor.0)
        {
            return Err(Error::Invalid(
                "finality behind local tip or initialization",
            ));
        }
        let mut fresh = ReplayState::new(SpeculativeHeadProcessor::new(
            self.profile.clone(),
            self.rpc.clone(),
            self.metrics.clone(),
        )?);
        self.replay_history(&mut fresh, anchor.0).await?;
        let head = self.catch_up(&mut fresh, anchor).await?;

        let before = self.block_id(BlockTag::Finalized).await?;
        let pool = fresh
            .pool
            .as_ref()
            .ok_or(Error::Invalid("uninitialized pool"))?;
        self.verify(pool, head).await?;
        let after = self.block_id(BlockTag::Finalized).await?;
        let ring = fresh.processor.reorg_ring();
        for (number, hash) in [anchor, before, after] {
            if !(anchor.0..=head.0).contains(&number)
                || ring.get_by_number(number).is_none_or(|b| b.hash != hash)
            {
                return Err(Error::Invalid("finalized block outside verified history"));
            }
        }
        if after.0 < before.0 || self.block_id(BlockTag::Latest).await? != head {
            return Err(Error::Invalid("recovery head or finality changed"));
        }

        // No fallible work or await between publication and clearing the latch.
        fresh.finalized = Some(after);
        self.live = fresh;
        self.metrics.record_verified_block(head.0);
        Ok(())
    }

    async fn block_id(&self, tag: BlockTag) -> Result<BlockId, Error> {
        let h = self
            .rpc
            .eth_get_block_by_number(tag)
            .await?
            .ok_or(Error::Invalid("missing recovery header"))?;
        Ok((h.number, h.hash))
    }

    // Keep historical replay chunked. Feed the anchor itself through the same
    // processor as live blocks so the ring retains its hash and receipt digest.
    async fn replay_history(&self, fresh: &mut ReplayState<T>, anchor: u64) -> Result<(), Error> {
        if self.config.initialize_block == anchor {
            return Ok(());
        }
        let backfill = BlockBackfillCoordinator::new(self.profile.clone(), self.rpc.clone(), 64)?;
        backfill
            .backfill_range(
                self.config.initialize_block,
                anchor - 1,
                None,
                &Discard,
                |blocks| {
                    for block in blocks {
                        self.check_previous_finality(&block.header)
                            .map_err(|e| e.to_string())?;
                        fresh
                            .apply_block(self.config.spec, &block.header, &block.receipts)
                            .map_err(|e| e.to_string())?;
                    }
                    Ok(())
                },
            )
            .await?;
        Ok(())
    }

    fn check_previous_finality(&self, header: &EvmBlockHeader) -> Result<(), Error> {
        if self
            .live
            .finalized
            .is_some_and(|(n, hash)| n == header.number && hash != header.hash)
        {
            return Err(Error::Invalid("previously finalized history changed"));
        }
        Ok(())
    }

    async fn catch_up(
        &self,
        fresh: &mut ReplayState<T>,
        anchor: BlockId,
    ) -> Result<BlockId, Error> {
        let mut target = anchor;
        let mut next = anchor.0;
        for _ in 0..=MAX_RECOVERY_CATCHUP_ROUNDS {
            for number in next..=target.0 {
                let header = self
                    .rpc
                    .eth_get_block_by_number(BlockTag::Number(number))
                    .await?
                    .ok_or(Error::Invalid("missing catch-up block"))?;
                if header.number != number || (number == target.0 && header.hash != target.1) {
                    return Err(Error::Invalid("catch-up header changed"));
                }
                self.check_previous_finality(&header)?;
                fresh.advance(self.config.spec, header).await?;
            }
            if fresh.tip != Some(target) {
                return Err(Error::Invalid("incomplete catch-up"));
            }
            let latest = self.block_id(BlockTag::Latest).await?;
            if latest == target {
                return Ok(target);
            }
            // The anchor itself occupies one entry in the staged ring.
            if latest.0 <= target.0
                || latest.0 - anchor.0 >= self.profile.reorg_ring_capacity as u64
            {
                return Err(Error::Invalid(
                    "latest rolled back, forked or exceeds recovery capacity",
                ));
            }
            next = target.0 + 1;
            target = latest;
        }
        Err(Error::Invalid("latest did not stabilize"))
    }
}
