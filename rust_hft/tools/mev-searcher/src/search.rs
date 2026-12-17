//! Deterministic Cross-DEX CLMM and CEX-DEX arbitrage evaluator, pinned-block `QuoterV2`
//! verification stage, and multi-block decay attribution tracker.

#![forbid(unsafe_code)]

use crate::bsc_feed::{BlockSnapshot, BscFeedClient, CexTopOfBook};
use crate::clmm_quote::{
    f64_to_raw_amount, quote_buy_base, quote_sell_base, raw_amount_to_f64, ClmmQuote, PoolLiveState,
};
use crate::config::{DexKind, PoolConfig, SearchParams};
use crate::RESEARCH_ONLY_SHADOW;
use alloy_primitives::{Address, U256};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use tracing::debug;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpportunityFamily {
    DexDex,
    CexDex,
}

impl OpportunityFamily {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::DexDex => "dex_dex",
            Self::CexDex => "cex_dex",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuoteVerification {
    /// Entire swap fit inside the single verified active tick band (exact locally in Rust).
    ExactActiveBand,
    /// Crossed out of active tick band and confirmed via pinned-block on-chain `QuoterV2`.
    QuoterV2Verified,
    /// Crossed out of active tick band; awaiting Stage 2 `QuoterV2` check.
    NeedsQuoterV2,
    /// Crossed out of active tick band with `verify_crossed_ticks == false`.
    UnverifiedConstantLiquidity,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CandidateLeg {
    pub leg_index: u8,
    pub venue: String,
    pub pool_id: Option<String>,
    pub dex: Option<DexKind>,
    pub side: String,
    pub token_in_symbol: String,
    pub token_out_symbol: String,
    pub token_in_address: Option<Address>,
    pub token_out_address: Option<Address>,
    pub fee_pips: Option<u32>,
    pub amount_in_raw: Option<String>,
    pub amount_in_human: f64,
    pub amount_out_human: f64,
    pub effective_price_quote_per_base: f64,
    pub fee_bps: f64,
    pub within_active_tick_band: bool,
    pub ticks_crossed: i32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SearchCandidate {
    pub route_key: String,
    pub block_number: u64,
    pub block_hash: String,
    pub block_timestamp_ms: u64,
    pub observed_at_ms: u64,
    pub chain_id: u64,
    pub family: OpportunityFamily,
    pub direction: String,
    pub pair: String,
    pub buy_venue: String,
    pub sell_venue: String,
    pub principal_usd: f64,
    pub quote_usd_price: f64,
    pub spot_gross_bps: f64,
    pub fee_bps: f64,
    pub gas_units: u64,
    pub gas_cost_usd: f64,
    pub gas_cost_bps: f64,
    pub net_bps: f64,
    pub expected_net_profit_usd: f64,
    pub verification: QuoteVerification,
    pub cost_coverage: String,
    pub cex_quote_age_ms: Option<u64>,
    pub cex_top_qty_covers: Option<bool>,
    pub executable: bool,
    pub research_only: bool,
    pub legs: Vec<CandidateLeg>,
}

/// Complete evaluation summary for a single BSC block.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BlockEvaluation {
    pub block_number: u64,
    pub evaluated_routes: u64,
    pub dex_dex_routes: u64,
    pub cex_dex_routes: u64,
    pub candidates: Vec<SearchCandidate>,
    pub rejections: BTreeMap<String, u64>,
    pub best_dex_dex_net_bps: Option<f64>,
    pub best_cex_dex_net_bps: Option<f64>,
    /// Route keys that received a complete, valid evaluation (positive or negative) on this block.
    /// Excluded when skipped due to missing pool, stale CEX, Quoter RPC error, or verification cap.
    #[serde(skip)]
    pub evaluated_route_keys: HashSet<String>,
}

/// Distinguishes genuine spread closure from observation gaps (stale quote, RPC error, cap).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecayCloseReason {
    /// Route received a valid evaluation on `disappeared_block` and fell below `min_net_bps`.
    ConfirmedClosed,
    /// Route could not be validly evaluated on `disappeared_block` (stale CEX, RPC/Quoter error, or cap).
    ObservationInterrupted,
}

/// Active candidate currently surviving across consecutive blocks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActiveOpportunityDecay {
    pub route_key: String,
    pub family: OpportunityFamily,
    pub pair: String,
    pub buy_venue: String,
    pub sell_venue: String,
    pub first_seen_block: u64,
    pub last_seen_block: u64,
    pub first_seen_ms: u64,
    pub last_seen_ms: u64,
    pub blocks_observed: u64,
    pub peak_net_bps: f64,
    pub latest_net_bps: f64,
    pub peak_profit_usd: f64,
    pub verification: QuoteVerification,
}

/// Closed multi-block opportunity survival record emitted once a candidate disappears or loses observation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SettledDecayRecord {
    pub route_key: String,
    pub family: OpportunityFamily,
    pub pair: String,
    pub buy_venue: String,
    pub sell_venue: String,
    pub first_seen_block: u64,
    pub last_seen_block: u64,
    pub disappeared_block: u64,
    pub survived_blocks: u64,
    pub survived_ms: u64,
    pub peak_net_bps: f64,
    pub final_net_bps: f64,
    pub peak_profit_usd: f64,
    pub verification: QuoteVerification,
    pub close_reason: DecayCloseReason,
}

/// Tracks multi-block candidate survival and emits settled decay records when spreads close.
#[derive(Debug, Default)]
pub struct DecayTracker {
    active: BTreeMap<String, ActiveOpportunityDecay>,
    last_observed_block: Option<(u64, alloy_primitives::B256)>,
    config_changed: bool,
}

