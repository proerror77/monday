//! Sub-Second Dual-Venue Pre-Game NBA Shock Detector, Live L2 Depth Recorder,
//! and Post-Shock Markout Engine (`SHADOW_ONLY_ZERO_REAL_MONEY`).
//!
//! Combines:
//! 1. Live Polymarket CLOB Market WebSocket (`adapter_polymarket_data::PolymarketMarketStream`)
//!    maintaining millisecond-fresh top-20 L2 orderbooks per active NBA game token.
//! 2. Batched high-frequency Kalshi `KXNBAGAME` public ticker polling (1 single GET per cycle
//!    covering all open NBA matchups) with rolling 30s shock detection.
//! 3. Live Breaking NBA Injury & Starting Lineup Stream (`breaking_injury_stream`) priced
//!    against the RFC-8785 JCS SHA-256-verified Cross-Season Ridge RAPM player table.
//! 4. Automatic `+5s / +15s / +30s / +60s / +180s` post-event markout capture into an
//!    RFC-8785 JCS SHA-256 hash-chained `shock_events.jsonl` plus atomic `shock_watcher_status.json`.

use std::collections::{HashMap, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use adapter_polymarket_data::{
    MarketEvent, MarketStream, PolymarketBook, PolymarketMarketStream, Symbol,
};
use anyhow::{bail, Context, Result};
use chrono::Utc;
use futures::StreamExt;
use hft_fs_safety::{ensure_real_directory, write_json_atomic, WritePolicy};
use rust_decimal::prelude::ToPrimitive;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use super::breaking_injury_stream::{
    evaluate_injury_repricing, parse_breaking_nba_post, resolve_bluesky_handles,
    spawn_bluesky_jetstream_task, spawn_x_filtered_stream_task, BreakingInjuryEvent,
    IncomingSocialPost, InjuryRepricingInput, InjuryStatus, RapmPlayerTable, ShadowSnipeVerdict,
    SocialStreamTelemetry,
};
use super::ledger::StateDirWriterLock;
use super::market_data::{
    BookLevel, KalshiFastQuoteMap, NbaMarketDataClient, OutcomeOrderBook, PolymarketNbaGame,
};
use super::shock_foundry_v3::{
    spawn_shock_foundry_pusher_task, InjurySignal, ShockFoundryConfig, ShockFoundryPushEvent,
    ShockFoundryTelemetry,
};
use super::spec::{
    default_nba_slate_date_pair_iso, polymarket_v2_taker_fee_per_share, sha256_jcs_value,
    EXECUTION_MODE,
};

pub const SHOCK_TAPE_SCHEMA_VERSION: &str = "monday.nba_subsecond_shock_tape.v1";
pub const DEFAULT_MARKOUT_HORIZONS_SECS: &[i64] = &[5, 15, 30, 60, 180];
pub const MAX_LIVE_SOCIAL_POST_AGE_MS: i64 = 120_000;
pub const MAX_MARKOUT_KALSHI_AGE_MS: i64 = 30_000;

/// Configuration for the read-only sub-second NBA shock & breaking-injury Shadow watcher.
#[derive(Debug, Clone)]
pub struct ShockWatchConfig {
    pub shock_dir: PathBuf,
    pub rapm_table_path: PathBuf,
    pub date_override: Option<String>,
    pub kalshi_poll_secs: u64,
    pub min_kalshi_shock_bps: f64,
    pub shock_lookback_ms: i64,
    pub min_lag_net_edge_bps: f64,
    pub min_rapm_net_edge_prob: f64,
    pub min_fillable_usd: f64,
    pub tipoff_freeze_secs: i64,
    pub max_poly_ws_age_ms: i64,
    pub bluesky_handles: Vec<String>,
    pub x_bearer_token: Option<String>,
    pub max_runtime_secs: u64,
    pub source_revision: String,
    pub foundry_config: Option<ShockFoundryConfig>,
}

/// Tracked pre-game NBA matchup state in memory.
#[derive(Debug, Clone)]
pub struct TrackedNbaGame {
    pub date_iso: String,
    pub poly_slug: String,
    pub kalshi_event_ticker: Option<String>,
    pub away_team: String,
    pub home_team: String,
    pub away_token_id: String,
    pub home_token_id: String,
    pub tipoff_utc_ms: Option<i64>,
    pub espn_state: Option<String>,
    pub away_book: OutcomeOrderBook,
    pub home_book: OutcomeOrderBook,
    pub away_ws_updated_ms: Option<i64>,
    pub home_ws_updated_ms: Option<i64>,
    pub kalshi_away_history: VecDeque<(i64, f64)>,
    pub kalshi_home_history: VecDeque<(i64, f64)>,
    pub last_shock_trigger_ms: Option<i64>,
}

impl TrackedNbaGame {
    pub fn is_pregame_eligible(&self, now_utc_ms: i64, tipoff_freeze_secs: i64) -> bool {
        if let Some(ref st) = self.espn_state {
            let low = st.trim().to_ascii_lowercase();
            if low == "in" || low == "post" {
                return false;
            }
        }
        let Some(tip_ms) = self.tipoff_utc_ms else {
            return false;
        };
        let secs_to_tip = (tip_ms - now_utc_ms) / 1_000;
        secs_to_tip > tipoff_freeze_secs && secs_to_tip <= 36 * 3_600
    }

    pub fn latest_kalshi_away_mid(&self) -> Option<f64> {
        self.kalshi_away_history.back().map(|(_, m)| *m)
    }

    pub fn latest_kalshi_home_mid(&self) -> Option<f64> {
        self.kalshi_home_history.back().map(|(_, m)| *m)
    }

    pub fn latest_kalshi_away_sample(&self) -> Option<(i64, f64)> {
        self.kalshi_away_history.back().copied()
    }

    pub fn latest_kalshi_home_sample(&self) -> Option<(i64, f64)> {
        self.kalshi_home_history.back().copied()
    }

    /// Returns a freshness-bounded `(anchor_ts_ms, away_prob)` pre-news baseline for `away_team`.
    /// Prefers Kalshi from 15-90s prior, falls back to latest Kalshi ONLY if `<= 120s` old,
    /// then fresh Polymarket WS mid ONLY if `<= max_poly_ws_age_ms` old; returns `None` fail-closed otherwise.
    pub fn pre_shock_away_anchor_prob(
        &self,
        now_utc_ms: i64,
        max_poly_ws_age_ms: i64,
    ) -> Option<(i64, f64)> {
        let target_lo = now_utc_ms - 90_000;
        let target_hi = now_utc_ms - 15_000;
        if let Some(&(ts, mid)) = self
            .kalshi_away_history
            .iter()
            .rev()
            .find(|(ts, _)| *ts >= target_lo && *ts <= target_hi)
        {
            return Some((ts, mid));
        }
        if let Some(&(ts, mid)) = self.kalshi_away_history.back() {
            if now_utc_ms - ts <= 120_000 {
                return Some((ts, mid));
            }
        }
        if let (Some(ws_ts), Some(mid)) = (self.away_ws_updated_ms, self.away_book.mid_price()) {
            if now_utc_ms - ws_ts <= max_poly_ws_age_ms {
                return Some((ws_ts, mid));
            }
        }
        None
    }

    pub fn push_kalshi_sample(&mut self, utc_ms: i64, away_mid: Option<f64>, home_mid: Option<f64>) {
        let cutoff = utc_ms - 120_000;
        if let Some(m) = away_mid.filter(|v| v.is_finite() && *v > 0.01 && *v < 0.99) {
            self.kalshi_away_history.push_back((utc_ms, m));
            while self
                .kalshi_away_history
                .front()
                .is_some_and(|(ts, _)| *ts < cutoff)
            {
                self.kalshi_away_history.pop_front();
            }
        }
        if let Some(m) = home_mid.filter(|v| v.is_finite() && *v > 0.01 && *v < 0.99) {
            self.kalshi_home_history.push_back((utc_ms, m));
            while self
                .kalshi_home_history
                .front()
                .is_some_and(|(ts, _)| *ts < cutoff)
            {
                self.kalshi_home_history.pop_front();
            }
        }
    }
}

/// Detected pre-game dual-venue Kalshi shock vs live Polymarket WS L2 book.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CrossVenueShockSignal {
    pub execution_mode: String,
    pub event_id: String,
    pub poly_slug: String,
    pub kalshi_event_ticker: Option<String>,
    pub away_team: String,
    pub home_team: String,
    pub rising_team: String,
    pub detected_utc_ms: i64,
    pub secs_to_tipoff: Option<i64>,
    pub kalshi_prev_mid: f64,
    pub kalshi_now_mid: f64,
    pub kalshi_delta_bps: f64,
    pub kalshi_lookback_ms: i64,
    pub poly_best_bid: Option<f64>,
    pub poly_best_ask: Option<f64>,
    pub poly_ws_age_ms: Option<i64>,
    pub poly_v2_fee_at_ask: Option<f64>,
    pub net_lag_edge_bps: Option<f64>,
    pub fillable_usd_below_kalshi: f64,
    pub top5_ask_levels: Vec<BookLevel>,
    pub verdict: ShadowSnipeVerdict,
    pub reason: String,
}

/// Scheduled post-event markout checkpoint recorded at `+5s / +15s / +30s / +60s / +180s`.
#[derive(Debug, Clone)]
struct PendingMarkout {
    actionable: bool,
    parent_event_id: String,
    parent_kind: String,
    poly_slug: String,
    beneficiary_team: String,
    trigger_utc_ms: i64,
    horizon_secs: i64,
    due_utc_ms: i64,
    trigger_poly_ask: Option<f64>,
    trigger_kalshi_mid: Option<f64>,
}

