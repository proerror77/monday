//! Crash-safe atomic `status.json` (`monday.mev_search_rollup.v1`) and bounded append-only
//! `candidates.jsonl` writer for the read-only cold seam consumed by GCP MondayV3.

#![forbid(unsafe_code)]

use crate::bsc_feed::BlockSnapshot;
use crate::bundle::VerifiedBundleMetadata;
use crate::config::SearchParams;
use crate::search::{
    ActiveOpportunityDecay, BlockEvaluation, DecayCloseReason, OpportunityFamily,
    QuoteVerification, SearchCandidate, SettledDecayRecord,
};
use crate::{RESEARCH_ONLY_SHADOW, SCHEMA_VERSION};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use thiserror::Error;

const MAX_LATENCY_WINDOW: usize = 512;
const MAX_RECENT_ITEMS: usize = 50;
const MAX_JSONL_BYTES: u64 = 20 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum JournalError {
    #[error("journal I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("journal JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DecaySummary {
    pub settled_count: u64,
    pub interrupted_count: u64,
    pub single_block_count: u64,
    pub multi_block_count: u64,
    pub mean_survived_blocks: f64,
    pub mean_survived_ms: f64,
    pub max_survived_blocks: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchStatusRollup {
    pub schema_version: String,
    pub session_id: String,
    pub chain_id: u64,
    pub research_only: bool,
    pub executable: bool,
    pub started_at_ms: u64,
    pub updated_at_ms: u64,
    pub latest_block_number: u64,
    pub latest_block_hash: String,
    pub latest_block_timestamp_ms: u64,
    pub latest_gas_price_wei: u128,
    pub latest_bnb_usd_price: f64,
    pub pools_tracked: usize,
    pub pools_live_last_block: usize,
    pub cex_symbols_live: usize,
    pub blocks_scanned: u64,
    pub rpc_errors: u64,
    pub routes_evaluated_total: u64,
    pub dex_dex_routes_total: u64,
    pub cex_dex_routes_total: u64,
    pub candidates_emitted_total: u64,
    pub dex_dex_candidates_total: u64,
    pub cex_dex_candidates_total: u64,
    pub exact_active_band_total: u64,
    pub quoter_v2_verified_total: u64,
    pub best_dex_dex_net_bps_seen: Option<f64>,
    pub best_cex_dex_net_bps_seen: Option<f64>,
    pub rpc_latency_ms_p50: u64,
    pub rpc_latency_ms_p99: u64,
    pub compute_latency_us_p50: u64,
    pub compute_latency_us_p99: u64,
    pub params: SearchParams,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_bundle: Option<VerifiedBundleMetadata>,
    pub rejections_total: BTreeMap<String, u64>,
    pub decay_summary: DecaySummary,
    pub active_candidates: Vec<SearchCandidate>,
    pub active_decay: Vec<ActiveOpportunityDecay>,
    pub recent_candidates: Vec<SearchCandidate>,
    pub recent_settled_decay: Vec<SettledDecayRecord>,
    pub evidence_digest: String,
}

#[derive(Debug, Serialize)]
#[serde(tag = "record_type", rename_all = "snake_case")]
enum JournalLine<'a> {
    Candidate {
        session_id: &'a str,
        payload: &'a SearchCandidate,
    },
    SettledDecay {
        session_id: &'a str,
        payload: &'a SettledDecayRecord,
    },
    BundleConfigActivated {
        session_id: &'a str,
        effective_after_block: u64,
        verified_bundle: &'a VerifiedBundleMetadata,
        params: &'a SearchParams,
    },
}

/// Stateful rollup accumulator + crash-safe file journal.
pub struct SearchJournal {
    out_dir: PathBuf,
    status_path: PathBuf,
    jsonl_path: PathBuf,
    session_id: String,
    started_at_ms: u64,
    pools_tracked: usize,
    params: SearchParams,
    verified_bundle: Option<VerifiedBundleMetadata>,
    blocks_scanned: u64,
    rpc_errors: u64,
    routes_evaluated_total: u64,
    dex_dex_routes_total: u64,
    cex_dex_routes_total: u64,
    candidates_emitted_total: u64,
    dex_dex_candidates_total: u64,
    cex_dex_candidates_total: u64,
    exact_active_band_total: u64,
    quoter_v2_verified_total: u64,
    best_dex_dex_net_bps_seen: Option<f64>,
    best_cex_dex_net_bps_seen: Option<f64>,
    rejections_total: BTreeMap<String, u64>,
    rpc_latencies_ms: VecDeque<u64>,
    compute_latencies_us: VecDeque<u64>,
    recent_candidates: VecDeque<SearchCandidate>,
    recent_settled_decay: VecDeque<SettledDecayRecord>,
    settled_count: u64,
    interrupted_count: u64,
    single_block_count: u64,
    multi_block_count: u64,
    total_survived_blocks: u64,
    total_survived_ms: u64,
    max_survived_blocks: u64,
    max_jsonl_bytes: u64,
    segment_index: u64,
}