impl DecayTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Marks that search parameters changed (e.g. via SIGHUP bundle reload) so any active decay
    /// intervals settle as `ObservationInterrupted` on the next block instead of mixing configs.
    pub fn mark_configuration_changed(&mut self) {
        self.config_changed = true;
    }

    pub fn active_snapshot(&self) -> Vec<ActiveOpportunityDecay> {
        self.active.values().cloned().collect()
    }

    pub fn update(
        &mut self,
        snapshot: &BlockSnapshot,
        candidates: &[SearchCandidate],
        evaluated_route_keys: &HashSet<String>,
    ) -> Vec<SettledDecayRecord> {
        let block_number = snapshot.block_number;
        let block_timestamp_ms = snapshot.block_timestamp_ms;
        let mut settled = Vec::new();

        // If one or more blocks were skipped OR the chain forked/reorged (parent_hash != prev_hash),
        // close all prior active intervals as ObservationInterrupted so missing blocks or distinct
        // forks are never merged into one survival window.
        let is_contiguous_canonical = !self.config_changed
            && match self.last_observed_block {
                None => true,
                Some((prev_num, prev_hash)) => {
                    block_number == prev_num.saturating_add(1) && snapshot.parent_hash == prev_hash
                }
            };
        self.config_changed = false;
        if !is_contiguous_canonical {
            let stale_active: Vec<ActiveOpportunityDecay> =
                std::mem::take(&mut self.active).into_values().collect();
            for entry in stale_active {
                let survived_blocks = entry
                    .last_seen_block
                    .saturating_sub(entry.first_seen_block)
                    .saturating_add(1);
                let survived_ms = entry.last_seen_ms.saturating_sub(entry.first_seen_ms);
                settled.push(SettledDecayRecord {
                    route_key: entry.route_key,
                    family: entry.family,
                    pair: entry.pair,
                    buy_venue: entry.buy_venue,
                    sell_venue: entry.sell_venue,
                    first_seen_block: entry.first_seen_block,
                    last_seen_block: entry.last_seen_block,
                    disappeared_block: block_number,
                    survived_blocks,
                    survived_ms,
                    peak_net_bps: entry.peak_net_bps,
                    final_net_bps: entry.latest_net_bps,
                    peak_profit_usd: entry.peak_profit_usd,
                    verification: entry.verification,
                    close_reason: DecayCloseReason::ObservationInterrupted,
                });
            }
        }
        self.last_observed_block = Some((block_number, snapshot.block_hash));

        let mut seen = HashSet::with_capacity(candidates.len());
        for cand in candidates {
            seen.insert(cand.route_key.clone());
            self.active
                .entry(cand.route_key.clone())
                .and_modify(|entry| {
                    entry.last_seen_block = block_number;
                    entry.last_seen_ms = block_timestamp_ms;
                    entry.blocks_observed = entry.blocks_observed.saturating_add(1);
                    if cand.net_bps > entry.peak_net_bps {
                        entry.peak_net_bps = cand.net_bps;
                    }
                    if cand.expected_net_profit_usd > entry.peak_profit_usd {
                        entry.peak_profit_usd = cand.expected_net_profit_usd;
                    }
                    entry.latest_net_bps = cand.net_bps;
                    entry.verification = cand.verification;
                })
                .or_insert_with(|| ActiveOpportunityDecay {
                    route_key: cand.route_key.clone(),
                    family: cand.family,
                    pair: cand.pair.clone(),
                    buy_venue: cand.buy_venue.clone(),
                    sell_venue: cand.sell_venue.clone(),
                    first_seen_block: block_number,
                    last_seen_block: block_number,
                    first_seen_ms: block_timestamp_ms,
                    last_seen_ms: block_timestamp_ms,
                    blocks_observed: 1,
                    peak_net_bps: cand.net_bps,
                    latest_net_bps: cand.net_bps,
                    peak_profit_usd: cand.expected_net_profit_usd,
                    verification: cand.verification,
                });
        }

        let gone_keys: Vec<String> = self
            .active
            .keys()
            .filter(|k| !seen.contains(*k))
            .cloned()
            .collect();

        for key in gone_keys {
            if let Some(entry) = self.active.remove(&key) {
                let close_reason = if evaluated_route_keys.contains(&key) {
                    DecayCloseReason::ConfirmedClosed
                } else {
                    DecayCloseReason::ObservationInterrupted
                };
                let survived_blocks = entry
                    .last_seen_block
                    .saturating_sub(entry.first_seen_block)
                    .saturating_add(1);
                let survived_ms = block_timestamp_ms.saturating_sub(entry.first_seen_ms);
                settled.push(SettledDecayRecord {
                    route_key: entry.route_key,
                    family: entry.family,
                    pair: entry.pair,
                    buy_venue: entry.buy_venue,
                    sell_venue: entry.sell_venue,
                    first_seen_block: entry.first_seen_block,
                    last_seen_block: entry.last_seen_block,
                    disappeared_block: block_number,
                    survived_blocks,
                    survived_ms,
                    peak_net_bps: entry.peak_net_bps,
                    final_net_bps: entry.latest_net_bps,
                    peak_profit_usd: entry.peak_profit_usd,
                    verification: entry.verification,
                    close_reason,
                });
            }
        }
        settled
    }
}

fn quote_currency_usd_price(quote_symbol: &str, snapshot: &BlockSnapshot) -> Option<f64> {
    match quote_symbol {
        "USDT" | "USDC" => Some(1.0),
        "WBNB" => (snapshot.bnb_usd_price.is_finite() && snapshot.bnb_usd_price > 0.0)
            .then_some(snapshot.bnb_usd_price),
        _ => None,
    }
}

fn gas_cost_usd_and_bps(
    gas_units: u64,
    gas_price_wei: u128,
    bnb_usd_price: f64,
    principal_usd: f64,
) -> (f64, f64) {
    let gas_bnb = (gas_units as f64) * (gas_price_wei as f64) / 1e18;
    let gas_usd = gas_bnb * bnb_usd_price;
    let gas_bps = if principal_usd > 0.0 {
        (gas_usd / principal_usd) * 10_000.0
    } else {
        0.0
    };
    (gas_usd, gas_bps)
}

fn quote_decimals(pool: &PoolConfig) -> u8 {
    if pool.base_is_token0 {
        pool.token1_decimals
    } else {
        pool.token0_decimals
    }
}

fn base_decimals(pool: &PoolConfig) -> u8 {
    if pool.base_is_token0 {
        pool.token0_decimals
    } else {
        pool.token1_decimals
    }
}

fn bump_rejection(rejections: &mut BTreeMap<String, u64>, key: &str) {
    *rejections.entry(key.to_string()).or_insert(0) += 1;
}

fn update_max(slot: &mut Option<f64>, val: f64) {
    if !val.is_finite() {
        return;
    }
    match slot {
        Some(prev) if *prev >= val => {}
        _ => *slot = Some(val),
    }
}

fn make_dex_leg(leg_index: u8, pool: &PoolConfig, side: &str, quote: &ClmmQuote) -> CandidateLeg {
    let (token_in_symbol, token_out_symbol) = if side == "buy_base" {
        (pool.quote_symbol.clone(), pool.base_symbol.clone())
    } else {
        (pool.base_symbol.clone(), pool.quote_symbol.clone())
    };
    CandidateLeg {
        leg_index,
        venue: pool.dex.as_str().to_string(),
        pool_id: Some(pool.id.clone()),
        dex: Some(pool.dex),
        side: side.to_string(),
        token_in_symbol,
        token_out_symbol,
        token_in_address: Some(quote.token_in),
        token_out_address: Some(quote.token_out),
        fee_pips: Some(pool.fee_pips),
        amount_in_raw: Some(quote.amount_in_raw.to_string()),
        amount_in_human: quote.amount_in_human,
        amount_out_human: quote.amount_out_human,
        effective_price_quote_per_base: quote.effective_price_quote_per_base,
        fee_bps: pool.fee_bps(),
        within_active_tick_band: quote.within_active_tick_band,
        ticks_crossed: quote.ticks_crossed,
    }
}

