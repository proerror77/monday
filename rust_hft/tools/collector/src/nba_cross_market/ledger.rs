//! Hash-chained append-only `snapshots.jsonl` and atomic `shadow_ledger.json` persistence
//! for passive zero-fee Maker quote lifecycle, toxic-flow cancellation, and simulated fills.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;

use anyhow::{bail, Context, Result};
use hft_fs_safety::{write_json_atomic, WritePolicy};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::model::GameScanReport;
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
    pub realized_pnl_usd: Option<f64>,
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScanFrame {
    pub spec_version: String,
    pub spec_sha256: String,
    pub date_iso: String,
    pub captured_utc_ms: i64,
    pub prev_frame_sha256: String,
    pub games: Vec<GameScanReport>,
    pub frame_sha256: String,
}

/// Updates the shadow Maker/Taker ledger deterministically against a new scan snapshot.
pub fn reconcile_shadow_ledger(
    ledger: &mut ShadowLedger,
    games: &[GameScanReport],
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
        for side in [&g.away_report, &g.home_report] {
            let quote_key = format!("{}:{}", g.poly_slug, side.team);

            if let Some(existing) = ledger.open_maker_quotes.get(&quote_key).cloned() {
                // 1. Pre-tipoff freeze or in-play transition pulls resting Maker quotes immediately.
                if g.clock_window != ClockSafetyWindow::PreGameSafe {
                    ledger.open_maker_quotes.remove(&quote_key);
                    ledger.canceled_quotes.push(CanceledQuoteEvent {
                        quote_key,
                        reason: format!("clock_transition:{}", g.clock_window.as_str()),
                        canceled_utc_ms: now_utc_ms,
                    });
                    continue;
                }

                // 2. Trade-through / ask touch fills the resting Maker bid at 0% fee.
                if let Some(best_ask) = side.poly_best_ask {
                    if best_ask <= existing.bid_price {
                        ledger.open_maker_quotes.remove(&quote_key);
                        ledger.filled_positions.push(FilledShadowPosition {
                            quote_key,
                            poly_slug: existing.poly_slug,
                            team: existing.team,
                            token_id: existing.token_id,
                            fill_mode: "maker_zero_fee_bid".to_owned(),
                            entry_price: existing.bid_price,
                            fee_per_share: 0.0,
                            notional_usd: existing.notional_usd,
                            fair_prob_l2: side.fair_prob_l2.unwrap_or(existing.fair_prob_at_quote),
                            filled_utc_ms: now_utc_ms,
                            realized_pnl_usd: None,
                        });
                        continue;
                    }
                }

                // 3. Adverse anchor shift cancels resting Maker quote before toxic fill.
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
                    continue;
                }
            }

            // 4. Record new or updated cost-matched Shadow signals.
            match side.action {
                ExecutionAction::MakerZeroFeeBid => {
                    if let (Some(bid_quote), Some(fair_p)) =
                        (side.maker_bid_quote, side.fair_prob_l2)
                    {
                        let already_filled = ledger
                            .filled_positions
                            .iter()
                            .any(|fp| fp.quote_key == quote_key);
                        if !already_filled {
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
                                    notional_usd: side.recommended_usd,
                                    fair_prob_at_quote: fair_p,
                                    created_utc_ms: created_ms,
                                    updated_utc_ms: now_utc_ms,
                                },
                            );
                        }
                    }
                }
                ExecutionAction::TakerShockSnipe => {
                    let already_filled = ledger
                        .filled_positions
                        .iter()
                        .any(|fp| fp.quote_key == quote_key);
                    if !already_filled {
                        if let (Some(ask_vwap), Some(v2_fee), Some(fair_p)) =
                            (side.taker_vwap_ask, side.taker_v2_fee, side.fair_prob_l2)
                        {
                            ledger.open_maker_quotes.remove(&quote_key);
                            ledger.filled_positions.push(FilledShadowPosition {
                                quote_key,
                                poly_slug: g.poly_slug.clone(),
                                team: side.team.clone(),
                                token_id: side.token_id.clone(),
                                fill_mode: "taker_shock_snipe".to_owned(),
                                entry_price: ask_vwap,
                                fee_per_share: v2_fee,
                                notional_usd: side.recommended_usd,
                                fair_prob_l2: fair_p,
                                filled_utc_ms: now_utc_ms,
                                realized_pnl_usd: None,
                            });
                        }
                    }
                }
                ExecutionAction::NoTrade => {}
            }
        }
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