impl SearchJournal {
    pub fn open(
        out_dir: impl AsRef<Path>,
        session_id: String,
        started_at_ms: u64,
        pools_tracked: usize,
        params: SearchParams,
    ) -> Result<Self, JournalError> {
        let out_dir = out_dir.as_ref().to_path_buf();
        fs::create_dir_all(&out_dir)?;
        let status_path = out_dir.join("status.json");
        let jsonl_path = out_dir.join("candidates.jsonl");
        quarantine_torn_jsonl_if_needed(&out_dir, &jsonl_path, &session_id)?;
        Ok(Self {
            out_dir,
            status_path,
            jsonl_path,
            session_id,
            started_at_ms,
            pools_tracked,
            params,
            verified_bundle: None,
            blocks_scanned: 0,
            rpc_errors: 0,
            routes_evaluated_total: 0,
            dex_dex_routes_total: 0,
            cex_dex_routes_total: 0,
            candidates_emitted_total: 0,
            dex_dex_candidates_total: 0,
            cex_dex_candidates_total: 0,
            exact_active_band_total: 0,
            quoter_v2_verified_total: 0,
            best_dex_dex_net_bps_seen: None,
            best_cex_dex_net_bps_seen: None,
            rejections_total: BTreeMap::new(),
            rpc_latencies_ms: VecDeque::with_capacity(MAX_LATENCY_WINDOW),
            compute_latencies_us: VecDeque::with_capacity(MAX_LATENCY_WINDOW),
            recent_candidates: VecDeque::with_capacity(MAX_RECENT_ITEMS),
            recent_settled_decay: VecDeque::with_capacity(MAX_RECENT_ITEMS),
            settled_count: 0,
            interrupted_count: 0,
            single_block_count: 0,
            multi_block_count: 0,
            total_survived_blocks: 0,
            total_survived_ms: 0,
            max_survived_blocks: 0,
            max_jsonl_bytes: MAX_JSONL_BYTES,
            segment_index: 0,
        })
    }

    pub fn with_max_jsonl_bytes(mut self, max_bytes: u64) -> Self {
        self.max_jsonl_bytes = max_bytes.max(1);
        self
    }

    pub fn record_rpc_error(&mut self) {
        self.rpc_errors = self.rpc_errors.saturating_add(1);
    }

    pub fn set_verified_bundle(&mut self, meta: VerifiedBundleMetadata) {
        self.verified_bundle = Some(meta);
    }

    pub fn set_params(&mut self, params: SearchParams) {
        self.params = params;
    }