/// Persisted markout sample comparing live fresh books at `trigger + horizon_secs` against entry ask.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MarkoutSampleRecord {
    pub session_id: String,
    pub parent_event_id: String,
    pub parent_kind: String,
    pub poly_slug: String,
    pub beneficiary_team: String,
    pub trigger_utc_ms: i64,
    pub horizon_secs: i64,
    pub captured_utc_ms: i64,
    pub trigger_poly_ask: Option<f64>,
    pub trigger_kalshi_mid: Option<f64>,
    pub poly_ws_age_ms: Option<i64>,
    pub poly_quote_fresh: bool,
    pub kalshi_age_ms: Option<i64>,
    pub kalshi_quote_fresh: bool,
    pub poly_best_bid_now: Option<f64>,
    pub poly_best_ask_now: Option<f64>,
    pub poly_mid_now: Option<f64>,
    pub kalshi_mid_now: Option<f64>,
    pub gross_markout_bps_vs_poly_mid: Option<f64>,
    pub net_markout_bps_vs_poly_mid: Option<f64>,
    pub gross_markout_bps_vs_kalshi: Option<f64>,
}

/// Inputs for constructing a freshness-gated markout sample.
#[derive(Debug, Clone)]
pub struct MarkoutSampleInput<'a> {
    pub session_id: &'a str,
    pub parent_event_id: &'a str,
    pub parent_kind: &'a str,
    pub poly_slug: &'a str,
    pub beneficiary_team: &'a str,
    pub trigger_utc_ms: i64,
    pub horizon_secs: i64,
    pub captured_utc_ms: i64,
    pub trigger_poly_ask: Option<f64>,
    pub trigger_kalshi_mid: Option<f64>,
}

/// Captures a single freshness-gated markout observation for one due horizon.
/// Stale or disconnected venues emit `None` quotes and `None` markouts (never reusing stale cached books).
pub fn build_fresh_markout_sample(
    input: &MarkoutSampleInput<'_>,
    game: Option<&TrackedNbaGame>,
    max_poly_ws_age_ms: i64,
    max_kalshi_age_ms: i64,
) -> MarkoutSampleRecord {
    let (poly_ws_age_ms, poly_quote_fresh, poly_bid, poly_ask, poly_mid, kalshi_age_ms, kalshi_quote_fresh, kalshi_mid) =
        match game {
            Some(g) => {
                let (book, ws_ts, k_sample) = if g.away_team == input.beneficiary_team {
                    (&g.away_book, g.away_ws_updated_ms, g.latest_kalshi_away_sample())
                } else {
                    (&g.home_book, g.home_ws_updated_ms, g.latest_kalshi_home_sample())
                };
                let p_age = ws_ts.map(|t| (input.captured_utc_ms - t).max(0));
                let p_fresh = p_age.is_some_and(|a| a <= max_poly_ws_age_ms)
                    && book.has_valid_two_sided_book();
                let (pb, pa, pm) = if p_fresh {
                    (book.best_bid(), book.best_ask(), book.mid_price())
                } else {
                    (None, None, None)
                };
                let k_age = k_sample.map(|(t, _)| (input.captured_utc_ms - t).max(0));
                let k_fresh = k_age.is_some_and(|a| a <= max_kalshi_age_ms);
                let km = if k_fresh { k_sample.map(|(_, m)| m) } else { None };
                (p_age, p_fresh, pb, pa, pm, k_age, k_fresh, km)
            }
            None => (None, false, None, None, None, None, false, None),
        };

    let gross_vs_poly = input
        .trigger_poly_ask
        .zip(poly_mid)
        .map(|(ask, mid)| (mid - ask) * 10_000.0);
    let net_vs_poly = input.trigger_poly_ask.zip(poly_mid).map(|(ask, mid)| {
        let fee = polymarket_v2_taker_fee_per_share(ask, 0.05, 1.0);
        (mid - ask - fee) * 10_000.0
    });
    let gross_vs_kalshi = input
        .trigger_poly_ask
        .zip(kalshi_mid)
        .map(|(ask, kmid)| (kmid - ask) * 10_000.0);

    MarkoutSampleRecord {
        session_id: input.session_id.to_owned(),
        parent_event_id: input.parent_event_id.to_owned(),
        parent_kind: input.parent_kind.to_owned(),
        poly_slug: input.poly_slug.to_owned(),
        beneficiary_team: input.beneficiary_team.to_owned(),
        trigger_utc_ms: input.trigger_utc_ms,
        horizon_secs: input.horizon_secs,
        captured_utc_ms: input.captured_utc_ms,
        trigger_poly_ask: input.trigger_poly_ask,
        trigger_kalshi_mid: input.trigger_kalshi_mid,
        poly_ws_age_ms,
        poly_quote_fresh,
        kalshi_age_ms,
        kalshi_quote_fresh,
        poly_best_bid_now: poly_bid,
        poly_best_ask_now: poly_ask,
        poly_mid_now: poly_mid,
        kalshi_mid_now: kalshi_mid,
        gross_markout_bps_vs_poly_mid: gross_vs_poly,
        net_markout_bps_vs_poly_mid: net_vs_poly,
        gross_markout_bps_vs_kalshi: gross_vs_kalshi,
    }
}

/// Returns default UTC discovery dates `[yesterday, today, tomorrow]` so US evening NBA slates
/// tipping after 00:00 UTC remain covered without dropping pre-tipoff games at UTC midnight.
pub fn default_discovery_dates_for_utc_ms(now_utc_ms: i64) -> Vec<String> {
    let dt = chrono::DateTime::<Utc>::from_timestamp_millis(now_utc_ms)
        .unwrap_or(chrono::DateTime::<Utc>::UNIX_EPOCH);
    vec![
        (dt - chrono::Duration::days(1)).format("%Y-%m-%d").to_string(),
        dt.format("%Y-%m-%d").to_string(),
        (dt + chrono::Duration::days(1)).format("%Y-%m-%d").to_string(),
    ]
}

/// Returns `true` when a received social post is stale (e.g. Bluesky cursor backfill after reconnect)
/// and must only synchronize player state without triggering live snipes or markouts.
pub fn is_backfill_stale_post(post_created_utc_ms: i64, now_utc_ms: i64) -> bool {
    now_utc_ms - post_created_utc_ms > MAX_LIVE_SOCIAL_POST_AGE_MS
}

/// Top-level hash-chained JSONL tape record written to `shock_events.jsonl`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShockTapeRecord {
    pub schema_version: String,
    pub execution_mode: String,
    pub seq: u64,
    pub recorded_utc_ms: i64,
    pub record_type: String,
    pub payload: Value,
    pub prev_record_sha256: String,
    pub record_sha256: String,
}

/// Atomic status file written to `<shock-dir>/shock_watcher_status.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShockWatcherStatus {
    pub schema_version: String,
    pub execution_mode: String,
    pub source_revision: String,
    pub rapm_as_of_date: String,
    pub rapm_table_sha256: String,
    pub rapm_player_count: usize,
    pub bluesky_handles: Vec<String>,
    pub x_stream_enabled: bool,
    pub poly_ws_connected: bool,
    pub poly_ws_updates_total: u64,
    pub kalshi_polls_total: u64,
    pub bluesky_ws_connected: bool,
    pub bluesky_posts_total: u64,
    pub x_stream_connected: bool,
    pub x_posts_total: u64,
    pub tracked_games_total: usize,
    pub active_pregame_games: usize,
    pub shocks_detected_total: u64,
    pub injury_signals_detected_total: u64,
    pub shadow_actionable_snipes_total: u64,
    pub overshoot_blocked_total: u64,
    pub markouts_recorded_total: u64,
    pub pending_markouts: usize,
    pub foundry_push_enabled: bool,
    #[serde(default)]
    pub foundry_projection_retrying: bool,
    #[serde(default)]
    pub foundry_projection_unavailable: bool,
    pub foundry_pushes_ok_total: u64,
    pub foundry_pushes_failed_total: u64,
    pub foundry_events_dropped_total: u64,
    pub last_record_sha256: String,
    pub last_heartbeat_utc_ms: i64,
}

/// Summary emitted by `verify_shock_tape_chain`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShockTapeVerificationSummary {
    pub schema_version: String,
    pub execution_mode: String,
    pub record_count: u64,
    pub session_starts: u64,
    pub cross_venue_shocks: u64,
    pub breaking_injury_signals: u64,
    pub markout_samples: u64,
    pub last_record_sha256: String,
}

/// Threshold parameters for pre-game cross-venue Kalshi shock detection.
#[derive(Debug, Clone, Copy)]
pub struct CrossVenueShockParams {
    pub min_kalshi_shock_bps: f64,
    pub shock_lookback_ms: i64,
    pub min_lag_net_edge_bps: f64,
    pub min_fillable_usd: f64,
    pub tipoff_freeze_secs: i64,
    pub max_poly_ws_age_ms: i64,
}

