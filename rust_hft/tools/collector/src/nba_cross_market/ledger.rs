//! Hash-chained append-only `snapshots.jsonl` and atomic `shadow_ledger.json` persistence
//! for passive zero-fee Maker quote lifecycle, toxic-flow cancellation, and simulated fills.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{bail, Context, Result};
use hft_fs_safety::{ensure_real_directory, write_json_atomic, WritePolicy};
use ring::digest;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::market_data::{BookLevel, OutcomeOrderBook};
use super::model::{
    active_net_edge, compute_fractional_kelly_usd, max_valid_live_anchor,
    resolve_verified_taker_with_budget, GameScanReport, TakerBudgetTarget,
};
use super::spec::{
    canonical_jcs_string, sha256_jcs_value, ClockSafetyWindow, ExecutionAction, NbaCrossMarketSpec,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenMakerQuote {
    pub quote_key: String,
    pub poly_slug: String,
    pub team: String,
    pub token_id: String,
    pub bid_price: f64,
    pub notional_usd: f64,
    pub fair_prob_at_quote: f64,
    pub created_utc_ms: i64,
    pub updated_utc_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FilledShadowPosition {
    pub quote_key: String,
    pub poly_slug: String,
    pub team: String,
    pub token_id: String,
    pub fill_mode: String,
    pub entry_price: f64,
    pub fee_per_share: f64,
    pub notional_usd: f64,
    pub fair_prob_l2: f64,
    pub filled_utc_ms: i64,
    /// Net realized PnL in USD upon contract settlement, strictly **net of `incurred_fee_usd()`**
    /// (`payout_usd - notional_usd - incurred_fee_usd()`). While `None` (unsettled), Foundry cash
    /// and NAV projections deduct `incurred_fee_usd()` separately so fees are never omitted or double-counted.
    pub realized_pnl_usd: Option<f64>,
}

impl FilledShadowPosition {
    /// Returns the USD fee already paid at execution (`shares * fee_per_share`).
    pub fn incurred_fee_usd(&self) -> f64 {
        if !self.entry_price.is_finite()
            || self.entry_price <= 0.0
            || !self.notional_usd.is_finite()
            || self.notional_usd <= 0.0
            || !self.fee_per_share.is_finite()
            || self.fee_per_share <= 0.0
        {
            return 0.0;
        }
        (self.notional_usd / self.entry_price) * self.fee_per_share
    }

    /// Computes terminal net realized PnL (`payout_usd - notional_usd - incurred_fee_usd()`).
    pub fn compute_settled_net_pnl_usd(&self, outcome_won: bool) -> f64 {
        let shares = if self.entry_price.is_finite() && self.entry_price > 0.0 {
            self.notional_usd / self.entry_price
        } else {
            0.0
        };
        let payout_usd = if outcome_won { shares } else { 0.0 };
        payout_usd - self.notional_usd - self.incurred_fee_usd()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CanceledQuoteEvent {
    pub quote_key: String,
    pub reason: String,
    pub canceled_utc_ms: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ShadowLedger {
    #[serde(default)]
    pub last_applied_frame_sha256: String,
    pub open_maker_quotes: BTreeMap<String, OpenMakerQuote>,
    pub filled_positions: Vec<FilledShadowPosition>,
    pub canceled_quotes: Vec<CanceledQuoteEvent>,
}

impl ShadowLedger {
    pub fn game_filled_usd(&self, poly_slug: &str) -> f64 {
        self.filled_positions
            .iter()
            .filter(|fp| fp.poly_slug == poly_slug)
            .map(|fp| fp.notional_usd)
            .sum()
    }

    pub fn quote_filled_usd(&self, quote_key: &str) -> f64 {
        self.filled_positions
            .iter()
            .filter(|fp| fp.quote_key == quote_key)
            .map(|fp| fp.notional_usd)
            .sum()
    }

    pub fn quote_open_usd(&self, poly_slug: &str, team: &str) -> f64 {
        let key = format!("{poly_slug}:{team}");
        self.open_maker_quotes
            .get(&key)
            .map_or(0.0, |q| q.notional_usd)
    }

    pub fn game_committed_excluding_key(&self, poly_slug: &str, excluded_quote_key: &str) -> f64 {
        let filled = self.game_filled_usd(poly_slug);
        let other_open: f64 = self
            .open_maker_quotes
            .iter()
            .filter(|(k, q)| q.poly_slug == poly_slug && k.as_str() != excluded_quote_key)
            .map(|(_, q)| q.notional_usd)
            .sum();
        filled + other_open
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScanFrame {
    pub spec_version: String,
    pub spec_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spec_params: Option<NbaCrossMarketSpec>,
    pub date_iso: String,
    pub captured_utc_ms: i64,
    pub prev_frame_sha256: String,
    pub games: Vec<GameScanReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acquisition_error: Option<String>,
    pub frame_sha256: String,
}

/// Updates the shadow Maker/Taker ledger deterministically against a new scan snapshot.
pub fn reconcile_shadow_ledger(
    ledger: &mut ShadowLedger,
    games: &[GameScanReport],
    spec: &NbaCrossMarketSpec,
    now_utc_ms: i64,
) {
    let active_quote_keys: BTreeSet<String> = games
        .iter()
        .flat_map(|g| {
            [
                format!("{}:{}", g.poly_slug, g.away_report.team),
                format!("{}:{}", g.poly_slug, g.home_report.team),
            ]
        })
        .collect();

    let vanished_keys: Vec<String> = ledger
        .open_maker_quotes
        .keys()
        .filter(|k| !active_quote_keys.contains(*k))
        .cloned()
        .collect();
    for quote_key in vanished_keys {
        ledger.open_maker_quotes.remove(&quote_key);
        ledger.canceled_quotes.push(CanceledQuoteEvent {
            quote_key,
            reason: "missing_from_active_scan".to_owned(),
            canceled_utc_ms: now_utc_ms,
        });
    }

    for g in games {
        let sides = [&g.away_report, &g.home_report];
        let mut consumed_ask_shares = [0.0_f64; 2];
        let mut skip_new_order = [false; 2];

        // Phase A: Process resting Maker cancellations and trade-through fills across both sides first.
        for (idx, side) in sides.iter().enumerate() {
            let quote_key = format!("{}:{}", g.poly_slug, side.team);

            if let Some(existing) = ledger.open_maker_quotes.get(&quote_key).cloned() {
                let has_valid_two_sided_book = matches!(
                    (side.poly_best_bid, side.poly_best_ask),
                    (Some(b), Some(a)) if a > b && b > 0.0 && a < 1.0
                );
                // 1. Hard fail-closed safety gates pull resting Maker quotes before any fill check.
                let hard_cancel_reason = if !g.rule_verdict.passed {
                    Some("rule_alignment_invalidated".to_owned())
                } else if g.poly_venue_settled || !g.poly_accepting_orders {
                    Some("polymarket_not_accepting_orders".to_owned())
                } else if g.clock_window != ClockSafetyWindow::PreGameSafe {
                    Some(format!("clock_transition:{}", g.clock_window.as_str()))
                } else if !g.injuries_verified {
                    Some("unverified_injury_feed".to_owned())
                } else if !has_valid_two_sided_book || side.fair_prob_l2.is_none() {
                    Some("invalid_or_crossed_polymarket_book".to_owned())
                } else if g
                    .volume_24h_usd
                    .is_none_or(|v| v < spec.min_game_volume_usd)
                {
                    Some("insufficient_or_missing_24h_volume".to_owned())
                } else if max_valid_live_anchor(side.kalshi_mid, side.sportsbook_prob).is_none() {
                    Some("no_live_real_money_anchor".to_owned())
                } else {
                    None
                };
                if let Some(reason) = hard_cancel_reason {
                    ledger.open_maker_quotes.remove(&quote_key);
                    ledger.canceled_quotes.push(CanceledQuoteEvent {
                        quote_key,
                        reason,
                        canceled_utc_ms: now_utc_ms,
                    });
                    skip_new_order[idx] = true;
                    continue;
                }

                // 2. Trade-through / ask touch fills only the verified share quantity priced <= bid.
                if let Some(best_ask) = side.poly_best_ask {
                    if best_ask <= existing.bid_price && existing.bid_price > 0.0 {
                        let fillable_shares: f64 = side
                            .poly_ask_levels
                            .iter()
                            .filter(|lvl| {
                                lvl.price.is_finite()
                                    && lvl.size_shares.is_finite()
                                    && lvl.price > 0.0
                                    && lvl.size_shares > 0.0
                                    && lvl.price <= existing.bid_price + 1e-9
                            })
                            .map(|lvl| lvl.size_shares)
                            .sum();
                        let fillable_usd = round2_floor(fillable_shares * existing.bid_price);
                        let fill_usd = round2_floor(existing.notional_usd.min(fillable_usd));
                        if fill_usd >= 0.01 {
                            consumed_ask_shares[idx] =
                                (fill_usd / existing.bid_price).min(fillable_shares);
                            ledger.filled_positions.push(FilledShadowPosition {
                                quote_key: quote_key.clone(),
                                poly_slug: existing.poly_slug.clone(),
                                team: existing.team.clone(),
                                token_id: existing.token_id.clone(),
                                fill_mode: "maker_zero_fee_bid".to_owned(),
                                entry_price: existing.bid_price,
                                fee_per_share: 0.0,
                                notional_usd: fill_usd,
                                fair_prob_l2: side
                                    .fair_prob_l2
                                    .unwrap_or(existing.fair_prob_at_quote),
                                filled_utc_ms: now_utc_ms,
                                realized_pnl_usd: None,
                            });
                            let current_resting_usd = round2(existing.notional_usd - fill_usd);
                            if current_resting_usd < 0.01 {
                                ledger.open_maker_quotes.remove(&quote_key);
                            } else if let Some(open_mut) =
                                ledger.open_maker_quotes.get_mut(&quote_key)
                            {
                                open_mut.notional_usd = current_resting_usd;
                                open_mut.updated_utc_ms = now_utc_ms;
                            }
                        }
                    }
                }

                // 3. Adverse anchor shift cancels any remaining resting Maker quote before toxic fill.
                if ledger.open_maker_quotes.contains_key(&quote_key) {
                    let fair_now = side.fair_prob_l2.unwrap_or(0.0);
                    if fair_now < existing.bid_price + 0.003 {
                        ledger.open_maker_quotes.remove(&quote_key);
                        ledger.canceled_quotes.push(CanceledQuoteEvent {
                            quote_key,
                            reason: format!(
                                "adverse_anchor_drop:fair={fair_now:.4}<bid={:.4}+0.003",
                                existing.bid_price
                            ),
                            canceled_utc_ms: now_utc_ms,
                        });
                        skip_new_order[idx] = true;
                    }
                }
            }
        }

        // Phase B: Allocate remaining unfilled per-game budget in descending net-edge priority,
        // allowing higher-priority active signals to preempt or downsize lower-priority resting Maker quotes.
        let ordered_indices = if active_net_edge(&g.away_report) >= active_net_edge(&g.home_report)
        {
            [0usize, 1usize]
        } else {
            [1usize, 0usize]
        };
        let mut remaining_unfilled_budget =
            round2_floor((g.max_per_game_usd - ledger.game_filled_usd(&g.poly_slug)).max(0.0));

        for idx in ordered_indices {
            if skip_new_order[idx] {
                continue;
            }
            let side = sides[idx];
            let quote_key = format!("{}:{}", g.poly_slug, side.team);
            let prior_side_filled = ledger.quote_filled_usd(&quote_key);

            match side.action {
                ExecutionAction::MakerZeroFeeBid => {
                    if let (Some(bid_quote), Some(fair_p)) =
                        (side.maker_bid_quote, side.fair_prob_l2)
                    {
                        let target_total_usd =
                            compute_fractional_kelly_usd(fair_p, bid_quote, spec);
                        let desired_open_usd = round2_floor(
                            (target_total_usd - prior_side_filled)
                                .max(0.0)
                                .min(remaining_unfilled_budget),
                        );
                        if desired_open_usd >= 10.0 {
                            let created_ms = ledger
                                .open_maker_quotes
                                .get(&quote_key)
                                .map_or(now_utc_ms, |q| q.created_utc_ms);
                            ledger.open_maker_quotes.insert(
                                quote_key.clone(),
                                OpenMakerQuote {
                                    quote_key,
                                    poly_slug: g.poly_slug.clone(),
                                    team: side.team.clone(),
                                    token_id: side.token_id.clone(),
                                    bid_price: bid_quote,
                                    notional_usd: desired_open_usd,
                                    fair_prob_at_quote: fair_p,
                                    created_utc_ms: created_ms,
                                    updated_utc_ms: now_utc_ms,
                                },
                            );
                            remaining_unfilled_budget = round2_floor(
                                (remaining_unfilled_budget - desired_open_usd).max(0.0),
                            );
                        } else if ledger.open_maker_quotes.remove(&quote_key).is_some() {
                            ledger.canceled_quotes.push(CanceledQuoteEvent {
                                quote_key,
                                reason: "budget_or_kelly_exhausted_after_fill".to_owned(),
                                canceled_utc_ms: now_utc_ms,
                            });
                        }
                    }
                }
                ExecutionAction::TakerShockSnipe => {
                    if let (Some(fair_p), Some(max_live_anchor)) = (
                        side.fair_prob_l2,
                        max_valid_live_anchor(side.kalshi_mid, side.sportsbook_prob),
                    ) {
                        let residual_book = build_residual_ask_book(
                            &side.token_id,
                            &side.poly_ask_levels,
                            consumed_ask_shares[idx],
                        );
                        if let Some(verified) = resolve_verified_taker_with_budget(
                            &residual_book,
                            TakerBudgetTarget {
                                fair_prob: fair_p,
                                prior_side_filled_usd: prior_side_filled,
                                budget_cap_usd: remaining_unfilled_budget,
                                max_live_anchor,
                            },
                            spec,
                        ) {
                            ledger.open_maker_quotes.remove(&quote_key);
                            ledger.filled_positions.push(FilledShadowPosition {
                                quote_key,
                                poly_slug: g.poly_slug.clone(),
                                team: side.team.clone(),
                                token_id: side.token_id.clone(),
                                fill_mode: "taker_shock_snipe".to_owned(),
                                entry_price: verified.vwap_ask,
                                fee_per_share: verified.v2_fee,
                                notional_usd: verified.notional_usd,
                                fair_prob_l2: fair_p,
                                filled_utc_ms: now_utc_ms,
                                realized_pnl_usd: None,
                            });
                            remaining_unfilled_budget = round2_floor(
                                (remaining_unfilled_budget - verified.notional_usd).max(0.0),
                            );
                        } else {
                            reconcile_surviving_resting_quote(
                                ledger,
                                &quote_key,
                                false,
                                &mut remaining_unfilled_budget,
                                now_utc_ms,
                            );
                        }
                    }
                }
                ExecutionAction::NoTrade => {
                    reconcile_surviving_resting_quote(
                        ledger,
                        &quote_key,
                        side.reason == "game_budget_exhausted",
                        &mut remaining_unfilled_budget,
                        now_utc_ms,
                    );
                }
            }
        }
    }
}

fn reconcile_surviving_resting_quote(
    ledger: &mut ShadowLedger,
    quote_key: &str,
    evicted_by_model_budget: bool,
    remaining_unfilled_budget: &mut f64,
    now_utc_ms: i64,
) {
    let Some(existing_notional) = ledger
        .open_maker_quotes
        .get(quote_key)
        .map(|q| q.notional_usd)
    else {
        return;
    };
    if evicted_by_model_budget {
        ledger.open_maker_quotes.remove(quote_key);
        ledger.canceled_quotes.push(CanceledQuoteEvent {
            quote_key: quote_key.to_owned(),
            reason: "preempted_by_game_budget".to_owned(),
            canceled_utc_ms: now_utc_ms,
        });
        return;
    }
    if existing_notional <= *remaining_unfilled_budget + 1e-9 {
        *remaining_unfilled_budget =
            round2_floor((*remaining_unfilled_budget - existing_notional).max(0.0));
    } else if *remaining_unfilled_budget >= 10.0 {
        let resized = *remaining_unfilled_budget;
        if let Some(open_mut) = ledger.open_maker_quotes.get_mut(quote_key) {
            open_mut.notional_usd = resized;
            open_mut.updated_utc_ms = now_utc_ms;
        }
        *remaining_unfilled_budget = 0.0;
    } else {
        ledger.open_maker_quotes.remove(quote_key);
        ledger.canceled_quotes.push(CanceledQuoteEvent {
            quote_key: quote_key.to_owned(),
            reason: "preempted_by_game_budget".to_owned(),
            canceled_utc_ms: now_utc_ms,
        });
    }
}

fn build_residual_ask_book(
    token_id: &str,
    ask_levels: &[BookLevel],
    consumed_shares: f64,
) -> OutcomeOrderBook {
    let mut rem_to_deduct = consumed_shares.max(0.0);
    let mut residual_asks = Vec::with_capacity(ask_levels.len());
    for lvl in ask_levels {
        if !lvl.price.is_finite()
            || !lvl.size_shares.is_finite()
            || lvl.price <= 0.0
            || lvl.size_shares <= 0.0
        {
            continue;
        }
        if rem_to_deduct > 0.0 {
            let take = rem_to_deduct.min(lvl.size_shares);
            rem_to_deduct -= take;
            let left = lvl.size_shares - take;
            if left > 1e-6 {
                residual_asks.push(BookLevel {
                    price: lvl.price,
                    size_shares: left,
                });
            }
        } else {
            residual_asks.push(lvl.clone());
        }
    }
    OutcomeOrderBook::from_unsorted_levels(token_id, Vec::new(), residual_asks)
}

/// Exclusive OS file-descriptor lock enforcing single-writer ownership over `state_dir`.
#[derive(Debug)]
pub struct StateDirWriterLock {
    state_dir: PathBuf,
    _file: fs::File,
}

impl StateDirWriterLock {
    pub fn try_acquire(state_dir: &Path) -> Result<Self> {
        ensure_real_directory(state_dir)
            .with_context(|| format!("failed validating state_dir {}", state_dir.display()))?;
        let lock_path = state_dir.join(".writer.lock");
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .with_context(|| format!("failed opening state_dir lock {}", lock_path.display()))?;
        fs4::FileExt::try_lock(&file).map_err(|err| {
            anyhow::anyhow!(
                "refusing concurrent writer on state_dir {}: exclusive lock busy ({err})",
                state_dir.display()
            )
        })?;
        Ok(Self {
            state_dir: state_dir.to_path_buf(),
            _file: file,
        })
    }

    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }
}

impl Drop for StateDirWriterLock {
    fn drop(&mut self) {
        // Explicitly issue LOCK_UN before closing `_file` so concurrent child-process `fork()`
        // calls in sibling threads cannot keep the kernel `flock` alive via inherited open file descriptions.
        let _ = fs4::FileExt::unlock(&self._file);
    }
}

pub fn load_shadow_ledger(state_dir: &Path) -> Result<ShadowLedger> {
    let path = state_dir.join("shadow_ledger.json");
    if !path.exists() {
        return Ok(ShadowLedger::default());
    }
    let bytes = fs::read(&path)
        .with_context(|| format!("failed reading shadow ledger {}", path.display()))?;
    serde_json::from_slice(&bytes)
        .with_context(|| format!("invalid shadow ledger JSON {}", path.display()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileIdentityStamp {
    len: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(unix)]
    mtime: i64,
    #[cfg(unix)]
    mtime_nsec: i64,
    #[cfg(unix)]
    ctime: i64,
    #[cfg(unix)]
    ctime_nsec: i64,
}

impl FileIdentityStamp {
    fn capture(path: &Path) -> Option<Self> {
        let meta = fs::metadata(path).ok()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Some(Self {
                len: meta.len(),
                modified: meta.modified().ok(),
                dev: meta.dev(),
                ino: meta.ino(),
                mtime: meta.mtime(),
                mtime_nsec: meta.mtime_nsec(),
                ctime: meta.ctime(),
                ctime_nsec: meta.ctime_nsec(),
            })
        }
        #[cfg(not(unix))]
        {
            Some(Self {
                len: meta.len(),
                modified: meta.modified().ok(),
            })
        }
    }
}

/// Raw bytes only. Frame hashes still use the canonical JSON verifier.
/// ring can select AVX on Intel CPUs that lack SHA extensions.
#[derive(Clone)]
pub(super) struct RawFileSha256 {
    context: digest::Context,
    digest: digest::Digest,
}

impl std::fmt::Debug for RawFileSha256 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.digest.fmt(f)
    }
}

impl RawFileSha256 {
    pub(super) fn read(path: &Path) -> Result<Option<(u64, Self)>> {
        if !path.exists() {
            return Ok(None);
        }
        let mut file = fs::File::open(path)?;
        let mut context = digest::Context::new(&digest::SHA256);
        let mut buf = [0u8; 65_536];
        let mut total = 0u64;
        loop {
            let n = file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            context.update(&buf[..n]);
            total += n as u64;
        }
        let digest = context.clone().finish();
        Ok(Some((total, Self { context, digest })))
    }

    pub(super) fn extend(&mut self, bytes: &[u8]) {
        self.context.update(bytes);
        self.digest = self.context.clone().finish();
    }

    pub(super) fn matches(&self, path: &Path, expected_len: u64) -> bool {
        matches!(
            Self::read(path),
            Ok(Some((len, actual)))
                if len == expected_len && actual.digest.as_ref() == self.digest.as_ref()
        )
    }
}

/// In-process verified watermark for `snapshots.jsonl` held by a single long-running daemon
/// owning `StateDirWriterLock`. Records both OS file identity/version (`dev`, `ino`, `len`,
/// `mtime`, `ctime`) and a cryptographic raw-byte SHA-256 digest of the verified file so steady-state
/// reads/appends skip O(N) JSON+JCS parsing while still detecting any historical-frame mutation
/// (including equal-length in-place overwrites) and falling back to full line-1 RFC-8785 verification.
#[derive(Debug, Clone, Default)]
pub struct VerifiedLedgerWatermark {
    file_identity: Option<FileIdentityStamp>,
    file_raw_sha256: Option<RawFileSha256>,
    frame_count: usize,
    tail_frame_sha256: String,
}

impl VerifiedLedgerWatermark {
    fn clear(&mut self) {
        self.file_identity = None;
        self.file_raw_sha256 = None;
        self.frame_count = 0;
        self.tail_frame_sha256.clear();
    }

    fn record_from_disk(&mut self, path: &Path, frame_count: usize, tail_frame_sha256: String) {
        if frame_count == 0 || tail_frame_sha256.is_empty() {
            self.clear();
            return;
        }
        let Some(identity) = FileIdentityStamp::capture(path) else {
            self.clear();
            return;
        };
        let Ok(Some((len, digest))) = RawFileSha256::read(path) else {
            self.clear();
            return;
        };
        if len != identity.len {
            self.clear();
            return;
        }
        self.file_identity = Some(identity);
        self.file_raw_sha256 = Some(digest);
        self.frame_count = frame_count;
        self.tail_frame_sha256 = tail_frame_sha256;
    }

    fn advance_after_append(
        &mut self,
        path: &Path,
        appended_bytes: &[u8],
        new_count: usize,
        new_tail_sha256: String,
    ) {
        if let Some(digest) = &mut self.file_raw_sha256 {
            digest.extend(appended_bytes);
            if let Some(identity) = FileIdentityStamp::capture(path) {
                self.file_identity = Some(identity);
                self.frame_count = new_count;
                self.tail_frame_sha256 = new_tail_sha256;
                return;
            }
        }
        self.record_from_disk(path, new_count, new_tail_sha256);
    }
}

fn verify_snapshots_watermark(
    snapshots_path: &Path,
    ledger: &ShadowLedger,
    watermark: &VerifiedLedgerWatermark,
) -> bool {
    if watermark.frame_count == 0
        || watermark.tail_frame_sha256.is_empty()
        || ledger.last_applied_frame_sha256 != watermark.tail_frame_sha256
    {
        return false;
    }
    let (Some(expected_id), Some(expected_raw_sha)) =
        (&watermark.file_identity, &watermark.file_raw_sha256)
    else {
        return false;
    };
    let Some(current_id) = FileIdentityStamp::capture(snapshots_path) else {
        return false;
    };
    if &current_id != expected_id || current_id.len == 0 {
        return false;
    }
    expected_raw_sha.matches(snapshots_path, expected_id.len)
}

/// Loads `shadow_ledger.json` and replays any persisted `snapshots.jsonl` frames not yet recorded
/// in `last_applied_frame_sha256` under an already-held exclusive `StateDirWriterLock`.
pub fn load_replayed_shadow_ledger_locked(
    lock: &StateDirWriterLock,
    spec: &NbaCrossMarketSpec,
) -> Result<ShadowLedger> {
    load_replayed_shadow_ledger_locked_inner(lock, spec, None)
}

/// Daemon fast-path variant of `load_replayed_shadow_ledger_locked` that verifies OS file identity
/// and whole-file raw SHA-256 against the in-process `VerifiedLedgerWatermark` to skip O(N) JSON
/// parsing, falling back to full line-1 RFC-8785 verification on startup or any byte/metadata drift.
pub fn load_replayed_shadow_ledger_locked_cached(
    lock: &StateDirWriterLock,
    spec: &NbaCrossMarketSpec,
    watermark: &mut VerifiedLedgerWatermark,
) -> Result<ShadowLedger> {
    load_replayed_shadow_ledger_locked_inner(lock, spec, Some(watermark))
}

fn load_replayed_shadow_ledger_locked_inner(
    lock: &StateDirWriterLock,
    spec: &NbaCrossMarketSpec,
    watermark: Option<&mut VerifiedLedgerWatermark>,
) -> Result<ShadowLedger> {
    let state_dir = lock.state_dir();
    let mut ledger = load_shadow_ledger(state_dir)?;
    let snapshots_path = state_dir.join("snapshots.jsonl");
    if let Some(wm) = watermark.as_deref() {
        if verify_snapshots_watermark(&snapshots_path, &ledger, wm) {
            return Ok(ledger);
        }
    }
    let existing_frames = recover_and_read_verified_frames(&snapshots_path, &ledger)?;
    replay_unapplied_frames(&mut ledger, &existing_frames, spec)?;
    if let Some(wm) = watermark {
        let tail_sha = existing_frames
            .last()
            .map(|f| f.frame_sha256.clone())
            .unwrap_or_default();
        wm.record_from_disk(&snapshots_path, existing_frames.len(), tail_sha);
    }
    Ok(ledger)
}

/// Convenience wrapper acquiring a temporary exclusive `StateDirWriterLock` before reading/replaying.
pub fn load_replayed_shadow_ledger(
    state_dir: &Path,
    spec: &NbaCrossMarketSpec,
) -> Result<ShadowLedger> {
    let lock = StateDirWriterLock::try_acquire(state_dir)?;
    load_replayed_shadow_ledger_locked(&lock, spec)
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn round2_floor(v: f64) -> f64 {
    ((v * 100.0) + 1e-9).floor() / 100.0
}

/// Appends a JCS SHA-256 hash-chained `ScanFrame` under an already-held exclusive `StateDirWriterLock`.
pub fn persist_scan_frame_and_ledger_locked(
    lock: &StateDirWriterLock,
    date_iso: &str,
    spec: &NbaCrossMarketSpec,
    games: Vec<GameScanReport>,
    now_utc_ms: i64,
) -> Result<(ScanFrame, ShadowLedger, usize)> {
    persist_frame_internal(lock, date_iso, spec, games, None, now_utc_ms, None)
}

/// Daemon fast-path variant of `persist_scan_frame_and_ledger_locked` using an O(1) tail-verified
/// `VerifiedLedgerWatermark`, automatically falling back to full line-1 verification on any drift.
pub fn persist_scan_frame_and_ledger_locked_cached(
    lock: &StateDirWriterLock,
    date_iso: &str,
    spec: &NbaCrossMarketSpec,
    games: Vec<GameScanReport>,
    now_utc_ms: i64,
    watermark: &mut VerifiedLedgerWatermark,
) -> Result<(ScanFrame, ShadowLedger, usize)> {
    persist_frame_internal(
        lock,
        date_iso,
        spec,
        games,
        None,
        now_utc_ms,
        Some(watermark),
    )
}

/// Acquires an exclusive `StateDirWriterLock`, appends a JCS SHA-256 hash-chained `ScanFrame` to
/// `snapshots.jsonl`, replays any unapplied frames, and atomically updates `shadow_ledger.json`.
pub fn persist_scan_frame_and_ledger(
    state_dir: &Path,
    date_iso: &str,
    spec: &NbaCrossMarketSpec,
    games: Vec<GameScanReport>,
    now_utc_ms: i64,
) -> Result<(ScanFrame, ShadowLedger, usize)> {
    let lock = StateDirWriterLock::try_acquire(state_dir)?;
    persist_scan_frame_and_ledger_locked(&lock, date_iso, spec, games, now_utc_ms)
}

/// Appends a fail-closed acquisition-error frame under an already-held exclusive `StateDirWriterLock`.
pub fn persist_acquisition_failure_cancel_locked(
    lock: &StateDirWriterLock,
    date_iso: &str,
    spec: &NbaCrossMarketSpec,
    error_summary: &str,
    now_utc_ms: i64,
) -> Result<usize> {
    let summary: String = error_summary.chars().take(240).collect();
    let (_frame, ledger, _count) = persist_frame_internal(
        lock,
        date_iso,
        spec,
        Vec::new(),
        Some(summary),
        now_utc_ms,
        None,
    )?;
    Ok(ledger.canceled_quotes.len())
}

/// Daemon fast-path variant of `persist_acquisition_failure_cancel_locked`.
pub fn persist_acquisition_failure_cancel_locked_cached(
    lock: &StateDirWriterLock,
    date_iso: &str,
    spec: &NbaCrossMarketSpec,
    error_summary: &str,
    now_utc_ms: i64,
    watermark: &mut VerifiedLedgerWatermark,
) -> Result<usize> {
    let summary: String = error_summary.chars().take(240).collect();
    let (_frame, ledger, _count) = persist_frame_internal(
        lock,
        date_iso,
        spec,
        Vec::new(),
        Some(summary),
        now_utc_ms,
        Some(watermark),
    )?;
    Ok(ledger.canceled_quotes.len())
}

/// Acquires an exclusive `StateDirWriterLock`, appends a fail-closed acquisition-error frame to
/// `snapshots.jsonl`, and cancels all resting `open_maker_quotes` in `shadow_ledger.json`.
pub fn persist_acquisition_failure_cancel(
    state_dir: &Path,
    date_iso: &str,
    spec: &NbaCrossMarketSpec,
    error_summary: &str,
    now_utc_ms: i64,
) -> Result<usize> {
    let lock = StateDirWriterLock::try_acquire(state_dir)?;
    persist_acquisition_failure_cancel_locked(&lock, date_iso, spec, error_summary, now_utc_ms)
}

fn persist_frame_internal(
    lock: &StateDirWriterLock,
    date_iso: &str,
    spec: &NbaCrossMarketSpec,
    games: Vec<GameScanReport>,
    acquisition_error: Option<String>,
    now_utc_ms: i64,
    mut watermark: Option<&mut VerifiedLedgerWatermark>,
) -> Result<(ScanFrame, ShadowLedger, usize)> {
    let state_dir = lock.state_dir();
    let mut ledger = load_shadow_ledger(state_dir)?;
    let snapshots_path = state_dir.join("snapshots.jsonl");
    let (prior_count, prev_frame_sha256) = if let Some(wm) = watermark.as_deref_mut() {
        if verify_snapshots_watermark(&snapshots_path, &ledger, wm) {
            (wm.frame_count, wm.tail_frame_sha256.clone())
        } else {
            let existing_frames = recover_and_read_verified_frames(&snapshots_path, &ledger)?;
            let count = existing_frames.len();
            let prev = existing_frames
                .last()
                .map_or_else(|| "0".repeat(64), |f| f.frame_sha256.clone());
            replay_unapplied_frames(&mut ledger, &existing_frames, spec)?;
            if count > 0 {
                wm.record_from_disk(&snapshots_path, count, prev.clone());
            } else {
                wm.clear();
            }
            (count, prev)
        }
    } else {
        let existing_frames = recover_and_read_verified_frames(&snapshots_path, &ledger)?;
        let count = existing_frames.len();
        let prev = existing_frames
            .last()
            .map_or_else(|| "0".repeat(64), |f| f.frame_sha256.clone());
        replay_unapplied_frames(&mut ledger, &existing_frames, spec)?;
        (count, prev)
    };

    let spec_sha256 = spec.sha256()?;
    let mut body_val = json!({
        "captured_utc_ms": now_utc_ms,
        "date_iso": date_iso,
        "games": games,
        "prev_frame_sha256": prev_frame_sha256,
        "spec_params": spec,
        "spec_sha256": spec_sha256,
        "spec_version": spec.spec_version,
    });
    if let Some(ref err_msg) = acquisition_error {
        if let Some(obj) = body_val.as_object_mut() {
            obj.insert("acquisition_error".to_owned(), json!(err_msg));
        }
    }
    let frame_sha256 = sha256_jcs_value(&body_val);

    let frame = ScanFrame {
        spec_version: spec.spec_version.clone(),
        spec_sha256,
        spec_params: Some(spec.clone()),
        date_iso: date_iso.to_owned(),
        captured_utc_ms: now_utc_ms,
        prev_frame_sha256,
        games,
        acquisition_error,
        frame_sha256,
    };

    let frame_val = serde_json::to_value(&frame)?;
    let line = format!("{}\n", canonical_jcs_string(&frame_val));
    let mut file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&snapshots_path)
        .with_context(|| format!("failed opening {}", snapshots_path.display()))?;
    let committed_offset = file.metadata()?.len();
    file.seek(SeekFrom::End(0))?;
    if let Err(err) = file
        .write_all(line.as_bytes())
        .and_then(|()| file.sync_data())
    {
        let _ = file.set_len(committed_offset);
        let _ = file.sync_data();
        return Err(err)
            .with_context(|| format!("failed committing frame to {}", snapshots_path.display()));
    }

    apply_persisted_frame_to_ledger(&mut ledger, &frame, spec);

    let ledger_path = state_dir.join("shadow_ledger.json");
    write_json_atomic(&ledger_path, &ledger, WritePolicy::default())
        .with_context(|| format!("failed atomic write to {}", ledger_path.display()))?;

    let new_count = prior_count + 1;
    if let Some(wm) = watermark {
        wm.advance_after_append(
            &snapshots_path,
            line.as_bytes(),
            new_count,
            frame.frame_sha256.clone(),
        );
    }

    Ok((frame, ledger, new_count))
}

fn apply_persisted_frame_to_ledger(
    ledger: &mut ShadowLedger,
    frame: &ScanFrame,
    spec: &NbaCrossMarketSpec,
) {
    if frame.acquisition_error.is_some() {
        let open_keys: Vec<String> = ledger.open_maker_quotes.keys().cloned().collect();
        for quote_key in open_keys {
            ledger.open_maker_quotes.remove(&quote_key);
            ledger.canceled_quotes.push(CanceledQuoteEvent {
                quote_key,
                reason: "acquisition_failure_cancel_all".to_owned(),
                canceled_utc_ms: frame.captured_utc_ms,
            });
        }
    } else {
        reconcile_shadow_ledger(ledger, &frame.games, spec, frame.captured_utc_ms);
    }
    ledger.last_applied_frame_sha256 = frame.frame_sha256.clone();
}

fn replay_unapplied_frames(
    ledger: &mut ShadowLedger,
    existing_frames: &[ScanFrame],
    current_spec: &NbaCrossMarketSpec,
) -> Result<()> {
    let genesis = "0".repeat(64);
    let replay_start_idx = if ledger.last_applied_frame_sha256.is_empty()
        || ledger.last_applied_frame_sha256 == genesis
    {
        if !ledger.open_maker_quotes.is_empty()
            || !ledger.filled_positions.is_empty()
            || !ledger.canceled_quotes.is_empty()
        {
            bail!(
                "shadow_ledger.json is non-empty without last_applied_frame_sha256 while snapshots.jsonl has {} frames",
                existing_frames.len()
            );
        }
        0
    } else {
        let pos = existing_frames
            .iter()
            .position(|f| f.frame_sha256 == ledger.last_applied_frame_sha256)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "shadow_ledger.json last_applied_frame_sha256 {} not found in snapshots.jsonl",
                    ledger.last_applied_frame_sha256
                )
            })?;
        pos + 1
    };

    let current_spec_sha = current_spec.sha256()?;
    for unapplied in &existing_frames[replay_start_idx..] {
        if let Some(ref frame_spec) = unapplied.spec_params {
            frame_spec.validate().with_context(|| {
                format!(
                    "invalid embedded spec_params in ScanFrame {}",
                    unapplied.frame_sha256
                )
            })?;
            let embedded_sha = frame_spec.sha256()?;
            if embedded_sha != unapplied.spec_sha256 {
                bail!(
                    "ScanFrame {} embedded spec_params SHA-256 mismatch: frame spec_sha256={}, computed={}",
                    unapplied.frame_sha256,
                    unapplied.spec_sha256,
                    embedded_sha
                );
            }
            apply_persisted_frame_to_ledger(ledger, unapplied, frame_spec);
        } else {
            if unapplied.spec_sha256 != current_spec_sha {
                bail!(
                    "refusing to replay unapplied ScanFrame {} without embedded spec_params: frame spec_sha256={} != current spec_sha256={}",
                    unapplied.frame_sha256,
                    unapplied.spec_sha256,
                    current_spec_sha
                );
            }
            apply_persisted_frame_to_ledger(ledger, unapplied, current_spec);
        }
    }
    Ok(())
}

/// Reads and verifies all `\n`-committed `ScanFrame` records in `snapshots.jsonl`.
/// Each single-line JCS frame uses its trailing `\n` (`0x0A`) as the atomic commit marker:
/// any `\n`-terminated line with corrupt JSON, broken `prev_frame_sha256`, or mismatched
/// `frame_sha256` fails closed immediately, whereas an unterminated trailing byte fragment at EOF
/// (left by `ENOSPC` / `SIGKILL` mid-append before `\n`) is rolled back to `committed_bytes` after
/// verifying `last_applied_frame_sha256` is intact within the committed prefix.
fn recover_and_read_verified_frames(
    snapshots_path: &Path,
    ledger: &ShadowLedger,
) -> Result<Vec<ScanFrame>> {
    if !snapshots_path.exists() {
        return Ok(Vec::new());
    }
    let f = fs::File::open(snapshots_path)?;
    let mut reader = BufReader::new(f);
    let mut expected_prev = "0".repeat(64);
    let mut frames = Vec::new();
    let mut committed_bytes: u64 = 0;
    let mut has_uncommitted_tail = false;
    let mut raw_line = Vec::new();

    loop {
        raw_line.clear();
        let n = reader.read_until(b'\n', &mut raw_line)?;
        if n == 0 {
            break;
        }
        if !raw_line.ends_with(b"\n") {
            has_uncommitted_tail = true;
            break;
        }
        committed_bytes += n as u64;
        let line_str = std::str::from_utf8(&raw_line)
            .with_context(|| format!("invalid UTF-8 at committed frame {}", frames.len() + 1))?;
        let trimmed = line_str.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut val: Value = serde_json::from_str(trimmed).with_context(|| {
            format!(
                "corrupt committed JSON line at frame {} in snapshots.jsonl",
                frames.len() + 1
            )
        })?;
        let recorded_prev = val
            .get("prev_frame_sha256")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if recorded_prev != expected_prev {
            bail!(
                "snapshots.jsonl hash-chain broken at frame {}: expected prev {}, got {}",
                frames.len() + 1,
                expected_prev,
                recorded_prev
            );
        }
        let recorded_sha = val
            .get("frame_sha256")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let parsed_frame: ScanFrame = serde_json::from_value(val.clone())
            .with_context(|| format!("invalid ScanFrame schema at frame {}", frames.len() + 1))?;
        if let Some(obj) = val.as_object_mut() {
            obj.remove("frame_sha256");
        }
        let actual_sha = sha256_jcs_value(&val);
        if actual_sha != recorded_sha {
            bail!(
                "snapshots.jsonl frame {} SHA-256 mismatch: expected {}, got {}",
                frames.len() + 1,
                recorded_sha,
                actual_sha
            );
        }
        expected_prev = recorded_sha;
        frames.push(parsed_frame);
    }
    drop(reader);

    if has_uncommitted_tail {
        let genesis = "0".repeat(64);
        let last_sha = ledger.last_applied_frame_sha256.as_str();
        if last_sha.is_empty() || last_sha == genesis {
            if !ledger.open_maker_quotes.is_empty()
                || !ledger.filled_positions.is_empty()
                || !ledger.canceled_quotes.is_empty()
            {
                bail!(
                    "refusing torn-tail rollback on {}: shadow_ledger.json is non-empty without last_applied_frame_sha256",
                    snapshots_path.display()
                );
            }
        } else if !frames.iter().any(|frame| frame.frame_sha256 == last_sha) {
            bail!(
                "refusing torn-tail rollback on {}: ledger last_applied_frame_sha256 {} not present in {} committed frames",
                snapshots_path.display(),
                last_sha,
                frames.len()
            );
        }
        let repair_file = OpenOptions::new()
            .write(true)
            .open(snapshots_path)
            .with_context(|| {
                format!(
                    "failed opening {} for torn-tail rollback",
                    snapshots_path.display()
                )
            })?;
        repair_file.set_len(committed_bytes)?;
        repair_file.sync_data()?;
    }
    Ok(frames)
}

#[cfg(test)]
mod raw_file_tests {
    use super::*;
    use sha2::{Digest, Sha256};

    #[test]
    fn raw_sha256_matches_known_vector_and_repeated_cross_block_appends() -> Result<()> {
        let mut file = tempfile::NamedTempFile::new()?;
        file.write_all(b"abc")?;
        let (len, mut proof) = RawFileSha256::read(file.path())?.unwrap();
        assert_eq!(len, 3);
        assert_eq!(
            hex::encode(proof.digest.as_ref()),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let mut expected = Sha256::new();
        expected.update(b"abc");
        for bytes in [&[0x80; 61][..], &[0xff; 65_537], b"\r\n"] {
            file.write_all(bytes)?;
            proof.extend(bytes);
            expected.update(bytes);
            assert_eq!(proof.digest.as_ref(), &expected.clone().finalize()[..]);
            let len = file.as_file().metadata()?.len();
            assert!(proof.matches(file.path(), len));
            assert!(!proof.matches(file.path(), len + 1));
        }
        Ok(())
    }

    #[test]
    fn snapshot_digest_rejects_same_length_overwrite_even_when_identity_matches() -> Result<()> {
        let mut file = tempfile::NamedTempFile::new()?;
        file.write_all(b"first\n")?;
        let mut watermark = VerifiedLedgerWatermark::default();
        watermark.record_from_disk(file.path(), 1, "first".into());
        file.write_all(b"last\n")?;
        watermark.advance_after_append(file.path(), b"last\n", 2, "last".into());
        let ledger = ShadowLedger {
            last_applied_frame_sha256: "last".into(),
            ..Default::default()
        };
        assert!(verify_snapshots_watermark(file.path(), &ledger, &watermark));
        file.rewind()?;
        file.write_all(b"other")?;
        // Simulate an unchanged metadata stamp to exercise the digest guard alone.
        watermark.file_identity = FileIdentityStamp::capture(file.path());
        assert!(!verify_snapshots_watermark(
            file.path(),
            &ledger,
            &watermark
        ));
        Ok(())
    }
}