    /// Persists an immutable `bundle_config_activated` provenance record in `candidates.jsonl`
    /// BEFORE updating active search parameters or verified bundle metadata so every prior and
    /// subsequent candidate/decay record can be attributed to its exact signed bundle and block boundary.
    pub fn record_bundle_activation(
        &mut self,
        effective_after_block: u64,
        meta: VerifiedBundleMetadata,
        params: SearchParams,
    ) -> Result<(), JournalError> {
        let mut dir_changed = false;
        let line = JournalLine::BundleConfigActivated {
            session_id: &self.session_id,
            effective_after_block,
            verified_bundle: &meta,
            params: &params,
        };
        let encoded = serde_json::to_vec(&line)?;
        let existed = self.jsonl_path.exists();
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.jsonl_path)?;
        if !existed {
            dir_changed = true;
        }
        file.write_all(&encoded)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        if dir_changed {
            self.sync_out_dir()?;
        }
        self.params = params;
        self.verified_bundle = Some(meta);
        Ok(())
    }

    pub fn record_bundle_reload_error(&mut self, error: String) {
        if let Some(meta) = self.verified_bundle.as_mut() {
            meta.last_reload_error = Some(error);
        }
    }

    pub fn record_block(
        &mut self,
        snapshot: &BlockSnapshot,
        eval: &BlockEvaluation,
        settled_decay: &[SettledDecayRecord],
        active_decay: Vec<ActiveOpportunityDecay>,
        cex_symbols_live: usize,
        compute_latency_us: u64,
    ) -> Result<SearchStatusRollup, JournalError> {
        // Persist append-only candidate/decay evidence FIRST before mutating any in-memory
        // counters so a failed JSONL write can never advance status.json statistics past
        // unpersisted evidence.
        if !eval.candidates.is_empty() || !settled_decay.is_empty() {
            self.append_jsonl(&eval.candidates, settled_decay)?;
        }

        self.blocks_scanned = self.blocks_scanned.saturating_add(1);
        self.routes_evaluated_total = self
            .routes_evaluated_total
            .saturating_add(eval.evaluated_routes);
        self.dex_dex_routes_total = self
            .dex_dex_routes_total
            .saturating_add(eval.dex_dex_routes);
        self.cex_dex_routes_total = self
            .cex_dex_routes_total
            .saturating_add(eval.cex_dex_routes);

        push_bounded(
            &mut self.rpc_latencies_ms,
            snapshot.rpc_latency_ms,
            MAX_LATENCY_WINDOW,
        );
        push_bounded(
            &mut self.compute_latencies_us,
            compute_latency_us,
            MAX_LATENCY_WINDOW,
        );

        for (reason, count) in &eval.rejections {
            *self.rejections_total.entry(reason.clone()).or_insert(0) += *count;
        }
        if let Some(best) = eval.best_dex_dex_net_bps {
            update_opt_max(&mut self.best_dex_dex_net_bps_seen, best);
        }
        if let Some(best) = eval.best_cex_dex_net_bps {
            update_opt_max(&mut self.best_cex_dex_net_bps_seen, best);
        }

        for cand in &eval.candidates {
            self.candidates_emitted_total = self.candidates_emitted_total.saturating_add(1);
            match cand.family {
                OpportunityFamily::DexDex => {
                    self.dex_dex_candidates_total = self.dex_dex_candidates_total.saturating_add(1);
                }
                OpportunityFamily::CexDex => {
                    self.cex_dex_candidates_total = self.cex_dex_candidates_total.saturating_add(1);
                }
            }
            match cand.verification {
                QuoteVerification::ExactActiveBand => {
                    self.exact_active_band_total = self.exact_active_band_total.saturating_add(1);
                }
                QuoteVerification::QuoterV2Verified => {
                    self.quoter_v2_verified_total = self.quoter_v2_verified_total.saturating_add(1);
                }
                _ => {}
            }
            push_bounded(&mut self.recent_candidates, cand.clone(), MAX_RECENT_ITEMS);
        }

        for rec in settled_decay {
            match rec.close_reason {
                DecayCloseReason::ConfirmedClosed => {
                    self.settled_count = self.settled_count.saturating_add(1);
                    if rec.survived_blocks <= 1 {
                        self.single_block_count = self.single_block_count.saturating_add(1);
                    } else {
                        self.multi_block_count = self.multi_block_count.saturating_add(1);
                    }
                    self.total_survived_blocks = self
                        .total_survived_blocks
                        .saturating_add(rec.survived_blocks);
                    self.total_survived_ms = self.total_survived_ms.saturating_add(rec.survived_ms);
                    if rec.survived_blocks > self.max_survived_blocks {
                        self.max_survived_blocks = rec.survived_blocks;
                    }
                }
                DecayCloseReason::ObservationInterrupted => {
                    self.interrupted_count = self.interrupted_count.saturating_add(1);
                }
            }
            push_bounded(
                &mut self.recent_settled_decay,
                rec.clone(),
                MAX_RECENT_ITEMS,
            );
        }

        let decay_summary = DecaySummary {
            settled_count: self.settled_count,
            interrupted_count: self.interrupted_count,
            single_block_count: self.single_block_count,
            multi_block_count: self.multi_block_count,
            mean_survived_blocks: if self.settled_count > 0 {
                (self.total_survived_blocks as f64) / (self.settled_count as f64)
            } else {
                0.0
            },
            mean_survived_ms: if self.settled_count > 0 {
                (self.total_survived_ms as f64) / (self.settled_count as f64)
            } else {
                0.0
            },
            max_survived_blocks: self.max_survived_blocks,
        };

        let mut rollup = SearchStatusRollup {
            schema_version: SCHEMA_VERSION.to_string(),
            session_id: self.session_id.clone(),
            chain_id: self.params.chain_id,
            research_only: RESEARCH_ONLY_SHADOW,
            executable: false,
            started_at_ms: self.started_at_ms,
            updated_at_ms: snapshot.fetched_at_ms,
            latest_block_number: snapshot.block_number,
            latest_block_hash: format!("{:#x}", snapshot.block_hash),
            latest_block_timestamp_ms: snapshot.block_timestamp_ms,
            latest_gas_price_wei: snapshot.gas_price_wei,
            latest_bnb_usd_price: snapshot.bnb_usd_price,
            pools_tracked: self.pools_tracked,
            pools_live_last_block: snapshot.pools.len(),
            cex_symbols_live,
            blocks_scanned: self.blocks_scanned,
            rpc_errors: self.rpc_errors,
            routes_evaluated_total: self.routes_evaluated_total,
            dex_dex_routes_total: self.dex_dex_routes_total,
            cex_dex_routes_total: self.cex_dex_routes_total,
            candidates_emitted_total: self.candidates_emitted_total,
            dex_dex_candidates_total: self.dex_dex_candidates_total,
            cex_dex_candidates_total: self.cex_dex_candidates_total,
            exact_active_band_total: self.exact_active_band_total,
            quoter_v2_verified_total: self.quoter_v2_verified_total,
            best_dex_dex_net_bps_seen: self.best_dex_dex_net_bps_seen,
            best_cex_dex_net_bps_seen: self.best_cex_dex_net_bps_seen,
            rpc_latency_ms_p50: percentile(&self.rpc_latencies_ms, 50),
            rpc_latency_ms_p99: percentile(&self.rpc_latencies_ms, 99),
            compute_latency_us_p50: percentile(&self.compute_latencies_us, 50),
            compute_latency_us_p99: percentile(&self.compute_latencies_us, 99),
            params: self.params.clone(),
            verified_bundle: self.verified_bundle.clone(),
            rejections_total: self.rejections_total.clone(),
            decay_summary,
            active_candidates: eval.candidates.clone(),
            active_decay,
            recent_candidates: self.recent_candidates.iter().cloned().collect(),
            recent_settled_decay: self.recent_settled_decay.iter().cloned().collect(),
            evidence_digest: String::new(),
        };

        let digest_input = serde_json::to_vec(&rollup)?;
        let digest = Sha256::digest(&digest_input);
        rollup.evidence_digest = format!("sha256:{}", hex::encode(digest));

        self.write_status_atomic(&rollup)?;
        Ok(rollup)
    }

    fn append_jsonl(
        &mut self,
        candidates: &[SearchCandidate],
        settled_decay: &[SettledDecayRecord],
    ) -> Result<(), JournalError> {
        let mut dir_changed = match fs::metadata(&self.jsonl_path) {
            Ok(meta) => {
                if meta.len() >= self.max_jsonl_bytes {
                    // Rotate to a unique immutable segment filename so prior candidate evidence is never overwritten.
                    let mut archived = self.out_dir.join(format!(
                        "candidates.{}.seg{:06}.jsonl",
                        self.session_id, self.segment_index
                    ));
                    while archived.exists() {
                        self.segment_index = self.segment_index.saturating_add(1);
                        archived = self.out_dir.join(format!(
                            "candidates.{}.seg{:06}.jsonl",
                            self.session_id, self.segment_index
                        ));
                    }
                    self.segment_index = self.segment_index.saturating_add(1);
                    fs::rename(&self.jsonl_path, archived)?;
                    true
                } else {
                    false
                }
            }
            Err(_) => true,
        };
        let existed_before_open = !dir_changed;
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.jsonl_path)?;
        if !existed_before_open {
            dir_changed = true;
        }
        for cand in candidates {
            let line = serde_json::to_string(&JournalLine::Candidate {
                session_id: &self.session_id,
                payload: cand,
            })?;
            writeln!(file, "{line}")?;
        }
        for rec in settled_decay {
            let line = serde_json::to_string(&JournalLine::SettledDecay {
                session_id: &self.session_id,
                payload: rec,
            })?;
            writeln!(file, "{line}")?;
        }
        file.flush()?;
        file.sync_all()?;
        if dir_changed {
            self.sync_out_dir()?;
        }
        Ok(())
    }

    fn write_status_atomic(&self, rollup: &SearchStatusRollup) -> Result<(), JournalError> {
        let tmp_path = self.out_dir.join("status.json.tmp");
        let bytes = serde_json::to_vec_pretty(rollup)?;
        {
            let mut file = fs::File::create(&tmp_path)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
        }
        fs::rename(&tmp_path, &self.status_path)?;
        self.sync_out_dir()?;
        Ok(())
    }

    fn sync_out_dir(&self) -> Result<(), JournalError> {
        #[cfg(unix)]
        {
            fs::File::open(&self.out_dir)?.sync_all()?;
        }
        Ok(())
    }
}