/// Evaluates whether `game` experienced a pre-game Kalshi shock (`>= min_kalshi_shock_bps`
/// within `shock_lookback_ms`) and scores the live Polymarket WS L2 book for lag vs overshoot.
pub fn evaluate_cross_venue_shock(
    game: &TrackedNbaGame,
    now_utc_ms: i64,
    params: &CrossVenueShockParams,
) -> Option<CrossVenueShockSignal> {
    let CrossVenueShockParams {
        min_kalshi_shock_bps,
        shock_lookback_ms,
        min_lag_net_edge_bps,
        min_fillable_usd,
        tipoff_freeze_secs,
        max_poly_ws_age_ms,
    } = *params;
    if !game.is_pregame_eligible(now_utc_ms, tipoff_freeze_secs) {
        return None;
    }
    if game
        .last_shock_trigger_ms
        .is_some_and(|prev| now_utc_ms - prev < 60_000)
    {
        return None;
    }

    let check_side = |hist: &VecDeque<(i64, f64)>,
                      team: &str,
                      book: &OutcomeOrderBook,
                      ws_updated_ms: Option<i64>|
     -> Option<CrossVenueShockSignal> {
        let &(now_ts, now_mid) = hist.back()?;
        if now_utc_ms - now_ts > 15_000 {
            return None;
        }
        let window_start = now_ts - shock_lookback_ms;
        let &(prev_ts, prev_mid) = hist
            .iter()
            .find(|(ts, _)| *ts >= window_start && *ts < now_ts)?;
        let delta_bps = (now_mid - prev_mid) * 10_000.0;
        if delta_bps < min_kalshi_shock_bps {
            return None;
        }

        let best_bid = book.best_bid();
        let best_ask = book.best_ask();
        let ws_age_ms = ws_updated_ms.map(|t| (now_utc_ms - t).max(0));
        let v2_fee = best_ask.map(|a| polymarket_v2_taker_fee_per_share(a, 0.05, 1.0));
        let net_lag_edge_bps = best_ask.map(|ask| {
            let fee = polymarket_v2_taker_fee_per_share(ask, 0.05, 1.0);
            (now_mid - ask - fee) * 10_000.0
        });

        let mut fillable_usd = 0.0;
        for lvl in &book.asks {
            let fee = polymarket_v2_taker_fee_per_share(lvl.price, 0.05, 1.0);
            if (now_mid - lvl.price - fee) * 10_000.0 >= min_lag_net_edge_bps {
                fillable_usd += lvl.price * lvl.size_shares;
            } else {
                break;
            }
        }

        let ws_fresh = ws_age_ms.is_some_and(|age| age <= max_poly_ws_age_ms);
        let two_sided = book.has_valid_two_sided_book();
        let (verdict, reason) = match (two_sided, best_ask, net_lag_edge_bps) {
            (false, _, _) | (_, None, _) => (
                ShadowSnipeVerdict::InsufficientEdgeOrDepth,
                "invalid_or_one_sided_polymarket_book".to_owned(),
            ),
            (true, Some(ask), Some(edge_bps)) => {
                if ask > now_mid + 0.005 {
                    (
                        ShadowSnipeVerdict::OvershootBlocked,
                        format!("poly_ask={ask:.3} overshot kalshi_mid={now_mid:.3}"),
                    )
                } else if ws_fresh
                    && edge_bps >= min_lag_net_edge_bps
                    && fillable_usd >= min_fillable_usd
                {
                    (
                        ShadowSnipeVerdict::ActionableShadowSnipe,
                        format!(
                            "poly_lag_net_edge={edge_bps:+.0}bps fillable=${fillable_usd:.0} ws_age={}ms",
                            ws_age_ms.unwrap_or(-1)
                        ),
                    )
                } else {
                    (
                        ShadowSnipeVerdict::InsufficientEdgeOrDepth,
                        format!(
                            "ws_fresh={ws_fresh} edge={edge_bps:+.0}bps fillable=${fillable_usd:.0}"
                        ),
                    )
                }
            }
            _ => (
                ShadowSnipeVerdict::InsufficientEdgeOrDepth,
                "incomplete_quote".to_owned(),
            ),
        };

        let secs_to_tipoff = game.tipoff_utc_ms.map(|t| (t - now_utc_ms) / 1_000);
        Some(CrossVenueShockSignal {
            execution_mode: EXECUTION_MODE.to_owned(),
            event_id: format!("shock:{}:{team}:{now_utc_ms}", game.poly_slug),
            poly_slug: game.poly_slug.clone(),
            kalshi_event_ticker: game.kalshi_event_ticker.clone(),
            away_team: game.away_team.clone(),
            home_team: game.home_team.clone(),
            rising_team: team.to_owned(),
            detected_utc_ms: now_utc_ms,
            secs_to_tipoff,
            kalshi_prev_mid: prev_mid,
            kalshi_now_mid: now_mid,
            kalshi_delta_bps: delta_bps,
            kalshi_lookback_ms: now_ts - prev_ts,
            poly_best_bid: best_bid,
            poly_best_ask: best_ask,
            poly_ws_age_ms: ws_age_ms,
            poly_v2_fee_at_ask: v2_fee,
            net_lag_edge_bps,
            fillable_usd_below_kalshi: fillable_usd,
            top5_ask_levels: book.asks.iter().take(5).cloned().collect(),
            verdict,
            reason,
        })
    };

    check_side(
        &game.kalshi_away_history,
        &game.away_team,
        &game.away_book,
        game.away_ws_updated_ms,
    )
    .or_else(|| {
        check_side(
            &game.kalshi_home_history,
            &game.home_team,
            &game.home_book,
            game.home_ws_updated_ms,
        )
    })
}

/// Append-only RFC-8785 JCS SHA-256 hash-chained JSONL writer for `shock_events.jsonl`.
pub struct ShockTapeWriter {
    path: PathBuf,
    seq: u64,
    last_sha256: String,
}

impl ShockTapeWriter {
    pub fn open(shock_dir: &Path) -> Result<Self> {
        ensure_real_directory(shock_dir)?;
        let path = shock_dir.join("shock_events.jsonl");
        let (seq, last_sha256) = if path.exists() {
            let summary = verify_shock_tape_chain(shock_dir)?;
            (summary.record_count, summary.last_record_sha256)
        } else {
            (0, "0".repeat(64))
        };
        Ok(Self {
            path,
            seq,
            last_sha256,
        })
    }

    pub fn last_sha256(&self) -> &str {
        &self.last_sha256
    }

    pub fn append(
        &mut self,
        record_type: &str,
        recorded_utc_ms: i64,
        payload: Value,
    ) -> Result<ShockTapeRecord> {
        let next_seq = self.seq + 1;
        let body = json!({
            "schema_version": SHOCK_TAPE_SCHEMA_VERSION,
            "execution_mode": EXECUTION_MODE,
            "seq": next_seq,
            "recorded_utc_ms": recorded_utc_ms,
            "record_type": record_type,
            "payload": payload,
            "prev_record_sha256": self.last_sha256,
        });
        let record_sha256 = sha256_jcs_value(&body);
        let rec = ShockTapeRecord {
            schema_version: SHOCK_TAPE_SCHEMA_VERSION.to_owned(),
            execution_mode: EXECUTION_MODE.to_owned(),
            seq: next_seq,
            recorded_utc_ms,
            record_type: record_type.to_owned(),
            payload,
            prev_record_sha256: self.last_sha256.clone(),
            record_sha256: record_sha256.clone(),
        };
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .with_context(|| format!("failed opening {}", self.path.display()))?;
        let line = serde_json::to_string(&rec)?;
        writeln!(file, "{line}")?;
        file.sync_data()?;
        self.seq = next_seq;
        self.last_sha256 = record_sha256;
        Ok(rec)
    }
}

/// Verifies every record's RFC-8785 JCS SHA-256 hash chain in `<shock-dir>/shock_events.jsonl`.
pub fn verify_shock_tape_chain(shock_dir: &Path) -> Result<ShockTapeVerificationSummary> {
    let path = shock_dir.join("shock_events.jsonl");
    if !path.exists() {
        return Ok(ShockTapeVerificationSummary {
            schema_version: SHOCK_TAPE_SCHEMA_VERSION.to_owned(),
            execution_mode: EXECUTION_MODE.to_owned(),
            record_count: 0,
            session_starts: 0,
            cross_venue_shocks: 0,
            breaking_injury_signals: 0,
            markout_samples: 0,
            last_record_sha256: "0".repeat(64),
        });
    }
    let file = File::open(&path)
        .with_context(|| format!("failed opening shock tape {}", path.display()))?;
    let reader = BufReader::new(file);
    let mut expected_prev = "0".repeat(64);
    let mut expected_seq = 1u64;
    let mut session_starts = 0u64;
    let mut cross_venue_shocks = 0u64;
    let mut breaking_injury_signals = 0u64;
    let mut markout_samples = 0u64;

    for (line_idx, line_res) in reader.lines().enumerate() {
        let line = line_res?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let rec: ShockTapeRecord = serde_json::from_str(trimmed)
            .with_context(|| format!("invalid JSON at line {}", line_idx + 1))?;
        if rec.schema_version != SHOCK_TAPE_SCHEMA_VERSION {
            bail!("line {}: unexpected schema_version '{}'", line_idx + 1, rec.schema_version);
        }
        if rec.execution_mode != EXECUTION_MODE {
            bail!("line {}: unexpected execution_mode '{}'", line_idx + 1, rec.execution_mode);
        }
        if rec.seq != expected_seq {
            bail!("line {}: expected seq={expected_seq}, got {}", line_idx + 1, rec.seq);
        }
        if rec.prev_record_sha256 != expected_prev {
            bail!("line {}: prev_record_sha256 chain break", line_idx + 1);
        }
        let body = json!({
            "schema_version": rec.schema_version,
            "execution_mode": rec.execution_mode,
            "seq": rec.seq,
            "recorded_utc_ms": rec.recorded_utc_ms,
            "record_type": rec.record_type,
            "payload": rec.payload,
            "prev_record_sha256": rec.prev_record_sha256,
        });
        let recomputed = sha256_jcs_value(&body);
        if recomputed != rec.record_sha256 {
            bail!(
                "line {}: record_sha256 mismatch (claimed={}, computed={})",
                line_idx + 1,
                rec.record_sha256,
                recomputed
            );
        }
        match rec.record_type.as_str() {
            "session_start" => session_starts += 1,
            "cross_venue_shock" => cross_venue_shocks += 1,
            "breaking_injury_rapm_signal" => breaking_injury_signals += 1,
            "markout_sample" => markout_samples += 1,
            _ => {}
        }
        expected_prev = rec.record_sha256;
        expected_seq += 1;
    }

    Ok(ShockTapeVerificationSummary {
        schema_version: SHOCK_TAPE_SCHEMA_VERSION.to_owned(),
        execution_mode: EXECUTION_MODE.to_owned(),
        record_count: expected_seq - 1,
        session_starts,
        cross_venue_shocks,
        breaking_injury_signals,
        markout_samples,
        last_record_sha256: expected_prev,
    })
}

/// Live Polymarket WS event delivered from the Polymarket CLOB WebSocket task.
/// Tagged with monotonic `generation` so queued frames from an aborted prior connection
/// can never repopulate cache after a reconnect/resubscribe invalidation.
pub enum PolyWsEvent {
    BookSnapshot {
        generation: u64,
        token_id: String,
        book: OutcomeOrderBook,
        received_utc_ms: i64,
    },
    InvalidateToken {
        generation: u64,
        token_id: String,
    },
    InvalidateAll {
        generation: u64,
    },
}

impl PolyWsEvent {
    pub fn generation(&self) -> u64 {
        match self {
            Self::BookSnapshot { generation, .. }
            | Self::InvalidateToken { generation, .. }
            | Self::InvalidateAll { generation } => *generation,
        }
    }
}

