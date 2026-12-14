//! Decode only recognized topics after verifying the complete receipt set.
#![forbid(unsafe_code)]

use super::{abi::*, PolymarketPolygonContracts, POLYGON};
use crate::{
    compute_receipts_log_digest, speculative::receipts_match_header, BackfillBatch, ChainFeedEvent,
    EvmBlockHeader, EvmFeedError, EvmLog, EvmTransactionReceipt,
};
use alloy_primitives::{Address, B256, U256};
use alloy_sol_types::SolEvent;
use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "event")]
pub enum PolygonEvent {
    OrderFilled(OrderFilled),
    OrdersMatched(OrdersMatched),
    ConditionResolution(ConditionResolution),
    TransferSingle(TransferSingle),
    TransferBatch(TransferBatch),
}

#[derive(Debug, Clone, Serialize)]
pub struct PolygonLog {
    pub emitter: Address,
    pub transaction_hash: B256,
    pub log_index: u64,
    pub event: PolygonEvent,
}

#[derive(Debug, Clone, Serialize)]
pub struct PolygonBlock {
    pub(super) number: u64,
    pub(super) hash: B256,
    pub(super) parent_hash: B256,
    pub(super) events_digest: B256,
    pub(super) logs: Vec<PolygonLog>,
}

impl PolygonBlock {
    pub fn number(&self) -> u64 {
        self.number
    }
    pub fn hash(&self) -> B256 {
        self.hash
    }
    pub fn logs(&self) -> &[PolygonLog] {
        &self.logs
    }
}

fn decode<E: SolEvent>(log: &EvmLog) -> Result<E, EvmFeedError> {
    let event = E::decode_raw_log_validate(log.topics.iter().copied(), &log.data)
        .map_err(|err| EvmFeedError::AbiDecode(err.to_string()))?;
    let encoded = event.encode_log_data();
    if encoded.topics() != log.topics || encoded.data != log.data {
        return Err(EvmFeedError::AbiDecode(
            "noncanonical event encoding".into(),
        ));
    }
    Ok(event)
}

fn decode_log(log: &EvmLog) -> Result<Option<PolygonEvent>, EvmFeedError> {
    let Some(&topic) = log.topics.first() else {
        return Ok(None);
    };
    let manifest = PolymarketPolygonContracts::default();
    if !manifest
        .roles()
        .iter()
        .any(|role| role.address == log.address)
    {
        return Ok(None);
    }
    let exchange = matches!(
        topic,
        OrderFilled::SIGNATURE_HASH | OrdersMatched::SIGNATURE_HASH
    );
    let ctf = matches!(
        topic,
        ConditionResolution::SIGNATURE_HASH
            | TransferSingle::SIGNATURE_HASH
            | TransferBatch::SIGNATURE_HASH
    );
    // Polygon blocks also contain unrelated logs. Never interpret an unknown topic as a fill.
    if !exchange && !ctf {
        return Ok(None);
    }
    if (exchange && !manifest.exchanges().contains(&log.address))
        || (ctf && log.address != manifest.conditional_tokens.address)
    {
        return Err(EvmFeedError::AbiDecode(format!(
            "Polymarket contract role mismatch for {} and {topic}",
            log.address
        )));
    }
    Ok(Some(match topic {
        OrderFilled::SIGNATURE_HASH => PolygonEvent::OrderFilled(decode(log)?),
        OrdersMatched::SIGNATURE_HASH => PolygonEvent::OrdersMatched(decode(log)?),
        ConditionResolution::SIGNATURE_HASH => {
            let resolution: ConditionResolution = decode(log)?;
            let slots = resolution.payout_numerators.len();
            let sum = resolution
                .payout_numerators
                .iter()
                .try_fold(U256::ZERO, |a, b| a.checked_add(*b));
            if !(2..=256).contains(&slots)
                || U256::from(slots) != resolution.outcome_slot_count
                || sum.is_none_or(|v| v.is_zero())
            {
                return Err(EvmFeedError::AbiDecode("invalid CTF payouts".into()));
            }
            PolygonEvent::ConditionResolution(resolution)
        }
        TransferSingle::SIGNATURE_HASH => PolygonEvent::TransferSingle(decode(log)?),
        TransferBatch::SIGNATURE_HASH => {
            let batch: TransferBatch = decode(log)?;
            if batch.ids.len() != batch.values.len() {
                return Err(EvmFeedError::AbiDecode("unequal transfer arrays".into()));
            }
            PolygonEvent::TransferBatch(batch)
        }
        _ => return Ok(None),
    }))
}

fn decode_block(
    header: &EvmBlockHeader,
    receipts: &[EvmTransactionReceipt],
    digest: B256,
) -> Result<PolygonBlock, EvmFeedError> {
    if header.transactions.is_none()
        || !receipts_match_header(header, receipts)
        || compute_receipts_log_digest(receipts) != digest
        || receipts.iter().any(|r| !r.status && !r.logs.is_empty())
    {
        return Err(EvmFeedError::BackfillIntegrity {
            block_number: header.number,
            reason: "invalid Polygon receipt set".into(),
        });
    }
    let mut logs = Vec::new();
    for log in receipts.iter().flat_map(|r| &r.logs) {
        if let Some(event) = decode_log(log)? {
            logs.push(PolygonLog {
                emitter: log.address,
                transaction_hash: log.transaction_hash,
                log_index: log.log_index,
                event,
            });
        }
    }
    logs.sort_by_key(|log| log.log_index);
    Ok(PolygonBlock {
        number: header.number,
        hash: header.hash,
        parent_hash: header.parent_hash,
        events_digest: digest,
        logs,
    })
}

pub fn decode_polygon_head(event: &ChainFeedEvent) -> Result<PolygonBlock, EvmFeedError> {
    let ChainFeedEvent::SpeculativeBlock {
        chain_id: POLYGON,
        header,
        receipts,
        events_digest,
    } = event
    else {
        return Err(EvmFeedError::InvalidConfig(
            "expected verified Polygon head".into(),
        ));
    };
    decode_block(header, receipts, *events_digest)
}

pub fn decode_polygon_backfill(batch: &BackfillBatch) -> Result<Vec<PolygonBlock>, EvmFeedError> {
    if batch.chain_id != POLYGON
        || batch.blocks.first().map(|b| b.header.number) != Some(batch.from_block)
        || batch.blocks.last().map(|b| b.header.number) != Some(batch.to_block)
        || batch.blocks.windows(2).any(|w| {
            w[0].header.number.checked_add(1) != Some(w[1].header.number)
                || w[0].header.hash != w[1].header.parent_hash
        })
    {
        return Err(EvmFeedError::InvalidConfig(
            "invalid Polygon backfill range".into(),
        ));
    }
    batch
        .blocks
        .iter()
        .map(|b| decode_block(&b.header, &b.receipts, b.events_digest))
        .collect()
}
