//! Optional sidecar for a closed recorder segment and its separately supplied maker fills.
//! Public market updates alone do not prove a wallet trade.
#![forbid(unsafe_code)]

use super::{abi::OrderFilled, PolygonBlock, PolygonEvent, PolygonLog, PolygonWindow, POLYGON};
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
    pub taker: Option<Address>,
    pub fee: Option<U256>,
    pub token_id: U256,
    pub maker_sells_token: bool,
    pub maker_amount: U256,
    pub taker_amount: U256,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum FillStatus {
    Matched {
        tx: B256,
        log_index: u64,
    },
    PartiallyVerified {
        tx: B256,
        log_index: u64,
        omitted_fields: Vec<&'static str>,
    },
    Drifted,
    Unconfirmed,
}

/// Explicit zero-based CTF payout slots. The token ID ordering does not imply direction.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MarketCondition {
    pub condition_id: B256,
    pub up_outcome_index: usize,
    pub down_outcome_index: usize,
}

impl MarketCondition {
    fn winner(&self, payouts: &[U256]) -> Option<bool> {
        let up = self.up_outcome_index;
        let down = self.down_outcome_index;
        if up == down || up >= payouts.len() || down >= payouts.len() {
            return None;
        }
        // A split payout or a winner outside the mapped slots proves neither direction.
        let mut nonzero = payouts
            .iter()
            .enumerate()
            .filter(|(_, value)| !value.is_zero());
        let (index, _) = nonzero.next()?;
        if nonzero.next().is_some() || (index != up && index != down) {
            return None;
        }
        Some(index == up)
    }
}

#[derive(Debug, Serialize, Default)]
pub struct Reconciliation {
    pub fills: BTreeMap<String, FillStatus>,
    pub orphaned: Vec<(B256, u64)>,
    pub resolved: BTreeSet<B256>,
    pub unexpected_resolution: BTreeSet<String>,
    pub missing_resolution: BTreeSet<String>,
    pub tape_resolved_up_won: BTreeMap<String, Option<bool>>,
    /// A present entry with no winner denotes an ambiguous or invalid payout.
    pub onchain_resolved_up_won: BTreeMap<String, Option<bool>>,
    pub resolution_outcome_mismatches: BTreeSet<String>,
    pub unmapped_tape_markets: BTreeSet<String>,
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
    resolved: BTreeMap<String, Option<bool>>,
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
        if id.trim().is_empty() {
            return Err(invalid("empty market id"));
        }
        let recorded = markets.resolved.entry(id).or_default();
        if let Some(winner) = winner {
            if recorded.replace(winner).is_some_and(|old| old != winner) {
                return Err(invalid("conflicting tape resolution"));
            }
        }
    }
    if previous.is_none() {
        return Err(invalid("empty market tape"));
    }
    Ok(markets)
}

type OrderLog<'a> = (&'a PolygonLog, &'a OrderFilled);

impl ClobFill {
    fn exact(&self) -> bool {
        self.taker.is_some() && self.fee.is_some()
    }

    fn compatible(&self, event: &OrderFilled) -> bool {
        let assets = if self.maker_sells_token {
            (self.token_id, U256::ZERO)
        } else {
            (U256::ZERO, self.token_id)
        };
        (event.maker_asset_id, event.taker_asset_id) == assets
            && event.maker_amount_filled == self.maker_amount
            && event.taker_amount_filled == self.taker_amount
            && self.taker.is_none_or(|taker| taker == event.taker)
            && self.fee.is_none_or(|fee| fee == event.fee)
    }

    fn matched(&self, tx: B256, log_index: u64) -> FillStatus {
        if self.exact() {
            return FillStatus::Matched { tx, log_index };
        }
        let mut omitted_fields = Vec::new();
        if self.taker.is_none() {
            omitted_fields.push("taker");
        }
        if self.fee.is_none() {
            omitted_fields.push("fee");
        }
        FillStatus::PartiallyVerified {
            tx,
            log_index,
            omitted_fields,
        }
    }
}

// Iterative Kuhn search. Only rewrite the path once it reaches an unused log.
fn augment<'a>(mut fill: &'a ClobFill, logs: &[OrderLog<'_>], owners: &mut [Option<&'a ClobFill>]) {
    let mut seen = vec![false; logs.len()];
    let mut path = Vec::new();
    let mut start = 0;
    loop {
        let Some(index) = (start..logs.len()).find(|&i| {
            !seen[i] && !owners[i].is_some_and(ClobFill::exact) && fill.compatible(logs[i].1)
        }) else {
            let Some((previous, index)) = path.pop() else {
                return;
            };
            fill = previous;
            start = index + 1;
            continue;
        };
        seen[index] = true;
        path.push((fill, index));
        if let Some(displaced) = owners[index] {
            fill = displaced;
            start = 0;
        } else {
            for (owner, index) in path {
                owners[index] = Some(owner);
            }
            return;
        }
    }
}