/// Clears cached Polymarket WS depth and freshness timestamp fail-closed when the adapter
/// signals a token invalidation or stream disconnect.
pub fn apply_poly_ws_invalidation(
    games: &mut HashMap<String, TrackedNbaGame>,
    token_to_game_side: &HashMap<String, (String, bool)>,
    token_id: Option<&str>,
) {
    match token_id {
        Some(tok) => {
            if let Some((slug, is_away)) = token_to_game_side.get(tok) {
                if let Some(g) = games.get_mut(slug) {
                    if *is_away {
                        g.away_book.bids.clear();
                        g.away_book.asks.clear();
                        g.away_ws_updated_ms = None;
                    } else {
                        g.home_book.bids.clear();
                        g.home_book.asks.clear();
                        g.home_ws_updated_ms = None;
                    }
                }
            }
        }
        None => {
            for g in games.values_mut() {
                g.away_book.bids.clear();
                g.away_book.asks.clear();
                g.away_ws_updated_ms = None;
                g.home_book.bids.clear();
                g.home_book.asks.clear();
                g.home_ws_updated_ms = None;
            }
        }
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "Live WS watcher boundary stamps wall-clock UTC milliseconds on live network ticks"
)]
fn watcher_utc_now() -> (i64, String, String) {
    let now = Utc::now();
    let (today, tomorrow) = default_nba_slate_date_pair_iso(now);
    (now.timestamp_millis(), today, tomorrow)
}

fn convert_adapter_snapshot_to_outcome_book(
    token_id: &str,
    bids: &[adapter_polymarket_data::BookLevel],
    asks: &[adapter_polymarket_data::BookLevel],
) -> OutcomeOrderBook {
    let bid_levels: Vec<BookLevel> = bids
        .iter()
        .take(20)
        .filter_map(|lvl| {
            let p = lvl.price.0.to_f64()?;
            let s = lvl.quantity.0.to_f64()?;
            Some(BookLevel {
                price: p,
                size_shares: s,
            })
        })
        .collect();
    let ask_levels: Vec<BookLevel> = asks
        .iter()
        .take(20)
        .filter_map(|lvl| {
            let p = lvl.price.0.to_f64()?;
            let s = lvl.quantity.0.to_f64()?;
            Some(BookLevel {
                price: p,
                size_shares: s,
            })
        })
        .collect();
    OutcomeOrderBook::from_unsorted_levels(token_id, bid_levels, ask_levels)
}

fn spawn_polymarket_ws_book_task(
    generation: u64,
    token_ids: Vec<String>,
    tx: mpsc::Sender<PolyWsEvent>,
    connected_flag: Arc<AtomicBool>,
    updates_counter: Arc<AtomicU64>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        if token_ids.is_empty() {
            connected_flag.store(false, Ordering::Relaxed);
            return;
        }
        let symbols: Vec<Symbol> = token_ids.iter().map(|t| Symbol::new(t.clone())).collect();
        let mut backoff_secs = 2u64;

        loop {
            let stream_client = PolymarketMarketStream::new();
            match stream_client.subscribe(symbols.clone()).await {
                Ok(mut stream) => {
                    connected_flag.store(true, Ordering::Relaxed);
                    backoff_secs = 2;
                    let mut books: HashMap<String, PolymarketBook> = HashMap::new();

                    while let Some(ev_res) = stream.next().await {
                        match ev_res {
                            Ok(event) => {
                                let tok = match &event {
                                    MarketEvent::Snapshot(s) => Some(s.symbol.as_str().to_owned()),
                                    MarketEvent::Update(u) => Some(u.symbol.as_str().to_owned()),
                                    MarketEvent::Disconnect { .. } => {
                                        books.clear();
                                        connected_flag.store(false, Ordering::Relaxed);
                                        if tx
                                            .send(PolyWsEvent::InvalidateAll { generation })
                                            .await
                                            .is_err()
                                        {
                                            return;
                                        }
                                        None
                                    }
                                    _ => None,
                                };
                                if let Some(token_id) = tok {
                                    let entry = books.entry(token_id.clone()).or_default();
                                    match entry.apply(&event) {
                                        Ok(Some(snap)) => {
                                            connected_flag.store(true, Ordering::Relaxed);
                                            let out_book = convert_adapter_snapshot_to_outcome_book(
                                                &token_id,
                                                &snap.bids,
                                                &snap.asks,
                                            );
                                            updates_counter.fetch_add(1, Ordering::Relaxed);
                                            let (now_ms, _, _) = watcher_utc_now();
                                            if tx
                                                .send(PolyWsEvent::BookSnapshot {
                                                    generation,
                                                    token_id,
                                                    book: out_book,
                                                    received_utc_ms: now_ms,
                                                })
                                                .await
                                                .is_err()
                                            {
                                                connected_flag.store(false, Ordering::Relaxed);
                                                return;
                                            }
                                        }
                                        Ok(None) => {}
                                        Err(err) => {
                                            tracing::debug!(
                                                token = %token_id,
                                                error = %err,
                                                "Polymarket WS book state invalidated; awaiting fresh snapshot"
                                            );
                                            entry.invalidate();
                                            if tx
                                                .send(PolyWsEvent::InvalidateToken {
                                                    generation,
                                                    token_id,
                                                })
                                                .await
                                                .is_err()
                                            {
                                                connected_flag.store(false, Ordering::Relaxed);
                                                return;
                                            }
                                        }
                                    }
                                }
                            }
                            Err(err) => {
                                tracing::warn!(error = %err, "Polymarket WS stream error");
                                let _ = tx.send(PolyWsEvent::InvalidateAll { generation }).await;
                                break;
                            }
                        }
                    }
                    connected_flag.store(false, Ordering::Relaxed);
                    let _ = tx.send(PolyWsEvent::InvalidateAll { generation }).await;
                }
                Err(err) => {
                    connected_flag.store(false, Ordering::Relaxed);
                    let _ = tx.send(PolyWsEvent::InvalidateAll { generation }).await;
                    tracing::warn!(error = %err, "Polymarket WS subscribe failed");
                }
            }

            tokio::time::sleep(Duration::from_secs(backoff_secs)).await;
            backoff_secs = (backoff_secs * 2).min(30);
        }
    })
}

/// Deterministically matches a breaking injury event to a single pre-game eligible NBA matchup.
/// Disambiguates back-to-back games via explicit opponent hint or "tonight" proximity window;
/// fails closed (`None`) when multiple candidate games remain ambiguous.
pub fn select_matching_pregame_slug(
    games: &HashMap<String, TrackedNbaGame>,
    event: &BreakingInjuryEvent,
    now_utc_ms: i64,
    tipoff_freeze_secs: i64,
) -> Option<String> {
    let mut candidates: Vec<&TrackedNbaGame> = games
        .values()
        .filter(|g| {
            g.is_pregame_eligible(now_utc_ms, tipoff_freeze_secs)
                && (g.away_team == event.team_abbr || g.home_team == event.team_abbr)
        })
        .collect();
    if candidates.is_empty() {
        return None;
    }
    candidates.sort_by(|a, b| {
        a.tipoff_utc_ms
            .unwrap_or(i64::MAX)
            .cmp(&b.tipoff_utc_ms.unwrap_or(i64::MAX))
            .then_with(|| a.poly_slug.cmp(&b.poly_slug))
    });

    if let Some(ref opp) = event.opponent_hint {
        let opp_matches: Vec<&TrackedNbaGame> = candidates
            .iter()
            .copied()
            .filter(|g| {
                (g.away_team == event.team_abbr && g.home_team == *opp)
                    || (g.home_team == event.team_abbr && g.away_team == *opp)
            })
            .collect();
        return if opp_matches.len() == 1 {
            Some(opp_matches[0].poly_slug.clone())
        } else {
            None
        };
    }

    if candidates.len() == 1 {
        return Some(candidates[0].poly_slug.clone());
    }

    // Multiple pre-game games for the same team (back-to-back): only disambiguate when the post
    // explicitly refers to tonight/today AND the earliest tipoff is clearly the nearer slate.
    if event.mentions_tonight {
        if let (Some(t0), Some(t1)) = (candidates[0].tipoff_utc_ms, candidates[1].tipoff_utc_ms) {
            let lead0_secs = (t0 - now_utc_ms) / 1_000;
            let gap_secs = (t1 - t0) / 1_000;
            if lead0_secs <= 16 * 3_600 && gap_secs >= 18 * 3_600 {
                return Some(candidates[0].poly_slug.clone());
            }
        }
    }

    None
}

/// Snapshot of discovered active NBA games produced by the off-loop background discovery task,
/// recording which calendar dates succeeded so failed dates never prune already-tracked games.
pub struct DiscoveredGameMeta {
    pub poly: PolymarketNbaGame,
    pub tipoff_utc_ms: Option<i64>,
    pub espn_state: Option<String>,
}

pub struct DiscoveredGamesSnapshot {
    pub games: Vec<DiscoveredGameMeta>,
    pub succeeded_dates: std::collections::HashSet<String>,
}

/// One chronologically recorded player absence-weight observation for a game.
#[derive(Debug, Clone, PartialEq)]
pub struct PlayerAbsenceRecord {
    pub ts_ms: i64,
    pub absence_weight: f64,
    pub team_abbr: String,
    pub out_logit_shift: f64,
}

/// Returns `true` when an incoming event's timestamp predates an already-recorded newer
/// status transition for the same `(game, player)` (out-of-order cross-source arrival).
pub fn is_superseded_by_newer_record(
    history: Option<&[PlayerAbsenceRecord]>,
    event_ts_ms: i64,
) -> bool {
    history
        .and_then(|h| h.last())
        .is_some_and(|latest| event_ts_ms < latest.ts_ms)
}