/// Appends a JCS SHA-256 hash-chained `ScanFrame` to `snapshots.jsonl`, replays any
/// crash-interrupted persisted frames missing from `shadow_ledger.json`, and atomically updates the ledger.
pub fn persist_scan_frame_and_ledger(
    state_dir: &Path,
    date_iso: &str,
    spec: &NbaCrossMarketSpec,
    games: Vec<GameScanReport>,
    now_utc_ms: i64,
) -> Result<(ScanFrame, ShadowLedger, usize)> {
    fs::create_dir_all(state_dir)
        .with_context(|| format!("failed creating state_dir {}", state_dir.display()))?;

    let snapshots_path = state_dir.join("snapshots.jsonl");
    let existing_frames = read_verified_frames(&snapshots_path)?;
    let prior_count = existing_frames.len();
    let prev_frame_sha256 = existing_frames
        .last()
        .map_or_else(|| "0".repeat(64), |f| f.frame_sha256.clone());

    let mut ledger = load_shadow_ledger(state_dir)?;
    replay_unapplied_frames(&mut ledger, &existing_frames)?;

    let spec_sha256 = spec.sha256()?;
    let body_val = json!({
        "captured_utc_ms": now_utc_ms,
        "date_iso": date_iso,
        "games": games,
        "prev_frame_sha256": prev_frame_sha256,
        "spec_sha256": spec_sha256,
        "spec_version": spec.spec_version,
    });
    let frame_sha256 = sha256_jcs_value(&body_val);

    let frame = ScanFrame {
        spec_version: spec.spec_version.clone(),
        spec_sha256,
        date_iso: date_iso.to_owned(),
        captured_utc_ms: now_utc_ms,
        prev_frame_sha256,
        games,
        frame_sha256,
    };

    let frame_val = serde_json::to_value(&frame)?;
    let line = format!("{}\n", canonical_jcs_string(&frame_val));
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&snapshots_path)
        .with_context(|| format!("failed opening {}", snapshots_path.display()))?;
    file.write_all(line.as_bytes())?;
    file.sync_data()?;

    reconcile_shadow_ledger(&mut ledger, &frame.games, frame.captured_utc_ms);
    ledger.last_applied_frame_sha256 = frame.frame_sha256.clone();

    let ledger_path = state_dir.join("shadow_ledger.json");
    write_json_atomic(&ledger_path, &ledger, WritePolicy::default())
        .with_context(|| format!("failed atomic write to {}", ledger_path.display()))?;

    Ok((frame, ledger, prior_count + 1))
}

fn replay_unapplied_frames(ledger: &mut ShadowLedger, existing_frames: &[ScanFrame]) -> Result<()> {
    if existing_frames.is_empty() {
        return Ok(());
    }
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

    for unapplied in &existing_frames[replay_start_idx..] {
        reconcile_shadow_ledger(ledger, &unapplied.games, unapplied.captured_utc_ms);
        ledger.last_applied_frame_sha256 = unapplied.frame_sha256.clone();
    }
    Ok(())
}

fn read_verified_frames(snapshots_path: &Path) -> Result<Vec<ScanFrame>> {
    if !snapshots_path.exists() {
        return Ok(Vec::new());
    }
    let f = fs::File::open(snapshots_path)?;
    let reader = BufReader::new(f);
    let mut expected_prev = "0".repeat(64);
    let mut frames = Vec::new();
    for line_res in reader.lines() {
        let line = line_res?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut val: Value =
            serde_json::from_str(trimmed).context("corrupt JSON line in snapshots.jsonl")?;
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
    Ok(frames)
}
