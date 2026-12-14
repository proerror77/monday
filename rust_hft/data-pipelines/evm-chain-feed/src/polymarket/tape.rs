//! Optional sidecar for a closed recorder segment and its separately supplied maker fills.
//! Public market updates alone do not prove a wallet trade.
#![forbid(unsafe_code)]

use super::{PolygonBlock, PolygonEvent, PolygonWindow, POLYGON};
use crate::EvmFeedError;
use alloy_primitives::{Address, B256, U256};
use hft_fs_safety::{
    ensure_real_directory, read_bound_regular, sha256_bytes, write_atomic_noclobber, WritePolicy,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClobFill {
    pub fill_id: String,
    pub market_id: String,
    pub order_hash: B256,
    pub maker: Address,
    pub token_id: U256,
    pub maker_sells_token: bool,
    pub maker_amount: U256,
    pub taker_amount: U256,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum FillStatus {
    Matched { tx: B256, log_index: u64 },
    Drifted,
    Unconfirmed,
}

#[derive(Debug, Serialize)]
pub struct Reconciliation {
    pub fills: BTreeMap<String, FillStatus>,
    pub orphaned: Vec<(B256, u64)>,
    pub resolved: BTreeSet<B256>,
    pub unexpected_resolution: BTreeSet<String>,
    pub missing_resolution: BTreeSet<String>,
}

#[derive(Debug, Serialize)]
pub struct SidecarCommit {
    pub path: PathBuf,
    pub result: Reconciliation,
}

#[derive(Deserialize)]
struct TapeLine {
    sequence: u64,
    update: Update,
    gap: Option<serde_json::Value>,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Update {
    EventDiscovered {
        event_id: String,
        up_token: String,
        down_token: String,
        resolved_up_won: Option<bool>,
    },
    EventExpired {
        event_id: String,
        resolved_up_won: Option<bool>,
    },
    #[serde(other)]
    Other,
}

#[derive(Default)]
struct TapeMarkets {
    tokens: BTreeMap<String, [U256; 2]>,
    resolved: BTreeSet<String>,
}

fn invalid(message: &str) -> EvmFeedError {
    EvmFeedError::InvalidConfig(message.into())
}

fn io(err: impl std::fmt::Display) -> EvmFeedError {
    EvmFeedError::Io(err.to_string())
}

fn parse_tape(raw: &[u8]) -> Result<TapeMarkets, EvmFeedError> {
    let mut markets = TapeMarkets::default();
    let mut previous: Option<u64> = None;
    for line in std::str::from_utf8(raw).map_err(io)?.lines() {
        let row: TapeLine = serde_json::from_str(line).map_err(io)?;
        if row.gap.is_some() || previous.is_some_and(|n| n.checked_add(1) != Some(row.sequence)) {
            return Err(invalid("market tape has a gap"));
        }
        previous = Some(row.sequence);
        let (id, winner) = match row.update {
            Update::EventDiscovered {
                event_id,
                up_token,
                down_token,
                resolved_up_won,
            } => {
                let ids = [
                    up_token.parse::<U256>().map_err(io)?,
                    down_token.parse::<U256>().map_err(io)?,
                ];
                if ids[0] == ids[1]
                    || ids.contains(&U256::ZERO)
                    || event_id.trim().is_empty()
                    || markets
                        .tokens
                        .insert(event_id.clone(), ids)
                        .is_some_and(|old| old != ids)
                {
                    return Err(invalid("conflicting market token mapping"));
                }
                (event_id, resolved_up_won)
            }
            Update::EventExpired {
                event_id,
                resolved_up_won,
            } => (event_id, resolved_up_won),
            Update::Other => continue,
        };
        if winner.is_some() {
            markets.resolved.insert(id);
        }
    }
    if previous.is_none() {
        return Err(invalid("empty market tape"));
    }
    Ok(markets)
}

/// One maker fill consumes at most one log, even for repeated partial fills of an order.
fn reconcile(
    blocks: &[PolygonBlock],
    wallet: Address,
    markets: &TapeMarkets,
    conditions: &BTreeMap<String, B256>,
    fills: &[ClobFill],
) -> Result<Reconciliation, EvmFeedError> {
    let mut orders = BTreeMap::<_, Vec<_>>::new();
    let mut resolved = BTreeSet::new();
    for log in blocks.iter().flat_map(PolygonBlock::logs) {
        match &log.event {
            PolygonEvent::OrderFilled(fill) if fill.maker == wallet => {
                orders.entry(fill.order_hash).or_default().push((log, fill));
            }
            PolygonEvent::ConditionResolution(event) => {
                resolved.insert(event.condition_id);
            }
            _ => {}
        }
    }
    let mut result = Reconciliation {
        fills: BTreeMap::new(),
        orphaned: Vec::new(),
        resolved,
        unexpected_resolution: BTreeSet::new(),
        missing_resolution: BTreeSet::new(),
    };
    for (market, condition) in conditions {
        if !markets.tokens.contains_key(market) && !markets.resolved.contains(market) {
            return Err(invalid("condition has no tape market"));
        }
        match (
            markets.resolved.contains(market),
            result.resolved.contains(condition),
        ) {
            (true, false) => {
                result.missing_resolution.insert(market.clone());
            }
            (false, true) => {
                result.unexpected_resolution.insert(market.clone());
            }
            _ => {}
        }
    }
    let mut consumed = BTreeSet::new();
    for fill in fills {
        if fill.fill_id.trim().is_empty()
            || result.fills.contains_key(&fill.fill_id)
            || fill.maker != wallet
            || fill.order_hash.is_zero()
            || fill.maker_amount.is_zero()
            || fill.taker_amount.is_zero()
        {
            return Err(invalid("invalid or duplicate maker fill"));
        }
        let assets = if fill.maker_sells_token {
            (fill.token_id, U256::ZERO)
        } else {
            (U256::ZERO, fill.token_id)
        };
        let candidates = orders.get(&fill.order_hash);
        let status = if !markets
            .tokens
            .get(&fill.market_id)
            .is_some_and(|ids| ids.contains(&fill.token_id))
        {
            FillStatus::Drifted
        } else if let Some((log, _)) = candidates.into_iter().flatten().find(|(log, event)| {
            !consumed.contains(&(log.transaction_hash, log.log_index))
                && (event.maker_asset_id, event.taker_asset_id) == assets
                && event.maker_amount_filled == fill.maker_amount
                && event.taker_amount_filled == fill.taker_amount
        }) {
            consumed.insert((log.transaction_hash, log.log_index));
            FillStatus::Matched {
                tx: log.transaction_hash,
                log_index: log.log_index,
            }
        } else if candidates.is_some_and(|c| {
            c.iter()
                .any(|(log, _)| !consumed.contains(&(log.transaction_hash, log.log_index)))
        }) {
            FillStatus::Drifted
        } else {
            FillStatus::Unconfirmed
        };
        result.fills.insert(fill.fill_id.clone(), status);
    }
    result.orphaned = orders
        .values()
        .flatten()
        .map(|(log, _)| (log.transaction_hash, log.log_index))
        .filter(|id| !consumed.contains(id))
        .collect();
    Ok(result)
}

pub struct PolymarketPolygonTapeVerifier {
    directory: PathBuf,
}

impl PolymarketPolygonTapeVerifier {
    pub fn new(tape_directory: &Path) -> Self {
        Self {
            directory: tape_directory.join("polygon_onchain_verify"),
        }
    }

    /// Supply a contiguous receipt range ending at the exact checked window hash.
    /// Bind the existing NDJSON bytes without rewriting or appending to the recorder.
    pub fn record(
        &self,
        raw_tape: &[u8],
        fills: &[ClobFill],
        conditions: &BTreeMap<String, B256>,
        blocks: &[PolygonBlock],
        window: &PolygonWindow,
    ) -> Result<SidecarCommit, EvmFeedError> {
        let first = blocks
            .first()
            .ok_or_else(|| invalid("empty receipt range"))?;
        if blocks.windows(2).any(|w| {
            w[0].number.checked_add(1) != Some(w[1].number) || w[0].hash != w[1].parent_hash
        }) || !blocks
            .last()
            .is_some_and(|b| b.number == window.block && b.hash == window.hash)
        {
            return Err(invalid("receipt range does not bind to window"));
        }
        let markets = parse_tape(raw_tape)?;
        let mut fills = fills.to_vec();
        fills.sort_by(|a, b| a.fill_id.cmp(&b.fill_id));
        let result = reconcile(blocks, window.expected.wallet, &markets, conditions, &fills)?;
        let tape_digest = sha256_bytes(raw_tape);
        let cross_check = sha256_bytes(
            &serde_json::to_vec(&(&tape_digest, &fills, conditions, &result)).map_err(io)?,
        );
        let mut bytes = serde_json::to_vec(&serde_json::json!({
            "schema": "monday.polymarket_polygon_verification.v1", "chain_id": POLYGON,
            "from_block": first.number, "to_block": window.block, "blocks": blocks, "window": window,
            "tape_sha256": tape_digest, "fills": fills, "conditions": conditions, "reconciliation": result,
            "cross_check_sha256": cross_check,
        })).map_err(io)?;
        bytes.push(b'\n');
        ensure_real_directory(&self.directory).map_err(io)?;
        let path = self
            .directory
            .join(format!("{}.json", sha256_bytes(&bytes)));
        let policy = WritePolicy::default()
            .with_mode(0o600)
            .with_sync_parent(true);
        match write_atomic_noclobber(&path, &bytes, policy) {
            Ok(()) => {}
            Err(e) if e.is_already_exists() => {
                if read_bound_regular(&path, bytes.len() as u64).map_err(io)? != bytes {
                    return Err(EvmFeedError::Io("sidecar digest conflict".into()));
                }
            }
            Err(e) => return Err(io(e)),
        }
        Ok(SidecarCommit { path, result })
    }
}