/// Evaluates all Cross-DEX CLMM 2-leg routes and CEX-DEX spread routes for one atomic block.
pub fn evaluate_block(
    snapshot: &BlockSnapshot,
    pools: &[PoolConfig],
    cex_books: &HashMap<String, CexTopOfBook>,
    params: &SearchParams,
) -> BlockEvaluation {
    let mut eval = BlockEvaluation {
        block_number: snapshot.block_number,
        ..BlockEvaluation::default()
    };

    if snapshot
        .fetched_at_ms
        .saturating_sub(snapshot.block_timestamp_ms)
        > params.max_block_age_ms
    {
        bump_rejection(&mut eval.rejections, "stale_block");
        return eval;
    }

    let mut by_pair: BTreeMap<&str, Vec<(&PoolConfig, &PoolLiveState)>> = BTreeMap::new();
    for pool in pools {
        if let Some(state) = snapshot.pools.get(&pool.id) {
            if state.liquidity == 0 {
                bump_rejection(&mut eval.rejections, "zero_liquidity_pool");
                continue;
            }
            by_pair.entry(&pool.pair).or_default().push((pool, state));
        } else {
            bump_rejection(&mut eval.rejections, "missing_pool_state");
        }
    }

    let block_hash_hex = format!("{:#x}", snapshot.block_hash);
    let (dex_gas_usd, dex_gas_bps) = gas_cost_usd_and_bps(
        params.gas_units_dex_dex,
        snapshot.gas_price_wei,
        snapshot.bnb_usd_price,
        params.principal_usd,
    );
    let (cex_gas_usd, cex_gas_bps) = gas_cost_usd_and_bps(
        params.gas_units_cex_dex,
        snapshot.gas_price_wei,
        snapshot.bnb_usd_price,
        params.principal_usd,
    );

    for (pair, group) in &by_pair {
        let Some((first_pool, _)) = group.first() else {
            continue;
        };
        let Some(quote_usd_price) = quote_currency_usd_price(&first_pool.quote_symbol, snapshot)
        else {
            bump_rejection(&mut eval.rejections, "unsupported_quote_currency");
            continue;
        };
        let quote_principal_human = params.principal_usd / quote_usd_price;
        let Some(quote_in_raw) =
            f64_to_raw_amount(quote_principal_human, quote_decimals(first_pool))
        else {
            bump_rejection(&mut eval.rejections, "invalid_principal_amount");
            continue;
        };

        // 1. Cross-DEX (and Cross-Fee-Tier) 2-leg atomic CLMM arbitrage routes.
        for (buy_pool, buy_state) in group {
            for (sell_pool, sell_state) in group {
                if buy_pool.id == sell_pool.id {
                    continue;
                }
                eval.evaluated_routes += 1;
                eval.dex_dex_routes += 1;
                let route_key = format!("dex_dex:{pair}:{}->{}", buy_pool.id, sell_pool.id);

                let Ok(buy_quote) = quote_buy_base(buy_pool, buy_state, quote_in_raw) else {
                    bump_rejection(&mut eval.rejections, "quote_math_error");
                    continue;
                };
                let Ok(sell_quote) =
                    quote_sell_base(sell_pool, sell_state, buy_quote.amount_out_raw)
                else {
                    bump_rejection(&mut eval.rejections, "quote_math_error");
                    continue;
                };

                let exact_band =
                    buy_quote.within_active_tick_band && sell_quote.within_active_tick_band;
                let spot_gross_bps = (sell_state.spot_price_quote_per_base
                    / buy_state.spot_price_quote_per_base
                    - 1.0)
                    * 10_000.0;
                let after_fee_bps =
                    (sell_quote.amount_out_human / buy_quote.amount_in_human - 1.0) * 10_000.0;
                let net_bps = after_fee_bps - dex_gas_bps;

                if net_bps < params.min_net_bps {
                    // Only treat a negative quote as confirmed closure evidence when it stayed
                    // inside the verified active tick band (or crossed-tick verification is off).
                    if exact_band || !params.verify_crossed_ticks {
                        eval.evaluated_route_keys.insert(route_key);
                        update_max(&mut eval.best_dex_dex_net_bps, net_bps);
                    }
                    let reason = if spot_gross_bps <= 0.0 {
                        "negative_gross_spread"
                    } else {
                        "below_min_net_bps"
                    };
                    bump_rejection(&mut eval.rejections, reason);
                    continue;
                }

                eval.evaluated_route_keys.insert(route_key.clone());
                let expected_net_profit_usd =
                    (sell_quote.amount_out_human - buy_quote.amount_in_human) * quote_usd_price
                        - dex_gas_usd;
                let verification = if exact_band {
                    QuoteVerification::ExactActiveBand
                } else if params.verify_crossed_ticks {
                    QuoteVerification::NeedsQuoterV2
                } else {
                    QuoteVerification::UnverifiedConstantLiquidity
                };
                if verification != QuoteVerification::NeedsQuoterV2 {
                    update_max(&mut eval.best_dex_dex_net_bps, net_bps);
                }

                eval.candidates.push(SearchCandidate {
                    route_key,
                    block_number: snapshot.block_number,
                    block_hash: block_hash_hex.clone(),
                    block_timestamp_ms: snapshot.block_timestamp_ms,
                    observed_at_ms: snapshot.fetched_at_ms,
                    chain_id: params.chain_id,
                    family: OpportunityFamily::DexDex,
                    direction: "buy_pool_a_sell_pool_b".to_string(),
                    pair: (*pair).to_string(),
                    buy_venue: buy_pool.id.clone(),
                    sell_venue: sell_pool.id.clone(),
                    principal_usd: params.principal_usd,
                    quote_usd_price,
                    spot_gross_bps,
                    fee_bps: buy_pool.fee_bps() + sell_pool.fee_bps(),
                    gas_units: params.gas_units_dex_dex,
                    gas_cost_usd: dex_gas_usd,
                    gas_cost_bps: dex_gas_bps,
                    net_bps,
                    expected_net_profit_usd,
                    verification,
                    cost_coverage: "partial_no_builder_tip".to_string(),
                    cex_quote_age_ms: None,
                    cex_top_qty_covers: None,
                    executable: false,
                    research_only: RESEARCH_ONLY_SHADOW,
                    legs: vec![
                        make_dex_leg(0, buy_pool, "buy_base", &buy_quote),
                        make_dex_leg(1, sell_pool, "sell_base", &sell_quote),
                    ],
                });
            }
        }

        // 2. CEX-DEX cross-venue spread routes against live Binance WS bookTicker.
        let Some(cex) = cex_books.get(&first_pool.binance_symbol) else {
            bump_rejection(&mut eval.rejections, "missing_cex_quote");
            continue;
        };
        let cex_age_ms = snapshot.fetched_at_ms.saturating_sub(cex.received_at_ms);
        if cex_age_ms > params.max_cex_age_ms {
            bump_rejection(&mut eval.rejections, "stale_cex_quote");
            continue;
        }

        for (pool, state) in group {
            // Direction A: Buy base on DEX, sell base at Binance bid.
            eval.evaluated_routes += 1;
            eval.cex_dex_routes += 1;
            let buy_dex_key = format!("cex_dex:{pair}:{}->binance:{}", pool.id, cex.symbol);
            if let Ok(buy_quote) = quote_buy_base(pool, state, quote_in_raw) {
                let spot_gross_bps =
                    (cex.bid_price / state.spot_price_quote_per_base - 1.0) * 10_000.0;
                let quote_out_cex = buy_quote.amount_out_human * cex.bid_price;
                let dex_after_fee_bps =
                    (quote_out_cex / buy_quote.amount_in_human - 1.0) * 10_000.0;
                let net_bps =
                    dex_after_fee_bps - params.cex_fee_bps - params.cex_slippage_bps - cex_gas_bps;

                if net_bps >= params.min_net_bps {
                    eval.evaluated_route_keys.insert(buy_dex_key.clone());
                    let expected_net_profit_usd = params.principal_usd * (net_bps / 10_000.0);
                    let verification = if buy_quote.within_active_tick_band {
                        QuoteVerification::ExactActiveBand
                    } else if params.verify_crossed_ticks {
                        QuoteVerification::NeedsQuoterV2
                    } else {
                        QuoteVerification::UnverifiedConstantLiquidity
                    };
                    if verification != QuoteVerification::NeedsQuoterV2 {
                        update_max(&mut eval.best_cex_dex_net_bps, net_bps);
                    }
                    let cex_leg = CandidateLeg {
                        leg_index: 1,
                        venue: "binance_spot".to_string(),
                        pool_id: Some(cex.symbol.clone()),
                        dex: None,
                        side: "sell_base".to_string(),
                        token_in_symbol: pool.base_symbol.clone(),
                        token_out_symbol: pool.quote_symbol.clone(),
                        token_in_address: None,
                        token_out_address: None,
                        fee_pips: None,
                        amount_in_raw: None,
                        amount_in_human: buy_quote.amount_out_human,
                        amount_out_human: quote_out_cex,
                        effective_price_quote_per_base: cex.bid_price,
                        fee_bps: params.cex_fee_bps + params.cex_slippage_bps,
                        within_active_tick_band: true,
                        ticks_crossed: 0,
                    };
                    eval.candidates.push(SearchCandidate {
                        route_key: buy_dex_key,
                        block_number: snapshot.block_number,
                        block_hash: block_hash_hex.clone(),
                        block_timestamp_ms: snapshot.block_timestamp_ms,
                        observed_at_ms: snapshot.fetched_at_ms,
                        chain_id: params.chain_id,
                        family: OpportunityFamily::CexDex,
                        direction: "buy_dex_sell_cex".to_string(),
                        pair: (*pair).to_string(),
                        buy_venue: pool.id.clone(),
                        sell_venue: format!("binance:{}", cex.symbol),
                        principal_usd: params.principal_usd,
                        quote_usd_price,
                        spot_gross_bps,
                        fee_bps: pool.fee_bps() + params.cex_fee_bps + params.cex_slippage_bps,
                        gas_units: params.gas_units_cex_dex,
                        gas_cost_usd: cex_gas_usd,
                        gas_cost_bps: cex_gas_bps,
                        net_bps,
                        expected_net_profit_usd,
                        verification,
                        cost_coverage: "partial_no_inventory_rebalance".to_string(),
                        cex_quote_age_ms: Some(cex_age_ms),
                        cex_top_qty_covers: Some(cex.bid_qty >= buy_quote.amount_out_human),
                        executable: false,
                        research_only: RESEARCH_ONLY_SHADOW,
                        legs: vec![make_dex_leg(0, pool, "buy_base", &buy_quote), cex_leg],
                    });
                } else {
                    if buy_quote.within_active_tick_band || !params.verify_crossed_ticks {
                        eval.evaluated_route_keys.insert(buy_dex_key);
                        update_max(&mut eval.best_cex_dex_net_bps, net_bps);
                    }
                    bump_rejection(
                        &mut eval.rejections,
                        if spot_gross_bps <= 0.0 {
                            "negative_gross_spread"
                        } else {
                            "below_min_net_bps"
                        },
                    );
                }
            } else {
                bump_rejection(&mut eval.rejections, "quote_math_error");
            }

            // Direction B: Buy base at Binance ask, sell base on DEX.
            eval.evaluated_routes += 1;
            eval.cex_dex_routes += 1;
            let sell_dex_key = format!("cex_dex:{pair}:binance:{}->{}", cex.symbol, pool.id);
            let base_bought_human = quote_principal_human / cex.ask_price;
            let Some(base_in_raw) = f64_to_raw_amount(base_bought_human, base_decimals(pool))
            else {
                bump_rejection(&mut eval.rejections, "quote_math_error");
                continue;
            };
            if let Ok(sell_quote) = quote_sell_base(pool, state, base_in_raw) {
                let spot_gross_bps =
                    (state.spot_price_quote_per_base / cex.ask_price - 1.0) * 10_000.0;
                let dex_after_fee_bps =
                    (sell_quote.amount_out_human / quote_principal_human - 1.0) * 10_000.0;
                let net_bps =
                    dex_after_fee_bps - params.cex_fee_bps - params.cex_slippage_bps - cex_gas_bps;

                if net_bps >= params.min_net_bps {
                    eval.evaluated_route_keys.insert(sell_dex_key.clone());
                    let expected_net_profit_usd = params.principal_usd * (net_bps / 10_000.0);
                    let verification = if sell_quote.within_active_tick_band {
                        QuoteVerification::ExactActiveBand
                    } else if params.verify_crossed_ticks {
                        QuoteVerification::NeedsQuoterV2
                    } else {
                        QuoteVerification::UnverifiedConstantLiquidity
                    };
                    if verification != QuoteVerification::NeedsQuoterV2 {
                        update_max(&mut eval.best_cex_dex_net_bps, net_bps);
                    }
                    let cex_leg = CandidateLeg {
                        leg_index: 0,
                        venue: "binance_spot".to_string(),
                        pool_id: Some(cex.symbol.clone()),
                        dex: None,
                        side: "buy_base".to_string(),
                        token_in_symbol: pool.quote_symbol.clone(),
                        token_out_symbol: pool.base_symbol.clone(),
                        token_in_address: None,
                        token_out_address: None,
                        fee_pips: None,
                        amount_in_raw: None,
                        amount_in_human: quote_principal_human,
                        amount_out_human: base_bought_human,
                        effective_price_quote_per_base: cex.ask_price,
                        fee_bps: params.cex_fee_bps + params.cex_slippage_bps,
                        within_active_tick_band: true,
                        ticks_crossed: 0,
                    };
                    eval.candidates.push(SearchCandidate {
                        route_key: sell_dex_key,
                        block_number: snapshot.block_number,
                        block_hash: block_hash_hex.clone(),
                        block_timestamp_ms: snapshot.block_timestamp_ms,
                        observed_at_ms: snapshot.fetched_at_ms,
                        chain_id: params.chain_id,
                        family: OpportunityFamily::CexDex,
                        direction: "buy_cex_sell_dex".to_string(),
                        pair: (*pair).to_string(),
                        buy_venue: format!("binance:{}", cex.symbol),
                        sell_venue: pool.id.clone(),
                        principal_usd: params.principal_usd,
                        quote_usd_price,
                        spot_gross_bps,
                        fee_bps: pool.fee_bps() + params.cex_fee_bps + params.cex_slippage_bps,
                        gas_units: params.gas_units_cex_dex,
                        gas_cost_usd: cex_gas_usd,
                        gas_cost_bps: cex_gas_bps,
                        net_bps,
                        expected_net_profit_usd,
                        verification,
                        cost_coverage: "partial_no_inventory_rebalance".to_string(),
                        cex_quote_age_ms: Some(cex_age_ms),
                        cex_top_qty_covers: Some(cex.ask_qty >= base_bought_human),
                        executable: false,
                        research_only: RESEARCH_ONLY_SHADOW,
                        legs: vec![cex_leg, make_dex_leg(1, pool, "sell_base", &sell_quote)],
                    });
                } else {
                    if sell_quote.within_active_tick_band || !params.verify_crossed_ticks {
                        eval.evaluated_route_keys.insert(sell_dex_key);
                        update_max(&mut eval.best_cex_dex_net_bps, net_bps);
                    }
                    bump_rejection(
                        &mut eval.rejections,
                        if spot_gross_bps <= 0.0 {
                            "negative_gross_spread"
                        } else {
                            "below_min_net_bps"
                        },
                    );
                }
            } else {
                bump_rejection(&mut eval.rejections, "quote_math_error");
            }
        }
    }

    eval.candidates.sort_by(|a, b| {
        b.net_bps
            .partial_cmp(&a.net_bps)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    eval
}

/// Outcome of reconciling a `NeedsQuoterV2` candidate against on-chain `QuoterV2` output.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum QuoterReconcileOutcome {
    /// Verified quote satisfies `min_net_bps`; candidate was updated in place.
    Accepted(f64),
    /// Verified quote fell below `min_net_bps`; carries the verified `net_bps` for telemetry.
    Rejected(f64),
    /// Verified quote produced zero or non-finite output.
    Invalid,
}

/// Reconciles a `CexDex` candidate's DEX and CEX legs, `cex_top_qty_covers`, and net metrics
/// against an on-chain `QuoterV2` output.
pub fn reconcile_verified_cex_dex_candidate(
    cand: &mut SearchCandidate,
    pool: &PoolConfig,
    verified: &crate::bsc_feed::QuoterV2Result,
    snapshot: &BlockSnapshot,
    cex_books: &HashMap<String, CexTopOfBook>,
    params: &SearchParams,
) -> QuoterReconcileOutcome {
    let dex_idx = if cand.direction == "buy_dex_sell_cex" {
        0usize
    } else {
        1usize
    };
    let cex_idx = 1 - dex_idx;
    let gas_units = verified.gas_estimate.max(params.gas_units_cex_dex);
    let (gas_usd, gas_bps) = gas_cost_usd_and_bps(
        gas_units,
        snapshot.gas_price_wei,
        snapshot.bnb_usd_price,
        params.principal_usd,
    );
    let dex_in_human = cand.legs[dex_idx].amount_in_human;
    let cex_price = cand.legs[cex_idx].effective_price_quote_per_base;

    if cand.direction == "buy_dex_sell_cex" {
        let base_out = raw_amount_to_f64(verified.amount_out_raw, base_decimals(pool));
        if base_out <= 0.0 || !base_out.is_finite() {
            return QuoterReconcileOutcome::Invalid;
        }
        let quote_out_cex = base_out * cex_price;
        let after_dex = (quote_out_cex / dex_in_human - 1.0) * 10_000.0;
        let net_bps = after_dex - params.cex_fee_bps - params.cex_slippage_bps - gas_bps;
        if net_bps < params.min_net_bps {
            return QuoterReconcileOutcome::Rejected(net_bps);
        }
        cand.legs[dex_idx].amount_out_human = base_out;
        cand.legs[dex_idx].effective_price_quote_per_base = dex_in_human / base_out;
        cand.legs[dex_idx].ticks_crossed = verified.initialized_ticks_crossed as i32;
        cand.legs[cex_idx].amount_in_human = base_out;
        cand.legs[cex_idx].amount_out_human = quote_out_cex;
        if let Some(cex_sym) = cand.legs[cex_idx].pool_id.as_deref() {
            cand.cex_top_qty_covers = cex_books.get(cex_sym).map(|book| book.bid_qty >= base_out);
        }
        cand.gas_units = gas_units;
        cand.gas_cost_usd = gas_usd;
        cand.gas_cost_bps = gas_bps;
        cand.net_bps = net_bps;
        cand.expected_net_profit_usd = params.principal_usd * (net_bps / 10_000.0);
        cand.verification = QuoteVerification::QuoterV2Verified;
        QuoterReconcileOutcome::Accepted(net_bps)
    } else {
        let quote_out = raw_amount_to_f64(verified.amount_out_raw, quote_decimals(pool));
        if quote_out <= 0.0 || !quote_out.is_finite() {
            return QuoterReconcileOutcome::Invalid;
        }
        let quote_in_cex = cand.legs[cex_idx].amount_in_human;
        let after_dex = (quote_out / quote_in_cex - 1.0) * 10_000.0;
        let net_bps = after_dex - params.cex_fee_bps - params.cex_slippage_bps - gas_bps;
        if net_bps < params.min_net_bps {
            return QuoterReconcileOutcome::Rejected(net_bps);
        }
        cand.legs[dex_idx].amount_out_human = quote_out;
        cand.legs[dex_idx].effective_price_quote_per_base = quote_out / dex_in_human;
        cand.legs[dex_idx].ticks_crossed = verified.initialized_ticks_crossed as i32;
        cand.gas_units = gas_units;
        cand.gas_cost_usd = gas_usd;
        cand.gas_cost_bps = gas_bps;
        cand.net_bps = net_bps;
        cand.expected_net_profit_usd = params.principal_usd * (net_bps / 10_000.0);
        cand.verification = QuoteVerification::QuoterV2Verified;
        QuoterReconcileOutcome::Accepted(net_bps)
    }
}

/// Stage 2 fail-closed verification: any positive candidate that crossed out of the single active
/// tick band is re-quoted on-chain via EIP-1898 `blockHash`-pinned `QuoterV2.quoteExactInputSingle`.
pub async fn verify_crossed_tick_candidates(
    feed: &BscFeedClient,
    snapshot: &BlockSnapshot,
    pools_by_id: &HashMap<String, PoolConfig>,
    cex_books: &HashMap<String, CexTopOfBook>,
    params: &SearchParams,
    mut eval: BlockEvaluation,
) -> BlockEvaluation {
    if !params.verify_crossed_ticks {
        return eval;
    }

    let mut verified = Vec::with_capacity(eval.candidates.len());
    let mut quoter_checks_used = 0usize;

    for mut cand in eval.candidates.drain(..) {
        if cand.verification != QuoteVerification::NeedsQuoterV2 {
            verified.push(cand);
            continue;
        }
        if quoter_checks_used >= params.max_quoter_checks_per_block {
            eval.evaluated_route_keys.remove(&cand.route_key);
            bump_rejection(&mut eval.rejections, "quoter_v2_capped");
            continue;
        }
        quoter_checks_used += 1;

        match cand.family {
            OpportunityFamily::DexDex => {
                if cand.legs.len() != 2 {
                    eval.evaluated_route_keys.remove(&cand.route_key);
                    bump_rejection(&mut eval.rejections, "quoter_v2_error");
                    continue;
                }
                let Some(leg0_pool_id) = cand.legs[0].pool_id.as_ref() else {
                    eval.evaluated_route_keys.remove(&cand.route_key);
                    bump_rejection(&mut eval.rejections, "quoter_v2_error");
                    continue;
                };
                let Some(leg1_pool_id) = cand.legs[1].pool_id.as_ref() else {
                    eval.evaluated_route_keys.remove(&cand.route_key);
                    bump_rejection(&mut eval.rejections, "quoter_v2_error");
                    continue;
                };
                let (Some(buy_pool), Some(sell_pool)) =
                    (pools_by_id.get(leg0_pool_id), pools_by_id.get(leg1_pool_id))
                else {
                    eval.evaluated_route_keys.remove(&cand.route_key);
                    bump_rejection(&mut eval.rejections, "quoter_v2_error");
                    continue;
                };
                let Some(in_raw) = cand.legs[0]
                    .amount_in_raw
                    .as_deref()
                    .and_then(|s| s.parse::<U256>().ok())
                else {
                    eval.evaluated_route_keys.remove(&cand.route_key);
                    bump_rejection(&mut eval.rejections, "quoter_v2_error");
                    continue;
                };
                let (Some(t0_in), Some(t0_out), Some(t1_in), Some(t1_out)) = (
                    cand.legs[0].token_in_address,
                    cand.legs[0].token_out_address,
                    cand.legs[1].token_in_address,
                    cand.legs[1].token_out_address,
                ) else {
                    eval.evaluated_route_keys.remove(&cand.route_key);
                    bump_rejection(&mut eval.rejections, "quoter_v2_error");
                    continue;
                };

                let q1 = match feed
                    .verify_quoter_v2_single(
                        buy_pool.dex,
                        t0_in,
                        t0_out,
                        in_raw,
                        buy_pool.fee_pips,
                        snapshot.block_hash,
                    )
                    .await
                {
                    Ok(v) if !v.amount_out_raw.is_zero() => v,
                    Ok(_) | Err(_) => {
                        eval.evaluated_route_keys.remove(&cand.route_key);
                        bump_rejection(&mut eval.rejections, "quoter_v2_error");
                        continue;
                    }
                };
                let q2 = match feed
                    .verify_quoter_v2_single(
                        sell_pool.dex,
                        t1_in,
                        t1_out,
                        q1.amount_out_raw,
                        sell_pool.fee_pips,
                        snapshot.block_hash,
                    )
                    .await
                {
                    Ok(v) if !v.amount_out_raw.is_zero() => v,
                    Ok(_) | Err(_) => {
                        eval.evaluated_route_keys.remove(&cand.route_key);
                        bump_rejection(&mut eval.rejections, "quoter_v2_error");
                        continue;
                    }
                };

                let base_out_human = raw_amount_to_f64(q1.amount_out_raw, base_decimals(buy_pool));
                let quote_out_human =
                    raw_amount_to_f64(q2.amount_out_raw, quote_decimals(sell_pool));
                let gas_units = q1
                    .gas_estimate
                    .saturating_add(q2.gas_estimate)
                    .max(params.gas_units_dex_dex);
                let (gas_usd, gas_bps) = gas_cost_usd_and_bps(
                    gas_units,
                    snapshot.gas_price_wei,
                    snapshot.bnb_usd_price,
                    params.principal_usd,
                );
                let after_fee_bps =
                    (quote_out_human / cand.legs[0].amount_in_human - 1.0) * 10_000.0;
                let net_bps = after_fee_bps - gas_bps;
                update_max(&mut eval.best_dex_dex_net_bps, net_bps);

                if net_bps < params.min_net_bps {
                    debug!(
                        route = %cand.route_key,
                        block = snapshot.block_number,
                        pre_bps = cand.net_bps,
                        verified_bps = net_bps,
                        "QuoterV2 rejected crossed-tick dex_dex candidate"
                    );
                    bump_rejection(&mut eval.rejections, "quoter_v2_rejected");
                    continue;
                }

                cand.legs[0].amount_out_human = base_out_human;
                cand.legs[0].effective_price_quote_per_base =
                    cand.legs[0].amount_in_human / base_out_human;
                cand.legs[0].ticks_crossed = q1.initialized_ticks_crossed as i32;
                cand.legs[1].amount_in_human = base_out_human;
                cand.legs[1].amount_in_raw = Some(q1.amount_out_raw.to_string());
                cand.legs[1].amount_out_human = quote_out_human;
                cand.legs[1].effective_price_quote_per_base = quote_out_human / base_out_human;
                cand.legs[1].ticks_crossed = q2.initialized_ticks_crossed as i32;
                cand.gas_units = gas_units;
                cand.gas_cost_usd = gas_usd;
                cand.gas_cost_bps = gas_bps;
                cand.net_bps = net_bps;
                cand.expected_net_profit_usd = (quote_out_human - cand.legs[0].amount_in_human)
                    * cand.quote_usd_price
                    - gas_usd;
                cand.verification = QuoteVerification::QuoterV2Verified;
                verified.push(cand);
            }
            OpportunityFamily::CexDex => {
                let dex_idx = if cand.direction == "buy_dex_sell_cex" {
                    0usize
                } else {
                    1usize
                };
                let Some(pool_id) = cand.legs.get(dex_idx).and_then(|l| l.pool_id.as_ref()) else {
                    eval.evaluated_route_keys.remove(&cand.route_key);
                    bump_rejection(&mut eval.rejections, "quoter_v2_error");
                    continue;
                };
                let Some(pool) = pools_by_id.get(pool_id) else {
                    eval.evaluated_route_keys.remove(&cand.route_key);
                    bump_rejection(&mut eval.rejections, "quoter_v2_error");
                    continue;
                };
                let dex_leg = &cand.legs[dex_idx];
                let (Some(t_in), Some(t_out), Some(in_raw)) = (
                    dex_leg.token_in_address,
                    dex_leg.token_out_address,
                    dex_leg
                        .amount_in_raw
                        .as_deref()
                        .and_then(|s| s.parse::<U256>().ok()),
                ) else {
                    eval.evaluated_route_keys.remove(&cand.route_key);
                    bump_rejection(&mut eval.rejections, "quoter_v2_error");
                    continue;
                };

                let q = match feed
                    .verify_quoter_v2_single(
                        pool.dex,
                        t_in,
                        t_out,
                        in_raw,
                        pool.fee_pips,
                        snapshot.block_hash,
                    )
                    .await
                {
                    Ok(v) if !v.amount_out_raw.is_zero() => v,
                    Ok(_) | Err(_) => {
                        eval.evaluated_route_keys.remove(&cand.route_key);
                        bump_rejection(&mut eval.rejections, "quoter_v2_error");
                        continue;
                    }
                };

                match reconcile_verified_cex_dex_candidate(
                    &mut cand, pool, &q, snapshot, cex_books, params,
                ) {
                    QuoterReconcileOutcome::Accepted(verified_bps) => {
                        update_max(&mut eval.best_cex_dex_net_bps, verified_bps);
                        verified.push(cand);
                    }
                    QuoterReconcileOutcome::Rejected(verified_bps) => {
                        update_max(&mut eval.best_cex_dex_net_bps, verified_bps);
                        debug!(
                            route = %cand.route_key,
                            block = snapshot.block_number,
                            pre_bps = cand.net_bps,
                            verified_bps,
                            "QuoterV2 rejected crossed-tick cex_dex candidate"
                        );
                        bump_rejection(&mut eval.rejections, "quoter_v2_rejected");
                    }
                    QuoterReconcileOutcome::Invalid => {
                        eval.evaluated_route_keys.remove(&cand.route_key);
                        bump_rejection(&mut eval.rejections, "quoter_v2_error");
                    }
                }
            }
        }
    }

    verified.sort_by(|a, b| {
        b.net_bps
            .partial_cmp(&a.net_bps)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    eval.candidates = verified;
    eval
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clmm_quote::spot_price_quote_per_base;
    use crate::config::bsc_default_pools;
    use alloy_primitives::B256;
    use hft_clmm_book::get_sqrt_ratio_at_tick;

    fn pool_state(pool: &PoolConfig, tick: i32, liquidity: u128) -> PoolLiveState {
        let lo = get_sqrt_ratio_at_tick(tick).expect("tick lo");
        let hi = get_sqrt_ratio_at_tick(tick + 1).expect("tick hi");
        let sqrt_price_x96 = (lo + hi) / U256::from(2u64);
        let spot = spot_price_quote_per_base(pool, sqrt_price_x96).expect("spot");
        PoolLiveState {
            pool_id: pool.id.clone(),
            sqrt_price_x96,
            tick,
            liquidity,
            spot_price_quote_per_base: spot,
        }
    }

    fn canonical_hash(block_number: u64) -> B256 {
        let mut bytes = [0u8; 32];
        bytes[24..].copy_from_slice(&block_number.to_be_bytes());
        B256::from(bytes)
    }

    fn base_snapshot(
        block_number: u64,
        ts_ms: u64,
        pools: HashMap<String, PoolLiveState>,
    ) -> BlockSnapshot {
        BlockSnapshot {
            block_number,
            block_hash: canonical_hash(block_number),
            parent_hash: canonical_hash(block_number.saturating_sub(1)),
            block_timestamp_ms: ts_ms,
            fetched_at_ms: ts_ms + 200,
            rpc_latency_ms: 150,
            gas_price_wei: 50_000_000,
            bnb_usd_price: 434.0,
            pools,
        }
    }

    #[test]
    fn detects_positive_cross_dex_arb_and_tracks_multi_block_decay() {
        let all_pools = bsc_default_pools();
        // Use the two 100 ppm WBNB/USDT pools (PancakeSwap V3 & Uniswap V3).
        let p_pancake = all_pools[0].clone();
        let p_uni = all_pools[2].clone();
        let subset = vec![p_pancake.clone(), p_uni.clone()];
        let params = SearchParams {
            principal_usd: 500.0,
            min_net_bps: 1.0,
            ..SearchParams::default()
        };

        // WBNB/USDT has base_is_token0 = false, so higher tick => lower USDT/WBNB price.
        // Put pancake at tick -60_730 (cheaper WBNB) and uni at tick -60_740 (10 bps higher WBNB).
        let mut states_b1 = HashMap::new();
        states_b1.insert(
            p_pancake.id.clone(),
            pool_state(&p_pancake, -60_730, 5_000_000_000_000_000_000_000_000u128),
        );
        states_b1.insert(
            p_uni.id.clone(),
            pool_state(&p_uni, -60_740, 5_000_000_000_000_000_000_000_000u128),
        );

        let snap1 = base_snapshot(100, 1_700_000_000_000, states_b1.clone());
        let eval1 = evaluate_block(&snap1, &subset, &HashMap::new(), &params);
        assert_eq!(eval1.candidates.len(), 1);
        let c = &eval1.candidates[0];
        assert_eq!(c.family, OpportunityFamily::DexDex);
        assert_eq!(c.buy_venue, p_pancake.id);
        assert_eq!(c.sell_venue, p_uni.id);
        assert_eq!(c.verification, QuoteVerification::ExactActiveBand);
        assert!(!c.executable);
        assert!(c.research_only);
        // 10 ticks (~10 bps) - 2 bps fees - ~0.09 bps gas => ~7.9 bps net.
        assert!(c.net_bps > 7.0 && c.net_bps < 9.0, "net_bps={}", c.net_bps);

        let mut tracker = DecayTracker::new();
        assert!(tracker
            .update(&snap1, &eval1.candidates, &eval1.evaluated_route_keys)
            .is_empty());

        // Still alive on block 101 (+750ms).
        let snap2 = base_snapshot(101, 1_700_000_000_750, states_b1);
        let eval2 = evaluate_block(&snap2, &subset, &HashMap::new(), &params);
        assert!(tracker
            .update(&snap2, &eval2.candidates, &eval2.evaluated_route_keys)
            .is_empty());

        // Equalized on block 102 (+1500ms) -> arbed away!
        let mut states_b3 = HashMap::new();
        states_b3.insert(
            p_pancake.id.clone(),
            pool_state(&p_pancake, -60_735, 5_000_000_000_000_000_000_000_000u128),
        );
        states_b3.insert(
            p_uni.id.clone(),
            pool_state(&p_uni, -60_735, 5_000_000_000_000_000_000_000_000u128),
        );
        let snap3 = base_snapshot(102, 1_700_000_001_500, states_b3);
        let eval3 = evaluate_block(&snap3, &subset, &HashMap::new(), &params);
        assert!(eval3.candidates.is_empty());

        let settled = tracker.update(&snap3, &eval3.candidates, &eval3.evaluated_route_keys);
        assert_eq!(settled.len(), 1);
        assert_eq!(settled[0].first_seen_block, 100);
        assert_eq!(settled[0].last_seen_block, 101);
        assert_eq!(settled[0].disappeared_block, 102);
        assert_eq!(settled[0].survived_blocks, 2);
        assert_eq!(settled[0].survived_ms, 1_500);
        assert_eq!(settled[0].close_reason, DecayCloseReason::ConfirmedClosed);
    }

    #[test]
    fn detects_cex_dex_spread_and_marks_stale_interruption_distinct_from_closure() {
        let all_pools = bsc_default_pools();
        let pool = all_pools[0].clone(); // WBNB/USDT 100 ppm
        let state = pool_state(&pool, -60_735, 5_000_000_000_000_000_000_000_000u128);
        let dex_spot = state.spot_price_quote_per_base;

        let mut states = HashMap::new();
        states.insert(pool.id.clone(), state);
        let snap = base_snapshot(200, 1_700_000_010_000, states.clone());

        // Fresh Binance quote 20 bps above DEX spot -> profitable after 1 bps DEX + 8.5 bps CEX fees.
        let mut fresh_cex = HashMap::new();
        fresh_cex.insert(
            "BNBUSDT".to_string(),
            CexTopOfBook {
                symbol: "BNBUSDT".to_string(),
                bid_price: dex_spot * 1.0020,
                bid_qty: 20.0,
                ask_price: dex_spot * 1.0021,
                ask_qty: 20.0,
                received_at_ms: snap.fetched_at_ms - 100,
            },
        );
        let params = SearchParams {
            principal_usd: 500.0,
            min_net_bps: 1.0,
            ..SearchParams::default()
        };
        let eval_fresh = evaluate_block(&snap, std::slice::from_ref(&pool), &fresh_cex, &params);
        assert_eq!(eval_fresh.candidates.len(), 1);
        assert_eq!(eval_fresh.candidates[0].family, OpportunityFamily::CexDex);
        assert_eq!(eval_fresh.candidates[0].direction, "buy_dex_sell_cex");
        assert!(eval_fresh.candidates[0].net_bps > 9.0);

        let mut tracker = DecayTracker::new();
        assert!(tracker
            .update(
                &snap,
                &eval_fresh.candidates,
                &eval_fresh.evaluated_route_keys,
            )
            .is_empty());

        // Stale Binance quote (> 5000ms) must fail closed AND record ObservationInterrupted (not ConfirmedClosed).
        let snap_next = base_snapshot(201, 1_700_000_010_750, states);
        let mut stale_cex = fresh_cex;
        stale_cex.get_mut("BNBUSDT").expect("bnb").received_at_ms =
            snap_next.fetched_at_ms - 12_000;
        let eval_stale = evaluate_block(&snap_next, &[pool], &stale_cex, &params);
        assert!(eval_stale.candidates.is_empty());
        assert_eq!(eval_stale.rejections.get("stale_cex_quote"), Some(&1));

        let closed = tracker.update(
            &snap_next,
            &eval_stale.candidates,
            &eval_stale.evaluated_route_keys,
        );
        assert_eq!(closed.len(), 1);
        assert_eq!(
            closed[0].close_reason,
            DecayCloseReason::ObservationInterrupted
        );
    }

    #[test]
    fn quoter_v2_reconciles_cex_sell_leg_quantity_and_top_of_book_coverage() {
        let all_pools = bsc_default_pools();
        let pool = all_pools[0].clone(); // WBNB/USDT 100 ppm
        let state = pool_state(&pool, -60_735, 5_000_000_000_000_000_000_000_000u128);
        let dex_spot = state.spot_price_quote_per_base;

        let mut states = HashMap::new();
        states.insert(pool.id.clone(), state);
        let snap = base_snapshot(300, 1_700_000_020_000, states);

        let mut cex = HashMap::new();
        // Set bid_qty so local estimate (~1.15 BNB) is covered, whereas a larger verified amount (1.16 BNB) is not.
        cex.insert(
            "BNBUSDT".to_string(),
            CexTopOfBook {
                symbol: "BNBUSDT".to_string(),
                bid_price: dex_spot * 1.0030,
                bid_qty: 1.155,
                ask_price: dex_spot * 1.0031,
                ask_qty: 10.0,
                received_at_ms: snap.fetched_at_ms - 50,
            },
        );
        let params = SearchParams {
            principal_usd: 500.0,
            min_net_bps: 1.0,
            ..SearchParams::default()
        };
        let mut eval = evaluate_block(&snap, std::slice::from_ref(&pool), &cex, &params);
        assert_eq!(eval.candidates.len(), 1);
        let cand = &mut eval.candidates[0];
        assert_eq!(cand.cex_top_qty_covers, Some(true));

        // Simulate QuoterV2 returning 1.160 WBNB (higher than bid_qty 1.155).
        let verified_raw = f64_to_raw_amount(1.160, 18).expect("raw");
        let qres = crate::bsc_feed::QuoterV2Result {
            amount_out_raw: verified_raw,
            sqrt_price_after: U256::from(1u64),
            initialized_ticks_crossed: 2,
            gas_estimate: 140_000,
        };
        let outcome =
            reconcile_verified_cex_dex_candidate(cand, &pool, &qres, &snap, &cex, &params);
        assert!(matches!(outcome, QuoterReconcileOutcome::Accepted(_)));
        assert_eq!(cand.verification, QuoteVerification::QuoterV2Verified);
        // Both DEX output and CEX sell input must match 1.160 WBNB exactly (quantity conservation).
        assert!((cand.legs[0].amount_out_human - 1.160).abs() < 1e-6);
        assert!((cand.legs[1].amount_in_human - 1.160).abs() < 1e-6);
        assert!(
            (cand.legs[1].amount_out_human - 1.160 * cand.legs[1].effective_price_quote_per_base)
                .abs()
                < 1e-4
        );
        // Top-of-book coverage must be recomputed to false since 1.155 < 1.160.
        assert_eq!(cand.cex_top_qty_covers, Some(false));
    }

    #[test]
    fn non_contiguous_block_gap_interrupts_prior_decay_instead_of_inflating_survival() {
        let all_pools = bsc_default_pools();
        let p_pancake = all_pools[0].clone();
        let p_uni = all_pools[2].clone();
        let subset = vec![p_pancake.clone(), p_uni.clone()];
        let params = SearchParams {
            principal_usd: 500.0,
            min_net_bps: 1.0,
            ..SearchParams::default()
        };

        let mut spread_states = HashMap::new();
        spread_states.insert(
            p_pancake.id.clone(),
            pool_state(&p_pancake, -60_730, 5_000_000_000_000_000_000_000_000u128),
        );
        spread_states.insert(
            p_uni.id.clone(),
            pool_state(&p_uni, -60_740, 5_000_000_000_000_000_000_000_000u128),
        );

        let snap100 = base_snapshot(100, 1_700_000_000_000, spread_states.clone());
        let eval100 = evaluate_block(&snap100, &subset, &HashMap::new(), &params);
        assert_eq!(eval100.candidates.len(), 1);

        let mut tracker = DecayTracker::new();
        assert!(tracker
            .update(&snap100, &eval100.candidates, &eval100.evaluated_route_keys)
            .is_empty());

        // Jump directly to block 110 (blocks 101..=109 were skipped).
        let snap110 = base_snapshot(110, 1_700_000_007_500, spread_states.clone());
        let eval110 = evaluate_block(&snap110, &subset, &HashMap::new(), &params);
        assert_eq!(eval110.candidates.len(), 1);
        let interrupted =
            tracker.update(&snap110, &eval110.candidates, &eval110.evaluated_route_keys);
        assert_eq!(interrupted.len(), 1);
        assert_eq!(
            interrupted[0].close_reason,
            DecayCloseReason::ObservationInterrupted
        );
        assert_eq!(interrupted[0].first_seen_block, 100);
        assert_eq!(interrupted[0].last_seen_block, 100);
        assert_eq!(interrupted[0].survived_blocks, 1);

        // Next contiguous block 111 on a DIFFERENT fork (parent_hash != snap110.block_hash) must ALSO interrupt!
        let mut forked111 = base_snapshot(111, 1_700_000_008_250, spread_states);
        forked111.parent_hash = B256::repeat_byte(0xee);
        forked111.block_hash = B256::repeat_byte(0xff);
        let eval_fork111 = evaluate_block(&forked111, &subset, &HashMap::new(), &params);
        assert_eq!(eval_fork111.candidates.len(), 1);
        let fork_interrupted = tracker.update(
            &forked111,
            &eval_fork111.candidates,
            &eval_fork111.evaluated_route_keys,
        );
        assert_eq!(fork_interrupted.len(), 1);
        assert_eq!(
            fork_interrupted[0].close_reason,
            DecayCloseReason::ObservationInterrupted
        );
        assert_eq!(fork_interrupted[0].first_seen_block, 110);
        assert_eq!(fork_interrupted[0].last_seen_block, 110);
        assert_eq!(fork_interrupted[0].survived_blocks, 1);

        // Contiguous child block 112 on the new fork closes the fresh interval starting at block 111.
        let mut flat_states = HashMap::new();
        flat_states.insert(
            p_pancake.id.clone(),
            pool_state(&p_pancake, -60_735, 5_000_000_000_000_000_000_000_000u128),
        );
        flat_states.insert(
            p_uni.id.clone(),
            pool_state(&p_uni, -60_735, 5_000_000_000_000_000_000_000_000u128),
        );
        let mut snap112 = base_snapshot(112, 1_700_000_009_000, flat_states);
        snap112.parent_hash = forked111.block_hash;
        let eval112 = evaluate_block(&snap112, &subset, &HashMap::new(), &params);
        let closed = tracker.update(&snap112, &eval112.candidates, &eval112.evaluated_route_keys);
        assert_eq!(closed.len(), 1);
        assert_eq!(closed[0].close_reason, DecayCloseReason::ConfirmedClosed);
        assert_eq!(closed[0].first_seen_block, 111);
        assert_eq!(closed[0].last_seen_block, 111);
        assert_eq!(closed[0].survived_blocks, 1);
    }

    #[test]
    fn unverified_crossed_tick_candidate_does_not_inflate_best_net_bps_before_quoter() {
        let all_pools = bsc_default_pools();
        let p_pancake = all_pools[0].clone();
        let p_uni = all_pools[2].clone();
        let subset = vec![p_pancake.clone(), p_uni.clone()];
        let params = SearchParams {
            principal_usd: 2_000.0,
            min_net_bps: 1.0,
            verify_crossed_ticks: true,
            ..SearchParams::default()
        };

        // Thin active tick liquidity causes the swap to cross ticks => NeedsQuoterV2.
        let mut states = HashMap::new();
        states.insert(
            p_pancake.id.clone(),
            pool_state(&p_pancake, -60_700, 100_000_000_000_000_000_000_000u128),
        );
        states.insert(
            p_uni.id.clone(),
            pool_state(&p_uni, -60_750, 100_000_000_000_000_000_000_000u128),
        );
        let snap = base_snapshot(400, 1_700_000_030_000, states);
        let eval = evaluate_block(&snap, &subset, &HashMap::new(), &params);
        assert_eq!(eval.candidates.len(), 1);
        assert_eq!(
            eval.candidates[0].verification,
            QuoteVerification::NeedsQuoterV2
        );
        assert!(eval.candidates[0].net_bps > 10.0);
        // The unverified positive constant-liquidity pre-filter estimate must NOT inflate best_dex_dex_net_bps.
        assert!(
            eval.best_dex_dex_net_bps
                .is_none_or(|v| v < params.min_net_bps),
            "unverified pre-filter polluted best_dex_dex_net_bps={:?}",
            eval.best_dex_dex_net_bps
        );

        // Similarly, a crossed-tick negative pre-filter quote must NOT count as ConfirmedClosed.
        let mut thin_flat = HashMap::new();
        thin_flat.insert(
            p_pancake.id.clone(),
            pool_state(&p_pancake, -60_735, 100_000_000_000_000_000_000_000u128),
        );
        thin_flat.insert(
            p_uni.id.clone(),
            pool_state(&p_uni, -60_735, 100_000_000_000_000_000_000_000u128),
        );
        let snap_neg = base_snapshot(401, 1_700_000_030_750, thin_flat);
        let eval_neg = evaluate_block(&snap_neg, &subset, &HashMap::new(), &params);
        assert!(eval_neg.candidates.is_empty());
        assert!(
            eval_neg.evaluated_route_keys.is_empty(),
            "crossed-tick unverified negative quote must not claim confirmed evaluation"
        );
    }
}