fn match_order(fills: &[&ClobFill], logs: &mut [OrderLog<'_>], result: &mut Reconciliation) {
    logs.sort_by_key(|(log, _)| (log.transaction_hash, log.log_index));
    let mut owners = vec![None; logs.len()];
    // Exact siblings have identical compatible sets or disjoint ones. Reserve them first.
    for &fill in fills.iter().filter(|f| f.exact()) {
        if let Some(i) =
            (0..logs.len()).find(|&i| owners[i].is_none() && fill.compatible(logs[i].1))
        {
            owners[i] = Some(fill);
        }
    }
    for &fill in fills.iter().filter(|f| !f.exact()) {
        augment(fill, logs, &mut owners);
    }
    if owners.iter().any(Option::is_none) {
        for fill in fills {
            result
                .fills
                .insert(fill.fill_id.clone(), FillStatus::Drifted);
        }
    }
    for ((log, _), owner) in logs.iter().zip(owners) {
        let id = (log.transaction_hash, log.log_index);
        if let Some(fill) = owner {
            result
                .fills
                .insert(fill.fill_id.clone(), fill.matched(id.0, id.1));
        } else {
            result.orphaned.push(id);
        }
    }
}

/// One maker fill consumes at most one log, even for repeated partial fills of an order.
fn reconcile(
    blocks: &[PolygonBlock],
    wallet: Address,
    markets: &TapeMarkets,
    conditions: &BTreeMap<String, MarketCondition>,
    fills: &[ClobFill],
) -> Result<Reconciliation, EvmFeedError> {
    let mut orders = BTreeMap::<_, Vec<_>>::new();
    let mut payouts = BTreeMap::<B256, &[U256]>::new();
    for log in blocks.iter().flat_map(PolygonBlock::logs) {
        match &log.event {
            PolygonEvent::OrderFilled(fill) if fill.maker == wallet => {
                orders.entry(fill.order_hash).or_default().push((log, fill));
            }
            PolygonEvent::ConditionResolution(event) => {
                let values = event.payout_numerators.as_slice();
                payouts
                    .entry(event.condition_id)
                    .and_modify(|previous| {
                        if *previous != values {
                            *previous = &[];
                        }
                    })
                    .or_insert(values);
            }
            _ => {}
        }
    }
    let mut result = Reconciliation {
        resolved: payouts.keys().copied().collect(),
        tape_resolved_up_won: markets.resolved.clone(),
        ..Default::default()
    };
    if conditions
        .keys()
        .any(|market| !markets.resolved.contains_key(market))
    {
        return Err(invalid("condition has no tape market"));
    }
    for (market, &expected) in &markets.resolved {
        let Some(mapping) = conditions.get(market) else {
            result.unmapped_tape_markets.insert(market.clone());
            continue;
        };
        let values = payouts.get(&mapping.condition_id);
        if mapping.up_outcome_index == mapping.down_outcome_index
            || mapping.up_outcome_index >= 256
            || mapping.down_outcome_index >= 256
        {
            return Err(invalid("invalid outcome slot mapping"));
        }
        if let Some(values) = values {
            let actual = mapping.winner(values);
            result
                .onchain_resolved_up_won
                .insert(market.clone(), actual);
            if expected.is_none() {
                result.unexpected_resolution.insert(market.clone());
            }
            if actual.is_none() || (expected.is_some() && actual != expected) {
                result.resolution_outcome_mismatches.insert(market.clone());
            }
        } else if expected.is_some() {
            result.missing_resolution.insert(market.clone());
        }
    }
    let mut by_order = BTreeMap::<_, Vec<_>>::new();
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
        let status = if markets
            .tokens
            .get(&fill.market_id)
            .is_some_and(|ids| ids.contains(&fill.token_id))
        {
            by_order.entry(fill.order_hash).or_default().push(fill);
            FillStatus::Unconfirmed
        } else {
            FillStatus::Drifted
        };
        result.fills.insert(fill.fill_id.clone(), status);
    }
    let mut identities = BTreeSet::new();
    for (order, mut logs) in orders {
        if logs
            .iter()
            .any(|(log, _)| !identities.insert((log.transaction_hash, log.log_index)))
        {
            return Err(invalid("duplicate maker log identity"));
        }
        let fills = by_order.get(&order).map_or(&[][..], Vec::as_slice);
        match_order(fills, &mut logs, &mut result);
    }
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
        conditions: &BTreeMap<String, MarketCondition>,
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
        // The unique fill ID breaks ties for both matching and sidecar serialization.
        fn key(fill: &ClobFill) -> (u8, Option<Address>, Option<U256>, &str) {
            let missing = u8::from(fill.taker.is_none()) + u8::from(fill.fee.is_none());
            (missing, fill.taker, fill.fee, &fill.fill_id)
        }
        fills.sort_by(|a, b| key(a).cmp(&key(b)));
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