/// Inserts a player absence transition into a chronologically sorted history using actual
/// absence weights (`[0.0, 1.0]`), ensuring out-of-order social backfills never roll back
/// newer updates and never corrupt subsequent `Out` deltas with synthetic negative weights.
pub fn record_player_absence_transition(
    hist: &mut Vec<PlayerAbsenceRecord>,
    ts_mark: i64,
    team_abbr: &str,
    out_logit_shift: f64,
    absence_weight: f64,
) {
    let real_w = absence_weight.clamp(0.0, 1.0);
    if let Some(existing) = hist.iter_mut().find(|r| r.ts_ms == ts_mark) {
        existing.absence_weight = real_w;
        existing.team_abbr = team_abbr.to_owned();
        existing.out_logit_shift = out_logit_shift;
    } else {
        hist.push(PlayerAbsenceRecord {
            ts_ms: ts_mark,
            absence_weight: real_w,
            team_abbr: team_abbr.to_owned(),
            out_logit_shift,
        });
        hist.sort_by_key(|r| r.ts_ms);
    }
    if hist.len() > 32 {
        let excess = hist.len() - 32;
        hist.drain(..excess);
    }
}

/// Resolves the actual player absence weight (`[0.0, 1.0]`) already reflected in a quote captured
/// at `anchor_ts_ms`. Distinguishes first-ever `Available` (deduplicated separately via
/// `already_credited_first_available`) from actual post-anchor retractions.
pub fn absence_weight_at_anchor(
    history: Option<&[PlayerAbsenceRecord]>,
    anchor_ts_ms: i64,
    status: InjuryStatus,
    already_credited_first_available: bool,
) -> Option<f64> {
    if let Some(hist) = history {
        if let Some(rec) = hist.iter().rev().find(|r| r.ts_ms <= anchor_ts_ms) {
            return Some(rec.absence_weight);
        }
        // Anchor predates all recorded transitions: if a rapid retraction to Available arrives
        // while the anchor still reflects the pre-news healthy market, return Some(0.0) (delta=0).
        if !hist.is_empty() && matches!(status, InjuryStatus::Available) {
            return Some(0.0);
        }
    }
    if already_credited_first_available && matches!(status, InjuryStatus::Available) {
        return Some(0.0);
    }
    None
}

/// Inputs for adjusting a pre-news anchor probability with other post-anchor same-game injuries.
#[derive(Debug, Clone)]
pub struct PostAnchorAdjustInput<'a> {
    pub raw_away_anchor_prob: f64,
    pub all_histories: &'a HashMap<(String, String), Vec<PlayerAbsenceRecord>>,
    pub poly_slug: &'a str,
    pub exclude_player_norm: &'a str,
    pub away_team: &'a str,
    pub home_team: &'a str,
    pub anchor_ts_ms: i64,
    pub now_utc_ms: i64,
}

/// Accumulates the net signed away-team logit shift from all OTHER players in the same game
/// whose recorded injury status changed AFTER `anchor_ts_ms` (and at/before `now_utc_ms`).
/// Prevents stale pre-news anchors from ignoring concurrent opposing/same-team breaking scratches.
pub fn adjust_away_anchor_for_other_post_anchor_injuries(input: &PostAnchorAdjustInput<'_>) -> f64 {
    let PostAnchorAdjustInput {
        raw_away_anchor_prob,
        all_histories,
        poly_slug,
        exclude_player_norm,
        away_team,
        home_team,
        anchor_ts_ms,
        now_utc_ms,
    } = *input;
    if !raw_away_anchor_prob.is_finite()
        || raw_away_anchor_prob <= 0.01
        || raw_away_anchor_prob >= 0.99
    {
        return raw_away_anchor_prob;
    }
    let mut away_logit_delta = 0.0;
    for ((slug, pnorm), hist) in all_histories {
        if slug != poly_slug || pnorm == exclude_player_norm || hist.is_empty() {
            continue;
        }
        let latest = match hist.iter().rev().find(|r| r.ts_ms <= now_utc_ms) {
            Some(r) => r,
            None => continue,
        };
        if latest.ts_ms <= anchor_ts_ms {
            continue;
        }
        let w_at_anchor = hist
            .iter()
            .rev()
            .find(|r| r.ts_ms <= anchor_ts_ms)
            .map_or(0.0, |r| r.absence_weight);
        let delta_w = latest.absence_weight - w_at_anchor;
        if delta_w.abs() < 1e-6 {
            continue;
        }
        let signed_shift = delta_w * latest.out_logit_shift;
        if latest.team_abbr == home_team {
            // Home player became more absent -> helps Away team
            away_logit_delta += signed_shift;
        } else if latest.team_abbr == away_team {
            // Away player became more absent -> hurts Away team
            away_logit_delta -= signed_shift;
        }
    }
    if away_logit_delta.abs() < 1e-9 {
        return raw_away_anchor_prob;
    }
    let q = raw_away_anchor_prob.clamp(0.01, 0.99);
    let z = (q / (1.0 - q)).ln() + away_logit_delta.clamp(-1.5, 1.5);
    (1.0 / (1.0 + (-z).exp())).clamp(0.01, 0.99)
}

async fn fetch_discovered_games_snapshot(
    client: &NbaMarketDataClient,
    date_override: Option<&str>,
) -> DiscoveredGamesSnapshot {
    let (now_ms, _, _) = watcher_utc_now();
    let dates: Vec<String> = match date_override {
        Some(d) => vec![d.to_owned()],
        None => default_discovery_dates_for_utc_ms(now_ms),
    };

    let mut out = Vec::new();
    let mut succeeded_dates = std::collections::HashSet::new();
    for d in &dates {
        let poly_games = match client.fetch_polymarket_nba_games(d).await {
            Ok(g) => {
                succeeded_dates.insert(d.clone());
                g
            }
            Err(err) => {
                tracing::warn!(date = %d, error = %err, "Polymarket NBA discovery failed for date; preserving tracked games");
                continue;
            }
        };
        let espn_ctx = client.fetch_espn_nba_context(d).await.ok();

        for pg in poly_games {
            if pg.poly_venue_settled || !pg.poly_accepting_orders {
                continue;
            }
            let pair = (pg.away_team.clone(), pg.home_team.clone());
            let espn_anchor = espn_ctx.as_ref().and_then(|c| c.games_by_pair.get(&pair));
            let tipoff = espn_anchor
                .and_then(|a| a.tipoff_utc_ms)
                .or(pg.start_time_utc_ms);
            let espn_state = espn_anchor.map(|a| a.state.clone());
            out.push(DiscoveredGameMeta {
                poly: pg,
                tipoff_utc_ms: tipoff,
                espn_state,
            });
        }
    }
    DiscoveredGamesSnapshot {
        games: out,
        succeeded_dates,
    }
}

pub fn merge_discovered_games(
    snapshot: DiscoveredGamesSnapshot,
    games: &mut HashMap<String, TrackedNbaGame>,
) -> Vec<String> {
    let mut active_slugs = std::collections::HashSet::with_capacity(snapshot.games.len());
    for item in snapshot.games {
        let pg = item.poly;
        active_slugs.insert(pg.slug.clone());
        let entry = games
            .entry(pg.slug.clone())
            .or_insert_with(|| TrackedNbaGame {
                date_iso: pg.date_iso.clone(),
                poly_slug: pg.slug.clone(),
                kalshi_event_ticker: None,
                away_team: pg.away_team.clone(),
                home_team: pg.home_team.clone(),
                away_token_id: pg.away_token_id.clone(),
                home_token_id: pg.home_token_id.clone(),
                tipoff_utc_ms: item.tipoff_utc_ms,
                espn_state: item.espn_state.clone(),
                away_book: pg.away_book.clone(),
                home_book: pg.home_book.clone(),
                away_ws_updated_ms: None,
                home_ws_updated_ms: None,
                kalshi_away_history: VecDeque::new(),
                kalshi_home_history: VecDeque::new(),
                last_shock_trigger_ms: None,
            });
        entry.tipoff_utc_ms = item.tipoff_utc_ms.or(entry.tipoff_utc_ms);
        entry.espn_state = item.espn_state.or_else(|| entry.espn_state.clone());
        if entry.away_ws_updated_ms.is_none() {
            entry.away_book = pg.away_book;
        }
        if entry.home_ws_updated_ms.is_none() {
            entry.home_book = pg.home_book;
        }
    }

    // Only prune games belonging to dates whose discovery actually succeeded; preserve failed dates.
    if !snapshot.succeeded_dates.is_empty() {
        games.retain(|slug, g| {
            !snapshot.succeeded_dates.contains(&g.date_iso) || active_slugs.contains(slug)
        });
    }

    let mut tokens = Vec::with_capacity(games.len() * 2);
    for g in games.values() {
        tokens.push(g.away_token_id.clone());
        tokens.push(g.home_token_id.clone());
    }
    tokens.sort();
    tokens.dedup();
    tokens
}

fn spawn_game_discovery_task(
    client: NbaMarketDataClient,
    date_override: Option<String>,
    tx: mpsc::Sender<DiscoveredGamesSnapshot>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(300));
        interval.tick().await;
        loop {
            interval.tick().await;
            let snapshot = fetch_discovered_games_snapshot(&client, date_override.as_deref()).await;
            if tx.send(snapshot).await.is_err() {
                break;
            }
        }
    })
}

fn spawn_kalshi_poller_task(
    client: NbaMarketDataClient,
    poll_secs: u64,
    tx: mpsc::Sender<(i64, KalshiFastQuoteMap)>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(poll_secs.max(2)));
        loop {
            interval.tick().await;
            if let Ok(quotes) = client.fetch_kalshi_nba_fast_quotes().await {
                let (now_ms, _, _) = watcher_utc_now();
                if tx.send((now_ms, quotes)).await.is_err() {
                    break;
                }
            }
        }
    })
}

fn enqueue_foundry_event(
    tx_opt: Option<&mpsc::Sender<ShockFoundryPushEvent>>,
    telemetry: &ShockFoundryTelemetry,
    ev: ShockFoundryPushEvent,
) {
    if let Some(tx) = tx_opt {
        if let Err(error) = tx.try_send(ev) {
            if matches!(error, mpsc::error::TrySendError::Closed(_))
                && !telemetry.unavailable.swap(true, Ordering::Relaxed)
            {
                tracing::error!("Foundry shock projector channel closed. Tape recording continues.");
            }
            telemetry.record_drop(&error.into_inner());
        }
    }
}