fn quarantine_torn_jsonl_if_needed(
    out_dir: &Path,
    jsonl_path: &Path,
    session_id: &str,
) -> Result<(), JournalError> {
    let Ok(meta) = fs::metadata(jsonl_path) else {
        return Ok(());
    };
    if meta.len() == 0 {
        return Ok(());
    }
    let bytes = fs::read(jsonl_path)?;
    let ends_with_newline = bytes.last() == Some(&b'\n');
    let last_line_valid = if ends_with_newline {
        let trimmed = bytes.strip_suffix(b"\n").unwrap_or(&bytes);
        let last_line_bytes = match trimmed.iter().rposition(|&b| b == b'\n') {
            Some(pos) => &trimmed[pos + 1..],
            None => trimmed,
        };
        std::str::from_utf8(last_line_bytes)
            .ok()
            .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok())
            .is_some()
    } else {
        false
    };
    if ends_with_newline && last_line_valid {
        return Ok(());
    }
    // Isolate a torn/corrupt pre-existing JSONL file into a unique immutable quarantine
    // segment so future appends never concatenate onto an incomplete record.
    let mut idx = 0u64;
    let mut quarantined = out_dir.join(format!(
        "candidates.{session_id}.corrupt_tail_seg{idx:06}.jsonl"
    ));
    while quarantined.exists() {
        idx = idx.saturating_add(1);
        quarantined = out_dir.join(format!(
            "candidates.{session_id}.corrupt_tail_seg{idx:06}.jsonl"
        ));
    }
    fs::rename(jsonl_path, quarantined)?;
    #[cfg(unix)]
    {
        fs::File::open(out_dir)?.sync_all()?;
    }
    Ok(())
}

fn push_bounded<T>(buf: &mut VecDeque<T>, item: T, cap: usize) {
    if buf.len() >= cap {
        buf.pop_front();
    }
    buf.push_back(item);
}

fn update_opt_max(slot: &mut Option<f64>, val: f64) {
    if !val.is_finite() {
        return;
    }
    match slot {
        Some(prev) if *prev >= val => {}
        _ => *slot = Some(val),
    }
}

fn percentile(samples: &VecDeque<u64>, pct: usize) -> u64 {
    if samples.is_empty() {
        return 0;
    }
    let mut sorted: Vec<u64> = samples.iter().copied().collect();
    sorted.sort_unstable();
    let idx = ((sorted.len() - 1) * pct) / 100;
    sorted[idx]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::{OpportunityFamily, QuoteVerification};
    use alloy_primitives::B256;
    use std::collections::HashMap;
    use tempfile::tempdir;

    #[test]
    fn writes_atomic_status_rollup_and_append_only_jsonl() {
        let dir = tempdir().expect("tempdir");
        let params = SearchParams::default();
        let mut journal = SearchJournal::open(
            dir.path(),
            "bsc-mev-test".to_string(),
            1_700_000_000_000,
            15,
            params,
        )
        .expect("open journal");

        let snap = BlockSnapshot {
            block_number: 139_790_000,
            block_hash: B256::repeat_byte(0x11),
            parent_hash: B256::repeat_byte(0x10),
            block_timestamp_ms: 1_700_000_001_000,
            fetched_at_ms: 1_700_000_001_200,
            rpc_latency_ms: 140,
            gas_price_wei: 50_000_000,
            bnb_usd_price: 434.2,
            pools: HashMap::new(),
        };
        let cand = SearchCandidate {
            route_key: "dex_dex:WBNB/USDT:a->b".to_string(),
            block_number: snap.block_number,
            block_hash: format!("{:#x}", snap.block_hash),
            block_timestamp_ms: snap.block_timestamp_ms,
            observed_at_ms: snap.fetched_at_ms,
            chain_id: 56,
            family: OpportunityFamily::DexDex,
            direction: "buy_pool_a_sell_pool_b".to_string(),
            pair: "WBNB/USDT".to_string(),
            buy_venue: "a".to_string(),
            sell_venue: "b".to_string(),
            principal_usd: 2_000.0,
            quote_usd_price: 1.0,
            spot_gross_bps: 8.5,
            fee_bps: 2.0,
            gas_units: 210_000,
            gas_cost_usd: 0.0046,
            gas_cost_bps: 0.023,
            net_bps: 6.1,
            expected_net_profit_usd: 1.22,
            verification: QuoteVerification::ExactActiveBand,
            cost_coverage: "partial_no_builder_tip".to_string(),
            cex_quote_age_ms: None,
            cex_top_qty_covers: None,
            executable: false,
            research_only: true,
            legs: vec![],
        };
        let eval = BlockEvaluation {
            block_number: snap.block_number,
            evaluated_routes: 30,
            dex_dex_routes: 12,
            cex_dex_routes: 18,
            candidates: vec![cand],
            rejections: BTreeMap::from([("negative_gross_spread".to_string(), 29)]),
            best_dex_dex_net_bps: Some(6.1),
            best_cex_dex_net_bps: Some(-3.2),
            evaluated_route_keys: std::collections::HashSet::new(),
        };
        let settled = vec![
            SettledDecayRecord {
                route_key: "dex_dex:WBNB/USDT:x->y".to_string(),
                family: OpportunityFamily::DexDex,
                pair: "WBNB/USDT".to_string(),
                buy_venue: "x".to_string(),
                sell_venue: "y".to_string(),
                first_seen_block: 139_789_998,
                last_seen_block: 139_789_999,
                disappeared_block: 139_790_000,
                survived_blocks: 2,
                survived_ms: 1_500,
                peak_net_bps: 5.5,
                final_net_bps: 4.1,
                peak_profit_usd: 1.1,
                verification: QuoteVerification::QuoterV2Verified,
                close_reason: DecayCloseReason::ConfirmedClosed,
            },
            SettledDecayRecord {
                route_key: "cex_dex:WBNB/USDT:x->binance:BNBUSDT".to_string(),
                family: OpportunityFamily::CexDex,
                pair: "WBNB/USDT".to_string(),
                buy_venue: "x".to_string(),
                sell_venue: "binance:BNBUSDT".to_string(),
                first_seen_block: 139_789_999,
                last_seen_block: 139_789_999,
                disappeared_block: 139_790_000,
                survived_blocks: 1,
                survived_ms: 750,
                peak_net_bps: 3.5,
                final_net_bps: 3.5,
                peak_profit_usd: 0.7,
                verification: QuoteVerification::ExactActiveBand,
                close_reason: DecayCloseReason::ObservationInterrupted,
            },
        ];

        let rollup = journal
            .record_block(&snap, &eval, &settled, vec![], 5, 42)
            .expect("record block");
        assert_eq!(rollup.schema_version, SCHEMA_VERSION);
        assert!(rollup.research_only);
        assert!(!rollup.executable);
        assert!(rollup.evidence_digest.starts_with("sha256:"));
        assert_eq!(rollup.evidence_digest.len(), 7 + 64);
        assert_eq!(rollup.decay_summary.settled_count, 1);
        assert_eq!(rollup.decay_summary.interrupted_count, 1);
        assert_eq!(rollup.decay_summary.single_block_count, 0);
        assert_eq!(rollup.decay_summary.multi_block_count, 1);

        let status_bytes = fs::read(dir.path().join("status.json")).expect("read status.json");
        let parsed: SearchStatusRollup =
            serde_json::from_slice(&status_bytes).expect("parse status.json");
        assert_eq!(parsed.evidence_digest, rollup.evidence_digest);

        let jsonl = fs::read_to_string(dir.path().join("candidates.jsonl")).expect("read jsonl");
        assert_eq!(jsonl.lines().count(), 3);
    }

    #[test]
    fn jsonl_rotation_creates_unique_non_overwriting_segments() {
        let dir = tempdir().expect("tempdir");
        let mut journal = SearchJournal::open(
            dir.path(),
            "bsc-mev-rot".to_string(),
            1_700_000_000_000,
            15,
            SearchParams::default(),
        )
        .expect("open journal")
        .with_max_jsonl_bytes(10);

        let snap = BlockSnapshot {
            block_number: 1,
            block_hash: B256::repeat_byte(0x22),
            parent_hash: B256::repeat_byte(0x21),
            block_timestamp_ms: 1_700_000_001_000,
            fetched_at_ms: 1_700_000_001_100,
            rpc_latency_ms: 50,
            gas_price_wei: 50_000_000,
            bnb_usd_price: 434.0,
            pools: HashMap::new(),
        };
        let empty_eval = BlockEvaluation::default();
        for idx in 0..3u64 {
            let rec = SettledDecayRecord {
                route_key: format!("route-{idx}"),
                family: OpportunityFamily::DexDex,
                pair: "WBNB/USDT".to_string(),
                buy_venue: "a".to_string(),
                sell_venue: "b".to_string(),
                first_seen_block: idx,
                last_seen_block: idx,
                disappeared_block: idx + 1,
                survived_blocks: 1,
                survived_ms: 750,
                peak_net_bps: 2.0,
                final_net_bps: 2.0,
                peak_profit_usd: 0.4,
                verification: QuoteVerification::ExactActiveBand,
                close_reason: DecayCloseReason::ConfirmedClosed,
            };
            journal
                .record_block(&snap, &empty_eval, &[rec], vec![], 5, 10)
                .expect("record rotation");
        }
        assert!(dir
            .path()
            .join("candidates.bsc-mev-rot.seg000000.jsonl")
            .exists());
        assert!(dir
            .path()
            .join("candidates.bsc-mev-rot.seg000001.jsonl")
            .exists());
        assert!(dir.path().join("candidates.jsonl").exists());
        let seg0 = fs::read_to_string(dir.path().join("candidates.bsc-mev-rot.seg000000.jsonl"))
            .expect("seg0");
        let seg1 = fs::read_to_string(dir.path().join("candidates.bsc-mev-rot.seg000001.jsonl"))
            .expect("seg1");
        let active = fs::read_to_string(dir.path().join("candidates.jsonl")).expect("active");
        assert!(seg0.contains("route-0"));
        assert!(seg1.contains("route-1"));
        assert!(active.contains("route-2"));
    }

    #[test]
    fn failed_jsonl_append_leaves_journal_counters_unchanged() {
        let dir = tempdir().expect("tempdir");
        let mut journal = SearchJournal::open(
            dir.path(),
            "bsc-mev-failclosed".to_string(),
            1_700_000_000_000,
            15,
            SearchParams::default(),
        )
        .expect("open journal");

        // Block candidates.jsonl with a directory so append_jsonl fails deterministically.
        fs::create_dir(dir.path().join("candidates.jsonl")).expect("create blocking dir");

        let snap = BlockSnapshot {
            block_number: 42,
            block_hash: B256::repeat_byte(0x33),
            parent_hash: B256::repeat_byte(0x32),
            block_timestamp_ms: 1_700_000_001_000,
            fetched_at_ms: 1_700_000_001_100,
            rpc_latency_ms: 50,
            gas_price_wei: 50_000_000,
            bnb_usd_price: 434.0,
            pools: HashMap::new(),
        };
        let rec = SettledDecayRecord {
            route_key: "dex_dex:WBNB/USDT:a->b".to_string(),
            family: OpportunityFamily::DexDex,
            pair: "WBNB/USDT".to_string(),
            buy_venue: "a".to_string(),
            sell_venue: "b".to_string(),
            first_seen_block: 41,
            last_seen_block: 41,
            disappeared_block: 42,
            survived_blocks: 1,
            survived_ms: 750,
            peak_net_bps: 3.0,
            final_net_bps: 3.0,
            peak_profit_usd: 0.6,
            verification: QuoteVerification::ExactActiveBand,
            close_reason: DecayCloseReason::ConfirmedClosed,
        };

        let err = journal
            .record_block(&snap, &BlockEvaluation::default(), &[rec], vec![], 5, 10)
            .expect_err("directory at candidates.jsonl must fail record_block");
        assert!(matches!(err, JournalError::Io(_)));
        assert_eq!(journal.blocks_scanned, 0);
        assert_eq!(journal.settled_count, 0);
        assert!(!dir.path().join("status.json").exists());
    }
}