/// Runs the live Sub-Second Dual-Venue Shock & Breaking-Injury RAPM Shadow Watcher
/// until SIGINT/SIGTERM or `--max-runtime-secs` (`0` = indefinite).
pub async fn run_subsecond_shock_watcher(
    client: &NbaMarketDataClient,
    config: &ShockWatchConfig,
) -> Result<ShockWatcherStatus> {
    let _writer_lock = StateDirWriterLock::try_acquire(&config.shock_dir)?;
    let rapm_table = RapmPlayerTable::load_verified(&config.rapm_table_path)?;
    let mut tape = ShockTapeWriter::open(&config.shock_dir)?;

    let resolved_bsky = resolve_bluesky_handles(&config.bluesky_handles).await?;
    let resolved_handle_labels: Vec<String> = resolved_bsky
        .iter()
        .map(|(h, did)| format!("{h}({did})"))
        .collect();

    let social_telemetry = Arc::new(SocialStreamTelemetry::default());
    let (social_tx, mut social_rx) = mpsc::channel::<IncomingSocialPost>(1_024);
    let bsky_task = spawn_bluesky_jetstream_task(
        resolved_bsky,
        social_tx.clone(),
        Arc::clone(&social_telemetry),
    );
    let x_stream_enabled = config.x_bearer_token.is_some();
    let x_task = config.x_bearer_token.clone().map(|tok| {
        spawn_x_filtered_stream_task(tok, social_tx.clone(), Arc::clone(&social_telemetry))
    });

    let poly_ws_connected = Arc::new(AtomicBool::new(false));
    let poly_ws_updates_total = Arc::new(AtomicU64::new(0));
    let (poly_tx, mut poly_rx) = mpsc::channel::<PolyWsEvent>(4_096);

    let mut games: HashMap<String, TrackedNbaGame> = HashMap::new();
    let mut token_to_game_side: HashMap<String, (String, bool)> = HashMap::new();
    let initial_discovered =
        fetch_discovered_games_snapshot(client, config.date_override.as_deref()).await;
    let mut subscribed_tokens = merge_discovered_games(initial_discovered, &mut games);
    for g in games.values() {
        token_to_game_side.insert(g.away_token_id.clone(), (g.poly_slug.clone(), true));
        token_to_game_side.insert(g.home_token_id.clone(), (g.poly_slug.clone(), false));
    }

    let mut poly_ws_generation = 1u64;
    let mut poly_ws_task = spawn_polymarket_ws_book_task(
        poly_ws_generation,
        subscribed_tokens.clone(),
        poly_tx.clone(),
        Arc::clone(&poly_ws_connected),
        Arc::clone(&poly_ws_updates_total),
    );
    let (disc_tx, mut disc_rx) = mpsc::channel::<DiscoveredGamesSnapshot>(4);
    let disc_task =
        spawn_game_discovery_task(client.clone(), config.date_override.clone(), disc_tx);
    let (kalshi_tx, mut kalshi_rx) = mpsc::channel::<(i64, KalshiFastQuoteMap)>(16);
    let kalshi_task = spawn_kalshi_poller_task(client.clone(), config.kalshi_poll_secs, kalshi_tx);

    let mut pending_markouts: Vec<PendingMarkout> = Vec::new();
    let mut seen_post_ids: VecDeque<String> = VecDeque::new();
    let mut seen_post_set: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut player_absence_history_by_game: HashMap<(String, String), Vec<PlayerAbsenceRecord>> =
        HashMap::new();
    let mut first_available_credited: std::collections::HashSet<(String, String)> =
        std::collections::HashSet::new();
    let mut kalshi_polls_total = 0u64;
    let mut shocks_detected_total = 0u64;
    let mut injury_signals_detected_total = 0u64;
    let mut shadow_actionable_snipes_total = 0u64;
    let mut overshoot_blocked_total = 0u64;
    let mut markouts_recorded_total = 0u64;

    let foundry_telemetry = Arc::new(ShockFoundryTelemetry::default());
    let foundry_push_enabled = config.foundry_config.is_some();
    let (foundry_tx, foundry_task) = match config.foundry_config.clone() {
        Some(fcfg) => {
            let (tx, rx) = mpsc::channel::<ShockFoundryPushEvent>(256);
            let handle = spawn_shock_foundry_pusher_task(
                fcfg,
                &config.shock_dir,
                rx,
                Arc::clone(&foundry_telemetry),
            )?;
            (Some(tx), Some(handle))
        }
        None => (None, None),
    };

    let (start_ms, _, _) = watcher_utc_now();
    let rev_prefix: String = config.source_revision.chars().take(12).collect();
    let session_id = format!("shock-session:{start_ms}:{rev_prefix}");

    // Register sub-second shock PlaybookProgram in MondayV3 asynchronously (non-blocking)
    let mut initial_underlyings: Vec<String> = games
        .values()
        .map(|g| {
            format!(
                "src:underlying:nba:{}:{}-{}",
                g.date_iso, g.away_team, g.home_team
            )
        })
        .collect();
    initial_underlyings.sort();
    initial_underlyings.dedup();
    enqueue_foundry_event(
        foundry_tx.as_ref(),
        &foundry_telemetry,
        ShockFoundryPushEvent::RegisterProgram {
            observed_utc_ms: start_ms,
            session_id: session_id.clone(),
            rapm_as_of_date: rapm_table.as_of_date.clone(),
            rapm_table_sha256: rapm_table.artifact_sha256.clone(),
            rapm_player_count: rapm_table.by_norm.len(),
            tracked_underlyings: initial_underlyings,
        },
    );

    // Append immutable session provenance record binding code revision, RAPM SHA-256, and thresholds
    tape.append(
        "session_start",
        start_ms,
        json!({
            "session_id": session_id,
            "source_revision": config.source_revision,
            "rapm_as_of_date": rapm_table.as_of_date,
            "rapm_table_sha256": rapm_table.artifact_sha256,
            "rapm_player_count": rapm_table.by_norm.len(),
            "kalshi_poll_secs": config.kalshi_poll_secs,
            "min_kalshi_shock_bps": config.min_kalshi_shock_bps,
            "shock_lookback_ms": config.shock_lookback_ms,
            "min_lag_net_edge_bps": config.min_lag_net_edge_bps,
            "min_rapm_net_edge_prob": config.min_rapm_net_edge_prob,
            "min_fillable_usd": config.min_fillable_usd,
            "tipoff_freeze_secs": config.tipoff_freeze_secs,
            "max_poly_ws_age_ms": config.max_poly_ws_age_ms,
            "bluesky_handles": resolved_handle_labels,
            "x_stream_enabled": x_stream_enabled,
        }),
    )
    .context("failed persisting session_start provenance record to shock_events.jsonl")?;

    let mut markout_tick = tokio::time::interval(Duration::from_secs(1));
    let mut heartbeat_tick = tokio::time::interval(Duration::from_secs(30));

    let status_path = config.shock_dir.join("shock_watcher_status.json");

    let build_status = |now_ms: i64,
                        games_map: &HashMap<String, TrackedNbaGame>,
                        last_sha: &str,
                        k_polls: u64,
                        shocks: u64,
                        inj: u64,
                        snipes: u64,
                        overshoots: u64,
                        markouts: u64,
                        pending_cnt: usize|
     -> ShockWatcherStatus {
        let active_pre = games_map
            .values()
            .filter(|g| g.is_pregame_eligible(now_ms, config.tipoff_freeze_secs))
            .count();
        let unavailable = foundry_telemetry.unavailable.load(Ordering::Relaxed);
        ShockWatcherStatus {
            schema_version: SHOCK_TAPE_SCHEMA_VERSION.to_owned(),
            execution_mode: EXECUTION_MODE.to_owned(),
            source_revision: config.source_revision.clone(),
            rapm_as_of_date: rapm_table.as_of_date.clone(),
            rapm_table_sha256: rapm_table.artifact_sha256.clone(),
            rapm_player_count: rapm_table.by_norm.len(),
            bluesky_handles: resolved_handle_labels.clone(),
            x_stream_enabled,
            poly_ws_connected: poly_ws_connected.load(Ordering::Relaxed),
            poly_ws_updates_total: poly_ws_updates_total.load(Ordering::Relaxed),
            kalshi_polls_total: k_polls,
            bluesky_ws_connected: social_telemetry.bluesky_connected.load(Ordering::Relaxed),
            bluesky_posts_total: social_telemetry.bluesky_posts_total.load(Ordering::Relaxed),
            x_stream_connected: social_telemetry.x_stream_connected.load(Ordering::Relaxed),
            x_posts_total: social_telemetry.x_posts_total.load(Ordering::Relaxed),
            tracked_games_total: games_map.len(),
            active_pregame_games: active_pre,
            shocks_detected_total: shocks,
            injury_signals_detected_total: inj,
            shadow_actionable_snipes_total: snipes,
            overshoot_blocked_total: overshoots,
            markouts_recorded_total: markouts,
            pending_markouts: pending_cnt,
            foundry_push_enabled: foundry_push_enabled && !unavailable,
            foundry_projection_retrying: !unavailable
                && foundry_telemetry.retrying.load(Ordering::Relaxed),
            foundry_projection_unavailable: unavailable,
            foundry_pushes_ok_total: foundry_telemetry.pushes_ok_total.load(Ordering::Relaxed),
            foundry_pushes_failed_total: foundry_telemetry
                .pushes_failed_total
                .load(Ordering::Relaxed),
            foundry_events_dropped_total: foundry_telemetry
                .events_dropped_total
                .load(Ordering::Relaxed),
            last_record_sha256: last_sha.to_owned(),
            last_heartbeat_utc_ms: now_ms,
        }
    };

    println!(
        "NBA Sub-Second Shock & Breaking-Injury Shadow Watcher started | mode={EXECUTION_MODE} | rapm_players={} (sha={}) | tracked_games={} | bsky_dids={} | x_stream={x_stream_enabled}",
        rapm_table.by_norm.len(),
        &rapm_table.artifact_sha256[..16],
        games.len(),
        resolved_handle_labels.len(),
    );

    let mut fatal_persistence_err: Option<anyhow::Error> = None;
    let mut last_game_frame_ms = None;

    loop {
        let (loop_now_ms, _, _) = watcher_utc_now();
        if config.max_runtime_secs > 0
            && (loop_now_ms - start_ms) >= (config.max_runtime_secs as i64) * 1_000
        {
            break;
        }

        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                eprintln!("Received shutdown signal; flushing shock watcher status.");
                break;
            }
            Some(ws_ev) = poly_rx.recv() => {
                if ws_ev.generation() != poly_ws_generation {
                    continue;
                }
                match ws_ev {
                    PolyWsEvent::BookSnapshot {
                        token_id,
                        book,
                        received_utc_ms,
                        ..
                    } => {
                        if let Some((slug, is_away)) = token_to_game_side.get(&token_id) {
                            if let Some(g) = games.get_mut(slug) {
                                if *is_away {
                                    g.away_book = book;
                                    g.away_ws_updated_ms = Some(received_utc_ms);
                                } else {
                                    g.home_book = book;
                                    g.home_ws_updated_ms = Some(received_utc_ms);
                                }
                            }
                        }
                    }
                    PolyWsEvent::InvalidateToken { token_id, .. } => {
                        apply_poly_ws_invalidation(&mut games, &token_to_game_side, Some(&token_id));
                    }
                    PolyWsEvent::InvalidateAll { .. } => {
                        apply_poly_ws_invalidation(&mut games, &token_to_game_side, None);
                    }
                }
            }
            // After a game checkpoint, wait for a new tick before dequeuing another post. Feeds stay
            // selectable and the original post receipt time remains on the tape.
            _ = tokio::time::sleep(Duration::from_millis(1)), if last_game_frame_ms == Some(loop_now_ms) => {}
            Some(post) = social_rx.recv(), if last_game_frame_ms != Some(loop_now_ms) => {
                if !seen_post_set.insert(post.post_id.clone()) {
                    continue;
                }
                seen_post_ids.push_back(post.post_id.clone());
                while seen_post_ids.len() > 4_096 {
                    if let Some(oldest) = seen_post_ids.pop_front() {
                        seen_post_set.remove(&oldest);
                    }
                }
                let (now_ms, _, _) = watcher_utc_now();
                let parsed_events = parse_breaking_nba_post(&post, &rapm_table);
                let mut injuries_by_game = std::collections::BTreeMap::<String, Vec<InjurySignal>>::new();
                for ev in parsed_events {
                    injury_signals_detected_total += 1;
                    let matching_slug = select_matching_pregame_slug(
                        &games,
                        &ev,
                        now_ms,
                        config.tipoff_freeze_secs,
                    );

                    let ts_mark = post.created_utc_ms.min(now_ms);
                    let stale_backfill = is_backfill_stale_post(post.created_utc_ms, now_ms);
                    let superseded_out_of_order = matching_slug.as_ref().is_some_and(|slug| {
                        is_superseded_by_newer_record(
                            player_absence_history_by_game
                                .get(&(slug.clone(), ev.player_norm.clone()))
                                .map(Vec::as_slice),
                            ts_mark,
                        )
                    });
                    let decision = if stale_backfill || superseded_out_of_order {
                        None
                    } else {
                        matching_slug.as_deref().and_then(|slug| {
                            let g = games.get(slug)?;
                            let (anchor_ts_ms, raw_away_anchor) =
                                g.pre_shock_away_anchor_prob(now_ms, config.max_poly_ws_age_ms)?;
                            let away_anchor = adjust_away_anchor_for_other_post_anchor_injuries(
                                &PostAnchorAdjustInput {
                                    raw_away_anchor_prob: raw_away_anchor,
                                    all_histories: &player_absence_history_by_game,
                                    poly_slug: slug,
                                    exclude_player_norm: &ev.player_norm,
                                    away_team: &g.away_team,
                                    home_team: &g.home_team,
                                    anchor_ts_ms,
                                    now_utc_ms: now_ms,
                                },
                            );
                            let key = (slug.to_owned(), ev.player_norm.clone());
                            let hist = player_absence_history_by_game
                                .get(&key)
                                .map(Vec::as_slice);
                            let already_credited_avail = first_available_credited.contains(&key);
                            let prior_w_at_anchor = absence_weight_at_anchor(
                                hist,
                                anchor_ts_ms,
                                ev.status,
                                already_credited_avail,
                            );
                            let away_ws_age = g.away_ws_updated_ms.map(|t| (now_ms - t).max(0));
                            let home_ws_age = g.home_ws_updated_ms.map(|t| (now_ms - t).max(0));
                            evaluate_injury_repricing(&InjuryRepricingInput {
                                event: &ev,
                                away_team: &g.away_team,
                                home_team: &g.home_team,
                                away_anchor_prob: away_anchor,
                                away_book: &g.away_book,
                                home_book: &g.home_book,
                                away_ws_age_ms: away_ws_age,
                                home_ws_age_ms: home_ws_age,
                                max_poly_ws_age_ms: config.max_poly_ws_age_ms,
                                kalshi_away_mid: g.latest_kalshi_away_mid(),
                                kalshi_home_mid: g.latest_kalshi_home_mid(),
                                prior_absence_weight: prior_w_at_anchor,
                                min_net_edge_prob: config.min_rapm_net_edge_prob,
                                min_fillable_usd: config.min_fillable_usd,
                            })
                        })
                    };

                    if let Some(ref slug) = matching_slug {
                        let key = (slug.clone(), ev.player_norm.clone());
                        if !superseded_out_of_order && matches!(ev.status, InjuryStatus::Available) {
                            first_available_credited.insert(key.clone());
                        }
                        let hist = player_absence_history_by_game.entry(key).or_default();
                        record_player_absence_transition(
                            hist,
                            ts_mark,
                            &ev.team_abbr,
                            ev.out_logit_shift,
                            ev.absence_weight,
                        );
                    }

                    let mut injury_ev_id_opt: Option<String> = None;
                    if let Some(ref dec) = decision {
                        match dec.verdict {
                            ShadowSnipeVerdict::ActionableShadowSnipe => {
                                shadow_actionable_snipes_total += 1;
                            }
                            ShadowSnipeVerdict::OvershootBlocked => {
                                overshoot_blocked_total += 1;
                            }
                            ShadowSnipeVerdict::InsufficientEdgeOrDepth => {}
                        }
                        if dec.delta_absence_weight.abs() >= 0.05 {
                            if let Some(ref slug) = matching_slug {
                                let ev_id = format!("injury:{}:{}:{now_ms}", ev.player_norm, ev.team_abbr);
                                injury_ev_id_opt = Some(ev_id.clone());
                                for &h_secs in DEFAULT_MARKOUT_HORIZONS_SECS {
                                    pending_markouts.push(PendingMarkout {
                                        actionable: dec.verdict == ShadowSnipeVerdict::ActionableShadowSnipe,
                                        parent_event_id: ev_id.clone(),
                                        parent_kind: "breaking_injury_rapm_signal".to_owned(),
                                        poly_slug: slug.clone(),
                                        beneficiary_team: dec.beneficiary_team.clone(),
                                        trigger_utc_ms: now_ms,
                                        horizon_secs: h_secs,
                                        due_utc_ms: now_ms + h_secs * 1_000,
                                        trigger_poly_ask: dec.poly_best_ask,
                                        trigger_kalshi_mid: dec.kalshi_beneficiary_mid,
                                    });
                                }
                            }
                        }
                    }

                    let payload = json!({
                        "session_id": session_id,
                        "backfill_stale_post": stale_backfill,
                        "superseded_out_of_order": superseded_out_of_order,
                        "event": ev,
                        "matched_poly_slug": matching_slug,
                        "repricing_decision": decision,
                    });
                    let tape_rec = match tape.append("breaking_injury_rapm_signal", now_ms, payload) {
                        Ok(r) => r,
                        Err(err) => {
                            fatal_persistence_err = Some(
                                err.context("failed persisting breaking_injury_rapm_signal to shock_events.jsonl"),
                            );
                            break;
                        }
                    };
                    if let (Some(slug), Some(dec), Some(ev_id)) = (
                        matching_slug.as_deref(),
                        decision.as_ref(),
                        injury_ev_id_opt,
                    ) {
                        injuries_by_game.entry(slug.to_owned()).or_default().push(InjurySignal {
                            event_id: ev_id,
                            record_sha256: tape_rec.record_sha256,
                            event: ev.clone(),
                            decision: dec.clone(),
                        });
                    }
                    println!(
                        "[INJURY] {} ({}) {:?} rapm={:+.2} shift={:.3} | slug={:?} | verdict={:?}",
                        ev.display_name,
                        ev.team_abbr,
                        ev.status,
                        ev.rapm_per48,
                        ev.out_logit_shift,
                        matching_slug,
                        decision.as_ref().map(|d| d.verdict),
                    );
                }
                if !injuries_by_game.is_empty() {
                    last_game_frame_ms = Some(now_ms);
                }
                for (slug, signals) in injuries_by_game {
                    // All records are on tape. Retain mixed observations for the optional veto.
                    if !signals.iter().any(|s| s.decision.verdict == ShadowSnipeVerdict::ActionableShadowSnipe) {
                        continue;
                    }
                    if let Some(g) = games.get(&slug) {
                        enqueue_foundry_event(
                            foundry_tx.as_ref(),
                            &foundry_telemetry,
                            ShockFoundryPushEvent::BreakingInjurySignals {
                                signals,
                                observed_utc_ms: now_ms,
                                date_iso: g.date_iso.clone(),
                                poly_slug: g.poly_slug.clone(),
                                away_team: g.away_team.clone(),
                                home_team: g.home_team.clone(),
                                rapm_table_sha256: rapm_table.artifact_sha256.clone(),
                            },
                        );
                    }
                }
                if fatal_persistence_err.is_some() {
                    break;
                }
            }
            Some((now_ms, quotes)) = kalshi_rx.recv() => {
                kalshi_polls_total += 1;
                let shock_params = CrossVenueShockParams {
                    min_kalshi_shock_bps: config.min_kalshi_shock_bps,
                    shock_lookback_ms: config.shock_lookback_ms,
                    min_lag_net_edge_bps: config.min_lag_net_edge_bps,
                    min_fillable_usd: config.min_fillable_usd,
                    tipoff_freeze_secs: config.tipoff_freeze_secs,
                    max_poly_ws_age_ms: config.max_poly_ws_age_ms,
                };
                for g in games.values_mut() {
                    let key = (g.date_iso.clone(), g.away_team.clone(), g.home_team.clone());
                    if let Some((ev_ticker, away_mid, home_mid)) = quotes.get(&key) {
                        g.kalshi_event_ticker = Some(ev_ticker.clone());
                        g.push_kalshi_sample(now_ms, *away_mid, *home_mid);
                    }
                    if let Some(shock) = evaluate_cross_venue_shock(g, now_ms, &shock_params) {
                        g.last_shock_trigger_ms = Some(now_ms);
                        // Kalshi carries its own acquisition timestamp, which may predate this loop.
                        last_game_frame_ms = last_game_frame_ms.max(Some(now_ms));
                        shocks_detected_total += 1;
                        match shock.verdict {
                            ShadowSnipeVerdict::ActionableShadowSnipe => {
                                shadow_actionable_snipes_total += 1;
                            }
                            ShadowSnipeVerdict::OvershootBlocked => {
                                overshoot_blocked_total += 1;
                            }
                            ShadowSnipeVerdict::InsufficientEdgeOrDepth => {}
                        }
                        for &h_secs in DEFAULT_MARKOUT_HORIZONS_SECS {
                            pending_markouts.push(PendingMarkout {
                                actionable: shock.verdict == ShadowSnipeVerdict::ActionableShadowSnipe,
                                parent_event_id: shock.event_id.clone(),
                                parent_kind: "cross_venue_shock".to_owned(),
                                poly_slug: shock.poly_slug.clone(),
                                beneficiary_team: shock.rising_team.clone(),
                                trigger_utc_ms: now_ms,
                                horizon_secs: h_secs,
                                due_utc_ms: now_ms + h_secs * 1_000,
                                trigger_poly_ask: shock.poly_best_ask,
                                trigger_kalshi_mid: Some(shock.kalshi_now_mid),
                            });
                        }
                        let payload = match serde_json::to_value(&shock) {
                            Ok(mut v) => {
                                if let Some(obj) = v.as_object_mut() {
                                    obj.insert("session_id".to_owned(), json!(session_id));
                                }
                                v
                            }
                            Err(err) => {
                                fatal_persistence_err = Some(
                                    anyhow::Error::from(err)
                                        .context("failed serializing cross_venue_shock"),
                                );
                                break;
                            }
                        };
                        let shock_rec = match tape.append("cross_venue_shock", now_ms, payload) {
                            Ok(r) => r,
                            Err(err) => {
                                fatal_persistence_err = Some(
                                    err.context("failed persisting cross_venue_shock to shock_events.jsonl"),
                                );
                                break;
                            }
                        };
                        if shock.verdict == ShadowSnipeVerdict::ActionableShadowSnipe {
                            enqueue_foundry_event(
                                foundry_tx.as_ref(),
                                &foundry_telemetry,
                                ShockFoundryPushEvent::CrossVenueShock {
                                    record_sha256: shock_rec.record_sha256,
                                    observed_utc_ms: now_ms,
                                    date_iso: g.date_iso.clone(),
                                    rapm_table_sha256: rapm_table.artifact_sha256.clone(),
                                    signal: Box::new(shock.clone()),
                                },
                            );
                        }
                        println!(
                            "[SHOCK] {} rising={} kalshi_delta={:+.0}bps poly_ask={:?} net_edge={:?} verdict={:?}",
                            shock.poly_slug,
                            shock.rising_team,
                            shock.kalshi_delta_bps,
                            shock.poly_best_ask,
                            shock.net_lag_edge_bps,
                            shock.verdict,
                        );
                    }
                }
                if fatal_persistence_err.is_some() {
                    break;
                }
            }
            _ = markout_tick.tick() => {
                let (now_ms, _, _) = watcher_utc_now();
                let mut still_pending = Vec::with_capacity(pending_markouts.len());
                let mut idx = 0usize;
                while idx < pending_markouts.len() {
                    if now_ms < pending_markouts[idx].due_utc_ms {
                        still_pending.push(pending_markouts[idx].clone());
                        idx += 1;
                        continue;
                    }
                    let pm = &pending_markouts[idx];
                    let sample = build_fresh_markout_sample(
                        &MarkoutSampleInput {
                            session_id: &session_id,
                            parent_event_id: &pm.parent_event_id,
                            parent_kind: &pm.parent_kind,
                            poly_slug: &pm.poly_slug,
                            beneficiary_team: &pm.beneficiary_team,
                            trigger_utc_ms: pm.trigger_utc_ms,
                            horizon_secs: pm.horizon_secs,
                            captured_utc_ms: now_ms,
                            trigger_poly_ask: pm.trigger_poly_ask,
                            trigger_kalshi_mid: pm.trigger_kalshi_mid,
                        },
                        games.get(&pm.poly_slug),
                        config.max_poly_ws_age_ms,
                        MAX_MARKOUT_KALSHI_AGE_MS,
                    );
                    let payload = match serde_json::to_value(&sample) {
                        Ok(v) => v,
                        Err(err) => {
                            fatal_persistence_err = Some(
                                anyhow::Error::from(err)
                                    .context("failed serializing markout_sample"),
                            );
                            still_pending.extend(pending_markouts[idx..].iter().cloned());
                            break;
                        }
                    };
                    let mk_rec = match tape.append("markout_sample", now_ms, payload) {
                        Ok(r) => r,
                        Err(err) => {
                            fatal_persistence_err = Some(
                                err.context("failed persisting markout_sample to shock_events.jsonl"),
                            );
                            still_pending.extend(pending_markouts[idx..].iter().cloned());
                            break;
                        }
                    };
                    if pm.actionable {
                        enqueue_foundry_event(
                            foundry_tx.as_ref(),
                            &foundry_telemetry,
                            ShockFoundryPushEvent::MarkoutUpdate {
                                record_sha256: mk_rec.record_sha256,
                                sample: Box::new(sample),
                            },
                        );
                    }
                    markouts_recorded_total += 1;
                    idx += 1;
                }
                pending_markouts = still_pending;
                if fatal_persistence_err.is_some() {
                    break;
                }
            }
            Some(discovered) = disc_rx.recv() => {
                let new_tokens = merge_discovered_games(discovered, &mut games);
                token_to_game_side.clear();
                for g in games.values() {
                    token_to_game_side.insert(g.away_token_id.clone(), (g.poly_slug.clone(), true));
                    token_to_game_side.insert(g.home_token_id.clone(), (g.poly_slug.clone(), false));
                }
                // Prune player absence cache for settled/removed games
                player_absence_history_by_game.retain(|(slug, _), _| games.contains_key(slug));
                first_available_credited.retain(|(slug, _)| games.contains_key(slug));
                if new_tokens != subscribed_tokens {
                    poly_ws_task.abort();
                    poly_ws_generation = poly_ws_generation.saturating_add(1);
                    poly_ws_connected.store(false, Ordering::Relaxed);
                    apply_poly_ws_invalidation(&mut games, &token_to_game_side, None);
                    subscribed_tokens = new_tokens;
                    poly_ws_task = spawn_polymarket_ws_book_task(
                        poly_ws_generation,
                        subscribed_tokens.clone(),
                        poly_tx.clone(),
                        Arc::clone(&poly_ws_connected),
                        Arc::clone(&poly_ws_updates_total),
                    );
                    let (now_ms, _, _) = watcher_utc_now();
                    let mut refreshed_underlyings: Vec<String> = games
                        .values()
                        .map(|g| {
                            format!(
                                "src:underlying:nba:{}:{}-{}",
                                g.date_iso, g.away_team, g.home_team
                            )
                        })
                        .collect();
                    refreshed_underlyings.sort();
                    refreshed_underlyings.dedup();
                    enqueue_foundry_event(
                        foundry_tx.as_ref(),
                        &foundry_telemetry,
                        ShockFoundryPushEvent::RegisterProgram {
                            observed_utc_ms: now_ms,
                            session_id: session_id.clone(),
                            rapm_as_of_date: rapm_table.as_of_date.clone(),
                            rapm_table_sha256: rapm_table.artifact_sha256.clone(),
                            rapm_player_count: rapm_table.by_norm.len(),
                            tracked_underlyings: refreshed_underlyings,
                        },
                    );
                }
            }
            _ = heartbeat_tick.tick() => {
                let (now_ms, _, _) = watcher_utc_now();
                let st = build_status(
                    now_ms,
                    &games,
                    tape.last_sha256(),
                    kalshi_polls_total,
                    shocks_detected_total,
                    injury_signals_detected_total,
                    shadow_actionable_snipes_total,
                    overshoot_blocked_total,
                    markouts_recorded_total,
                    pending_markouts.len(),
                );
                if let Err(err) = write_json_atomic(&status_path, &st, WritePolicy::default()) {
                    tracing::warn!(error = %err, "Failed writing shock_watcher_status.json heartbeat");
                }
            }
        }
    }

    poly_ws_task.abort();
    disc_task.abort();
    kalshi_task.abort();
    bsky_task.abort();
    if let Some(xt) = x_task {
        xt.abort();
    }
    // Gracefully drain queued Foundry Ontology pushes on clean shutdown (bounded 15s timeout)
    drop(foundry_tx);
    if let Some(mut ft) = foundry_task {
        if tokio::time::timeout(Duration::from_secs(15), &mut ft)
            .await
            .is_err()
        {
            // Never detach a writer past the lifetime of the shock directory lock.
            ft.abort();
            let _ = ft.await;
        }
    }

    if let Some(err) = fatal_persistence_err {
        return Err(err);
    }

    let (end_ms, _, _) = watcher_utc_now();
    let final_status = build_status(
        end_ms,
        &games,
        tape.last_sha256(),
        kalshi_polls_total,
        shocks_detected_total,
        injury_signals_detected_total,
        shadow_actionable_snipes_total,
        overshoot_blocked_total,
        markouts_recorded_total,
        pending_markouts.len(),
    );
    write_json_atomic(&status_path, &final_status, WritePolicy::default())
        .with_context(|| format!("failed writing final status {}", status_path.display()))?;
    Ok(final_status)
}
