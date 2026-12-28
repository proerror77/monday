//! Pure-Rust `MondayV3 3.8.0` stream projector, Research ETL Shadow boundary isolator,
//! TimeSeries sync, key-scoped chunked `RelateV3DomainRecords` linker, and live
//! `ScanCrossVenuePredictionOpportunities` + `EvaluateSportsInPlayReversal` Ontology reasoning.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use chrono::{DateTime, Utc};
use hft_fs_safety::{write_json_atomic, WritePolicy};
use reqwest::{redirect, Client, Url};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use uuid::Uuid;

use super::inplay_ontology::OntologyAdjudicatedInPlayDecision;
use super::ledger::{FilledShadowPosition, ScanFrame, ShadowLedger};
use super::spec::{sha256_jcs_value, ClockSafetyWindow, ExecutionAction, SPEC_VERSION};

pub const DEFAULT_MAX_STALE_MS: i64 = 15 * 60 * 1_000;
pub const ONTOLOGY_VERSION: &str = "3.8.0";
pub const SHADOW_ETL_SCHEMA_VERSION: &str = "monday.shadow_etl_snapshot.v1";
pub const STREAM_NAME: &str = "nba-cross-market-rust-v370";
const RELATE_KEY_CHUNK_SIZE: usize = 16;

/// Simulated Shadow/Paper sources that MUST NEVER be written into live `MondayV3` Ontology;
/// they are strictly isolated into local append-only Research ETL (`monday.shadow_etl_snapshot.v1`).
pub const FORBIDDEN_LIVE_SHADOW_SOURCES: &[&str] = &[
    "ExecutionReceiptSource",
    "PortfolioSource",
    "MarginAccountSource",
    "BalanceSource",
    "TradingMandateSource",
    "ExecutionTelemetrySource",
];

pub const FORBIDDEN_LIVE_SHADOW_OBJECT_TYPES: &[&str] = &[
    "ExecutionReceipt",
    "Portfolio",
    "MarginAccount",
    "Balance",
    "TradingMandate",
    "ExecutionTelemetry",
];

pub const NBA_ADDRESSED_DIRECTIVES: &[&str] = &[
    "gov:dir:polymarket-v2-taker-fee-dominates-quiet-1c-nba-spread",
    "gov:dir:mute-stale-bpi-when-team-injuries-exceed-opponent",
    "gov:dir:cancel-passive-prediction-makers-60s-before-tipoff",
    "gov:dir:nba-pregame-t3m-static-taker-falsified",
    "gov:dir:nba-inplay-halftime-stern-taker-falsified",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamBatchSpec {
    pub source: &'static str,
    pub rows: Vec<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TimeSeriesPointSpec {
    pub sync: &'static str,
    pub datasource: &'static str,
    pub series_id: String,
    pub ts: String,
    pub value: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelateTypePlan {
    pub domain: &'static str,
    pub object_type: &'static str,
    pub object_ids: Vec<String>,
    pub relation_names: Option<Vec<&'static str>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuiltMondayV3Projection {
    pub ontology_version: &'static str,
    pub observed_iso: String,
    pub now_iso: String,
    pub frame_sha256: String,
    pub program_id: String,
    pub mandate_id: String,
    pub portfolio_id: String,
    pub receipt_id: String,
    pub telemetry_id: String,
    pub game_count: usize,
    pub actionable_signals: usize,
    pub open_makers_count: usize,
    pub filled_count: usize,
    /// Live `MondayV3 3.7.0` Ontology batches ONLY (9 real market/program/opportunity sources).
    pub ordered_batches: Vec<StreamBatchSpec>,
    /// Isolated Shadow/Paper Research ETL batches ONLY (6 simulated account/balance/mandate/telemetry sources).
    pub shadow_etl_batches: Vec<StreamBatchSpec>,
    /// Real market `TimeSeries` points (`market-mid-price` on `MarketSource`).
    pub time_series_points: Vec<TimeSeriesPointSpec>,
    /// Isolated Shadow `TimeSeries` points (`portfolio-equity-usd`, `mandate-net-bps`).
    pub shadow_time_series_points: Vec<TimeSeriesPointSpec>,
    pub relate_plans: Vec<RelateTypePlan>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShadowEtlReceipt {
    pub schema_version: &'static str,
    pub sink: &'static str,
    pub ontology_write_blocked: bool,
    pub stream: &'static str,
    pub snapshot_digest: String,
    pub snapshot_path: PathBuf,
    pub ledger_path: PathBuf,
    pub redirected_source_count: usize,
    pub total_rows: usize,
    pub time_series_point_count: usize,
}

#[derive(Debug, Clone)]
pub struct FoundryTargetConfig {
    pub foundry_url: String,
    pub bearer_token: String,
    pub organization: String,
    pub ontology: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubmittedBatchReceipt {
    pub source: String,
    pub row_count: usize,
    pub tx_id: String,
    pub final_state: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FoundryPushReceipt {
    pub ontology: String,
    pub organization: String,
    pub observed_iso: String,
    pub frame_sha256: String,
    pub submitted_batches: Vec<SubmittedBatchReceipt>,
    pub time_series_ingested: usize,
    pub relate_chunks_applied: usize,
    pub live_engine_scan: Value,
    #[serde(default)]
    pub ontology_inplay_decisions: Vec<OntologyAdjudicatedInPlayDecision>,
}

pub struct ProjectionBuildInput<'a> {
    pub frame: &'a ScanFrame,
    pub ledger: &'a ShadowLedger,
    pub frame_count: usize,
    pub code_digest: &'a str,
    pub now_utc_ms: i64,
    pub max_stale_ms: i64,
}

fn dec_unsigned(v: f64) -> String {
    let clamped = if v.is_finite() { v.max(0.0) } else { 0.0 };
    format_trimmed_decimal(clamped, 6)
}

fn dec_signed(v: f64) -> String {
    let clean = if v.is_finite() { v } else { 0.0 };
    format_trimmed_decimal(clean, 6)
}

fn format_trimmed_decimal(v: f64, places: usize) -> String {
    let raw = format!("{v:.places$}");
    if !raw.contains('.') {
        return raw;
    }
    let trimmed = raw.trim_end_matches('0').trim_end_matches('.');
    if trimmed.is_empty() || trimmed == "-0" {
        "0".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn utc_ms_to_rfc3339_millis(ms: i64) -> Result<String> {
    let dt: DateTime<Utc> = DateTime::from_timestamp_millis(ms)
        .ok_or_else(|| anyhow::anyhow!("Invalid UTC timestamp ms: {ms}"))?;
    Ok(dt.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
}

fn is_hex64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Projects a verified `ScanFrame` + `ShadowLedger` into `MondayV3 3.5.9` stream batches,
/// native TimeSeries points, and key-scoped `RelateV3DomainRecords` plans.
pub fn build_monday_v3_batches(
    input: &ProjectionBuildInput<'_>,
) -> Result<BuiltMondayV3Projection> {
    let frame = input.frame;
    if frame.spec_version != SPEC_VERSION {
        bail!(
            "Unsupported NBA snapshot spec_version '{}': expected '{}'",
            frame.spec_version,
            SPEC_VERSION
        );
    }
    if !is_hex64(&frame.frame_sha256) || !is_hex64(&frame.spec_sha256) {
        bail!("Invalid frame_sha256 or spec_sha256 in ScanFrame");
    }
    let age_ms = input.now_utc_ms - frame.captured_utc_ms;
    if age_ms < -60_000 {
        bail!("NBA snapshot captured_utc_ms is >60s in the future ({age_ms}ms)");
    }
    if age_ms > input.max_stale_ms {
        bail!("NBA snapshot stale ({age_ms}ms > {}ms)", input.max_stale_ms);
    }

    let now_iso = utc_ms_to_rfc3339_millis(input.now_utc_ms)?;
    let observed_iso = utc_ms_to_rfc3339_millis(frame.captured_utc_ms)?;
    let year_month = observed_iso[0..7].to_owned();
    let hour_bucket = observed_iso[0..13].to_owned();
    if !is_hex64(input.code_digest) {
        bail!(
            "ProjectionBuildInput.code_digest must be a verified 64-char hex SHA-256 digest, got '{}'",
            input.code_digest
        );
    }
    let code_digest = input.code_digest.to_ascii_lowercase();

    let venues = vec![
        json!({
            "key": "src:market:polymarket",
            "properties": {
                "title": "Polymarket Protocol V2 CLOB (Polygon)",
                "venueCode": "polymarket",
                "kind": "prediction_clob",
                "exchangeModel": "hybrid",
                "timeRegime": "continuous_clob",
                "capabilities": {
                    "supportsPostOnly": true,
                    "supportsNativeModify": false,
                    "supportsBatchOrders": true,
                    "canCancelByClientId": true,
                    "supportsAtomicBundle": false,
                    "supportsCtfSplitMerge": true,
                    "clientOrderIdMaxLen": 64
                },
                "networkFamily": "evm",
                "chainId": "eip155:137",
                "settlementChainId": "eip155:137",
                "settlementModel": "on_chain",
                "custodyModel": "self_custody",
                "rulesVersion": "clob-v2",
                "status": "active"
            }
        }),
        json!({
            "key": "src:market:kalshi",
            "properties": {
                "title": "Kalshi CFTC Regulated Event Exchange",
                "venueCode": "kalshi",
                "kind": "prediction_clob",
                "exchangeModel": "cex",
                "timeRegime": "continuous_clob",
                "capabilities": {
                    "supportsPostOnly": true,
                    "supportsNativeModify": true,
                    "supportsBatchOrders": true,
                    "canCancelByClientId": true,
                    "supportsAtomicBundle": false,
                    "supportsCtfSplitMerge": false,
                    "clientOrderIdMaxLen": 64
                },
                "settlementModel": "clearing",
                "custodyModel": "custodial",
                "rulesVersion": "trade-api-v2",
                "status": "active"
            }
        }),
        json!({
            "key": "src:market:sportsbook-consensus",
            "properties": {
                "title": "Regulated Sportsbook Vig-Free Consensus Anchor",
                "venueCode": "sportsbook-consensus",
                "kind": "broker",
                "exchangeModel": "cex",
                "timeRegime": "continuous_clob",
                "capabilities": {
                    "supportsPostOnly": false,
                    "supportsBatchOrders": false
                },
                "settlementModel": "internal_ledger",
                "custodyModel": "custodial",
                "rulesVersion": "devig-moneyline-v1",
                "status": "active"
            }
        }),
    ];

    let mut underlyings = vec![
        json!({
            "key": "src:underlying:USDC",
            "properties": {
                "title": "USD Coin (USDC)",
                "symbol": "USDC",
                "kind": "crypto_asset",
                "assetClass": "crypto"
            }
        }),
        json!({
            "key": "src:underlying:USD",
            "properties": {
                "title": "US Dollar (USD)",
                "symbol": "USD",
                "kind": "fiat",
                "assetClass": "fiat"
            }
        }),
    ];

    let settlement_unit_ids = vec![
        "src:unit:USDC-POLYGON".to_owned(),
        "src:unit:USD-KALSHI".to_owned(),
    ];
    let settlement_units = vec![
        json!({
            "key": "src:unit:USDC-POLYGON",
            "properties": {
                "title": "Polygon PoS USDC / CTF Collateral",
                "underlyingRef": "src:underlying:USDC",
                "custodyModel": "ctf_conditional_token",
                "chainId": "eip155:137",
                "contractAddress": "0x2791Bca1f2de4661ED88A30C99A7a9449Aa84174",
                "decimals": 6
            }
        }),
        json!({
            "key": "src:unit:USD-KALSHI",
            "properties": {
                "title": "Kalshi Regulated Clearing USD",
                "underlyingRef": "src:underlying:USD",
                "custodyVenueRef": "src:market:kalshi",
                "custodyModel": "cex_ledger",
                "decimals": 2
            }
        }),
    ];

    let program_id = format!("src:program:nba-cross-market-l2-v1:{year_month}");
    let portfolio_id = "src:portfolio:nba-cross-market-shadow".to_owned();
    let account_id = "src:account:polymarket:nba-cross-market-shadow".to_owned();
    let balance_id = "src:balance:polymarket:nba-cross-market-shadow:USDC".to_owned();
    let mandate_id = format!("src:mandate:nba-cross-market-shadow:{year_month}");
    let receipt_id = format!("src:receipt:nba-cross-market:{hour_bucket}");
    let telemetry_id = format!("src:telemetry:nba-cross-market:{hour_bucket}");

    let mut instruments = Vec::new();
    let mut instrument_ids = Vec::new();
    let mut markets = Vec::new();
    let mut market_ids = Vec::new();
    let mut regimes = Vec::new();
    let mut regime_ids = Vec::new();
    let mut opportunities = Vec::new();
    let mut opportunity_ids = Vec::new();
    let mut opportunity_legs = Vec::new();
    let mut opportunity_leg_ids = Vec::new();
    let mut target_market_refs = Vec::new();
    let mut target_underlying_refs = Vec::new();
    let mut time_series_points = Vec::new();
    let mut actionable_signals = 0usize;

    for g in &frame.games {
        let date_iso = &g.date_iso;
        let date_compact = date_iso.replace('-', "");
        let pair_key = format!("{}-{}", g.away_team, g.home_team);
        let underlying_id = format!("src:underlying:nba:{date_iso}:{pair_key}");
        target_underlying_refs.push(underlying_id.clone());

        let mut underlying_props = Map::new();
        underlying_props.insert(
            "title".to_owned(),
            json!(format!(
                "NBA {date_iso} {} @ {} Official Game Winner",
                g.away_team, g.home_team
            )),
        );
        underlying_props.insert(
            "symbol".to_owned(),
            json!(format!("NBA-{date_compact}-{pair_key}")),
        );
        underlying_props.insert("kind".to_owned(), json!("world_event"));
        underlying_props.insert("assetClass".to_owned(), json!("prediction_market"));
        underlying_props.insert(
            "eventOutcomeSpace".to_owned(),
            json!([g.away_team, g.home_team]),
        );
        if let Some(ref cp) = g.event_checkpoint {
            underlying_props.insert("eventCheckpoint".to_owned(), serde_json::to_value(cp)?);
        }
        underlyings.push(json!({
            "key": underlying_id,
            "properties": Value::Object(underlying_props),
        }));

        let away_inst_id = format!("src:instrument:nba:{date_iso}:{pair_key}:{}", g.away_team);
        let home_inst_id = format!("src:instrument:nba:{date_iso}:{pair_key}:{}", g.home_team);
        let rule_risk = if g.rule_verdict.passed { "low" } else { "high" };
        let away_valid_mid = match (g.away_report.poly_best_bid, g.away_report.poly_best_ask) {
            (Some(b), Some(a)) if a > b && b > 0.0 && a < 1.0 => {
                Some(g.away_report.poly_mid.unwrap_or(0.5 * (b + a)))
            }
            _ => None,
        };
        let home_valid_mid = match (g.home_report.poly_best_bid, g.home_report.poly_best_ask) {
            (Some(b), Some(a)) if a > b && b > 0.0 && a < 1.0 => {
                Some(g.home_report.poly_mid.unwrap_or(0.5 * (b + a)))
            }
            _ => None,
        };
        let poly_mid_sum_opt = match (away_valid_mid, home_valid_mid) {
            (Some(a), Some(h)) => Some(round4(a + h)),
            _ => None,
        };

        let sides = [
            (
                &g.away_team,
                &g.away_report,
                &away_inst_id,
                &home_inst_id,
                away_valid_mid,
                g.kalshi_away_rules_text.as_deref(),
            ),
            (
                &g.home_team,
                &g.home_report,
                &home_inst_id,
                &away_inst_id,
                home_valid_mid,
                g.kalshi_home_rules_text.as_deref(),
            ),
        ];

        for (team, side, inst_id, peer_inst_id, valid_poly_mid, side_kalshi_rules) in sides {
            let rules_digest = sha256_jcs_value(&json!({
                "kalshi_outcome_rules": side_kalshi_rules,
                "outcome_team": team,
                "polymarket_description": g.poly_rules_text,
                "rules_verdict_sha256": g.rule_verdict.rules_sha256,
            }));
            let is_venue_settled = g.poly_venue_settled;
            let inst_status = if is_venue_settled {
                "settled"
            } else if !g.poly_accepting_orders {
                "halted"
            } else {
                "trading"
            };
            instrument_ids.push(inst_id.clone());
            instruments.push(json!({
                "key": inst_id,
                "properties": {
                    "title": format!("NBA {date_iso} {}@{} — {team} Wins (Incl. OT)", g.away_team, g.home_team),
                    "underlyingRef": underlying_id,
                    "quoteUnderlyingRef": "src:underlying:USD",
                    "parityPeerRefs": [peer_inst_id],
                    "productKind": "prediction_outcome",
                    "payoffShape": "binary_event",
                    "predictionSpec": {
                        "eventId": g.poly_slug,
                        "marketId": format!("{}:{team}", g.poly_slug),
                        "outcomeId": team,
                        "tokenId": if side.token_id.is_empty() { team.as_str() } else { side.token_id.as_str() },
                        "resolutionOracle": "Polymarket-V2 / Official-NBA-Final-Score",
                        "resolutionSource": "NBA.com Official Final Score (Includes Overtime)",
                        "ruleBasisRiskLevel": rule_risk,
                        "rulesDigest": rules_digest,
                        "resolutionState": if is_venue_settled { "settled" } else { "open" }
                    },
                    "status": inst_status
                }
            }));

            let poly_mkt_id = format!("src:market:polymarket:{}:{team}", g.poly_slug);
            target_market_refs.push(poly_mkt_id.clone());
            let has_two_sided = valid_poly_mid.is_some();
            let poly_spread_bps = match (side.poly_best_bid, side.poly_best_ask) {
                (Some(b), Some(a)) if a > b && b > 0.0 && a < 1.0 => {
                    Some(round2((a - b) * 10_000.0))
                }
                _ => None,
            };

            let mut poly_mkt_props = Map::new();
            poly_mkt_props.insert(
                "title".to_owned(),
                json!(format!(
                    "Polymarket {}@{} ({date_iso}) {team}",
                    g.away_team, g.home_team
                )),
            );
            poly_mkt_props.insert("venueRef".to_owned(), json!("src:market:polymarket"));
            poly_mkt_props.insert("instrumentRef".to_owned(), json!(inst_id));
            poly_mkt_props.insert("baseUnitRef".to_owned(), json!("src:unit:USDC-POLYGON"));
            poly_mkt_props.insert("quoteUnitRef".to_owned(), json!("src:unit:USDC-POLYGON"));
            poly_mkt_props.insert(
                "venueSymbol".to_owned(),
                json!(format!("{}:{team}", g.poly_slug)),
            );
            poly_mkt_props.insert("marketMechanism".to_owned(), json!("ctf_clob"));
            poly_mkt_props.insert("timeRegime".to_owned(), json!("continuous_clob"));
            poly_mkt_props.insert(
                "poolId".to_owned(),
                json!(if side.token_id.is_empty() {
                    g.poly_slug.as_str()
                } else {
                    side.token_id.as_str()
                }),
            );
            if let Some(poly_mid) = valid_poly_mid {
                let poly_v2_fee_ppm = ((0.05 * poly_mid * (1.0 - poly_mid) * 1_000_000.0).round()
                    as i64)
                    .clamp(0, 1_000_000);
                poly_mkt_props.insert("feePpm".to_owned(), json!(poly_v2_fee_ppm));
            }
            poly_mkt_props.insert(
                "precisionSpec".to_owned(),
                json!({
                    "tickSize": "0.01",
                    "lotSize": "0.01",
                    "minOrderQty": "5",
                    "minNotional": "1",
                    "priceFloor": "0.01",
                    "priceCeiling": "0.99"
                }),
            );
            poly_mkt_props.insert(
                "status".to_owned(),
                json!(if is_venue_settled || !g.poly_accepting_orders {
                    "halted"
                } else {
                    "trading"
                }),
            );
            poly_mkt_props.insert(
                "priceSeriesRef".to_owned(),
                json!({
                    "sync": "market-mid-price",
                    "seriesId": poly_mkt_id,
                    "valueKind": "numeric",
                    "unit": "quote_price"
                }),
            );
            if let Some(sp) = poly_spread_bps {
                poly_mkt_props.insert(
                    "spreadBpsSeries".to_owned(),
                    json!([{ "t": observed_iso, "v": sp }]),
                );
            }
            market_ids.push(poly_mkt_id.clone());
            markets.push(json!({ "key": poly_mkt_id, "properties": poly_mkt_props }));
            if let Some(poly_mid) = valid_poly_mid {
                time_series_points.push(TimeSeriesPointSpec {
                    sync: "market-mid-price",
                    datasource: "MarketSource",
                    series_id: poly_mkt_id.clone(),
                    ts: observed_iso.clone(),
                    value: poly_mid,
                });
            }

            let is_quiescent_inplay = has_two_sided
                && g.event_checkpoint.as_ref().is_some_and(|cp| {
                    cp.domain_archetype == "sports_inplay" && cp.window_regime == "quiescent_safe"
                });
            let poly_regime_state = match g.clock_window {
                ClockSafetyWindow::PreGameSafe if has_two_sided => "normal",
                ClockSafetyWindow::PreGameSafe
                | ClockSafetyWindow::PostGame
                | ClockSafetyWindow::UnknownClock => "illiquid",
                ClockSafetyWindow::TipoffFreeze => "pre_resolution_jump",
                ClockSafetyWindow::InPlayLive if is_quiescent_inplay => "normal",
                ClockSafetyWindow::InPlayLive => "toxic_flow_spike",
            };
            let poly_regime_id = format!("src:regime:polymarket:{}:{team}", g.poly_slug);
            let mut poly_reg_props = Map::new();
            poly_reg_props.insert(
                "title".to_owned(),
                json!(format!(
                    "Polymarket {}@{} {team} Regime ({poly_regime_state})",
                    g.away_team, g.home_team
                )),
            );
            poly_reg_props.insert("marketRef".to_owned(), json!(poly_mkt_id));
            poly_reg_props.insert("eventAt".to_owned(), json!(observed_iso));
            poly_reg_props.insert("knownAt".to_owned(), json!(observed_iso));
            poly_reg_props.insert("evidenceDigest".to_owned(), json!(frame.frame_sha256));
            poly_reg_props.insert(
                "sourceSystem".to_owned(),
                json!("monday:rust-nba-cross-market"),
            );
            poly_reg_props.insert("regimeState".to_owned(), json!(poly_regime_state));
            if let Some(poly_mid) = valid_poly_mid {
                poly_reg_props.insert("midPrice".to_owned(), json!(dec_unsigned(poly_mid)));
            }
            if let Some(b) = side.poly_best_bid.filter(|p| *p > 0.0 && *p < 1.0) {
                poly_reg_props.insert("bidPrice".to_owned(), json!(dec_unsigned(b)));
            }
            if let Some(a) = side.poly_best_ask.filter(|p| *p > 0.0 && *p < 1.0) {
                poly_reg_props.insert("askPrice".to_owned(), json!(dec_unsigned(a)));
            }
            if let Some(sp) = poly_spread_bps {
                poly_reg_props.insert("spreadBps".to_owned(), json!(sp));
            }
            let mut pricing_surface = Map::new();
            if let Some(vol) = g.volume_24h_usd.filter(|v| *v >= 0.0) {
                pricing_surface.insert("volume24hUsd".to_owned(), json!(vol));
            }
            if let Some(poly_mid) = valid_poly_mid {
                pricing_surface.insert("markPrice".to_owned(), json!(dec_unsigned(poly_mid)));
            }
            if let Some(prob_sum) = poly_mid_sum_opt {
                pricing_surface.insert("probabilitySum".to_owned(), json!(prob_sum));
            }
            if !pricing_surface.is_empty() {
                poly_reg_props.insert("pricingSurface".to_owned(), Value::Object(pricing_surface));
            }
            regime_ids.push(poly_regime_id.clone());
            regimes.push(json!({ "key": poly_regime_id, "properties": poly_reg_props }));

            let mut kalshi_mkt_id = None;
            if let (Some(k_mid), Some(k_ev)) = (side.kalshi_mid, g.kalshi_event_ticker.as_deref()) {
                let k_id = format!("src:market:kalshi:{k_ev}-{team}");
                market_ids.push(k_id.clone());
                markets.push(json!({
                    "key": k_id,
                    "properties": {
                        "title": format!("Kalshi {k_ev}-{team}"),
                        "venueRef": "src:market:kalshi",
                        "instrumentRef": inst_id,
                        "baseUnitRef": "src:unit:USD-KALSHI",
                        "quoteUnitRef": "src:unit:USD-KALSHI",
                        "venueSymbol": format!("{k_ev}-{team}"),
                        "marketMechanism": "order_book",
                        "timeRegime": "continuous_clob",
                        "feePpm": 7000,
                        "precisionSpec": {
                            "tickSize": "0.01",
                            "lotSize": "1",
                            "priceFloor": "0.01",
                            "priceCeiling": "0.99"
                        },
                        "status": "trading",
                        "priceSeriesRef": {
                            "sync": "market-mid-price",
                            "seriesId": k_id,
                            "valueKind": "numeric",
                            "unit": "quote_price"
                        }
                    }
                }));
                time_series_points.push(TimeSeriesPointSpec {
                    sync: "market-mid-price",
                    datasource: "MarketSource",
                    series_id: k_id.clone(),
                    ts: observed_iso.clone(),
                    value: k_mid,
                });

                let k_reg_id = format!("src:regime:kalshi:{k_ev}-{team}");
                regime_ids.push(k_reg_id.clone());
                regimes.push(json!({
                    "key": k_reg_id,
                    "properties": {
                        "title": format!("Kalshi {k_ev}-{team} Anchor Snapshot"),
                        "marketRef": k_id,
                        "eventAt": observed_iso,
                        "knownAt": observed_iso,
                        "evidenceDigest": frame.frame_sha256,
                        "sourceSystem": "monday:rust-nba-cross-market",
                        "regimeState": "normal",
                        "midPrice": dec_unsigned(k_mid),
                        "pricingSurface": { "markPrice": dec_unsigned(k_mid) }
                    }
                }));
                kalshi_mkt_id = Some(k_id);
            }

            let mut sb_mkt_id = None;
            if let Some(sb_prob) = side.sportsbook_prob {
                let s_id = format!("src:market:sportsbook:{date_iso}:{pair_key}:{team}");
                market_ids.push(s_id.clone());
                markets.push(json!({
                    "key": s_id,
                    "properties": {
                        "title": format!("Sportsbook Vig-Free Consensus {}@{} ({team})", g.away_team, g.home_team),
                        "venueRef": "src:market:sportsbook-consensus",
                        "instrumentRef": inst_id,
                        "venueSymbol": format!("DEVIG-{date_compact}-{pair_key}-{team}"),
                        "marketMechanism": "rfq",
                        "timeRegime": "continuous_clob",
                        "feePpm": 0,
                        "status": "trading"
                    }
                }));
                let s_reg_id = format!("src:regime:sportsbook:{date_iso}:{pair_key}:{team}");
                regime_ids.push(s_reg_id.clone());
                regimes.push(json!({
                    "key": s_reg_id,
                    "properties": {
                        "title": format!("Sportsbook Vig-Free Anchor {}@{} {team}", g.away_team, g.home_team),
                        "marketRef": s_id,
                        "eventAt": observed_iso,
                        "knownAt": observed_iso,
                        "evidenceDigest": frame.frame_sha256,
                        "sourceSystem": "monday:rust-nba-cross-market",
                        "regimeState": "normal",
                        "midPrice": dec_unsigned(sb_prob),
                        "pricingSurface": { "markPrice": dec_unsigned(sb_prob) }
                    }
                }));
                sb_mkt_id = Some(s_id);
            }

            let is_maker = has_two_sided && side.action == ExecutionAction::MakerZeroFeeBid;
            let is_taker = has_two_sided && side.action == ExecutionAction::TakerShockSnipe;
            let is_actionable = is_maker || is_taker;
            if is_actionable {
                actionable_signals += 1;
            }

            let (fair_prob_opt, gross_edge_bps, venue_fee_bps, slippage_bps, cost_coverage) =
                if let Some(poly_mid) = valid_poly_mid {
                    let fair_prob = side.fair_prob_l2.unwrap_or(poly_mid);
                    let (gross, fee, slip) = if is_maker {
                        let quote = side
                            .maker_bid_quote
                            .or(side.poly_best_bid)
                            .unwrap_or(poly_mid);
                        (round2((fair_prob - quote) * 10_000.0), 0.0, 0.0)
                    } else {
                        let ask_vwap = side
                            .taker_vwap_ask
                            .or(side.poly_best_ask)
                            .unwrap_or(poly_mid);
                        let v2_fee = side
                            .taker_v2_fee
                            .unwrap_or(0.05 * ask_vwap * (1.0 - ask_vwap));
                        (
                            round2((fair_prob - poly_mid) * 10_000.0),
                            round2(v2_fee * 10_000.0),
                            round2((ask_vwap - poly_mid).max(0.0) * 10_000.0),
                        )
                    };
                    (Some(fair_prob), gross, fee, slip, "complete")
                } else {
                    (side.fair_prob_l2, 0.0, 0.0, 0.0, "unknown")
                };
            let total_cost_bps = round2(venue_fee_bps + slippage_bps);

            let rejection_reason = if !g.rule_verdict.passed {
                "rule_basis_mismatch"
            } else if !has_two_sided || g.volume_24h_usd.is_none_or(|v| v < 2_000.0) {
                "thin_liquidity"
            } else if is_actionable {
                "none"
            } else if g.clock_window != ClockSafetyWindow::PreGameSafe || !g.injuries_verified {
                "stale_quote"
            } else if let (Some(fair_prob), Some(poly_mid)) = (fair_prob_opt, valid_poly_mid) {
                if fair_prob - poly_mid <= 0.0005 {
                    "no_gross_edge"
                } else {
                    "cost_exceeds_edge"
                }
            } else {
                "thin_liquidity"
            };
            let risk_state = if !g.rule_verdict.passed {
                "rule_basis_exposed"
            } else if is_actionable {
                "bounded"
            } else {
                "rejected"
            };
            let notional_amt = if is_actionable {
                side.recommended_usd
            } else {
                250.0
            };
            let delta_risk = if is_actionable {
                side.recommended_usd
            } else {
                0.0
            };

            let opp_title = match (fair_prob_opt, valid_poly_mid) {
                (Some(fair_prob), Some(poly_mid)) => format!(
                    "NBA {}@{} [{team}] L2={fair_prob:.4} vs Poly={poly_mid:.4} ({})",
                    g.away_team,
                    g.home_team,
                    side.action.as_str()
                ),
                _ => format!(
                    "NBA {}@{} [{team}] Polymarket unquoted/crossed ({})",
                    g.away_team,
                    g.home_team,
                    side.action.as_str()
                ),
            };
            let mut cost_breakdown = Map::new();
            cost_breakdown.insert("totalCostBps".to_owned(), json!(total_cost_bps));
            cost_breakdown.insert("coverage".to_owned(), json!(cost_coverage));
            if cost_coverage == "complete" {
                cost_breakdown.insert("venueFeeBps".to_owned(), json!(venue_fee_bps));
                cost_breakdown.insert("slippageBps".to_owned(), json!(slippage_bps));
            }
            let opp_id = format!("src:opp:nba:{date_iso}:{pair_key}:{team}");
            opportunity_ids.push(opp_id.clone());
            opportunities.push(json!({
                "key": opp_id,
                "properties": {
                    "title": opp_title,
                    "programRef": program_id,
                    "paradigm": "prediction_parity",
                    "opportunityFamily": if is_maker { "market_making" } else { "prediction_arb" },
                    "horizonKind": "until_resolution",
                    "atomicRequired": false,
                    "isBenchmark": !is_actionable,
                    "detectedAt": observed_iso,
                    "knownAt": observed_iso,
                    "evidenceDigest": frame.frame_sha256,
                    "sourceSystem": "monday:rust-nba-cross-market",
                    "principal": {
                        "assetId": "USDC",
                        "amount": dec_signed(notional_amt)
                    },
                    "estimatedEdgeBps": gross_edge_bps,
                    "estimatedCostBps": total_cost_bps,
                    "costCoverage": cost_coverage,
                    "costBreakdown": Value::Object(cost_breakdown),
                    "riskProfile": {
                        "netDeltaUsd": delta_risk,
                        "eventJumpMaxLossUsd": delta_risk
                    },
                    "riskState": risk_state,
                    "rejectionReason": rejection_reason,
                    "executable": false
                }
            }));

            let entry_px_opt = if is_maker {
                side.maker_bid_quote
                    .or(side.poly_best_bid)
                    .or(valid_poly_mid)
            } else {
                side.taker_vwap_ask
                    .or(side.poly_best_ask)
                    .or(valid_poly_mid)
            }
            .filter(|px| *px > 0.0 && *px < 1.0);

            if let Some(entry_px) = entry_px_opt {
                let leg0_id = format!("src:oppleg:nba:{date_iso}:{pair_key}:{team}:0");
                opportunity_leg_ids.push(leg0_id.clone());
                opportunity_legs.push(json!({
                    "key": leg0_id,
                    "properties": {
                        "title": format!("Leg 0 Polymarket {} {team}", if is_maker { "Zero-Fee Maker Bid" } else { "CLOB V2 Taker" }),
                        "opportunityRef": opp_id,
                        "marketRef": poly_mkt_id,
                        "legIndex": 0,
                        "mechanic": "clob_order",
                        "role": if is_maker { "trigger_maker" } else { "hedge_taker" },
                        "side": "buy",
                        "entryPrice": dec_unsigned(entry_px),
                        "size": {
                            "assetId": "USDC",
                            "amount": dec_signed(notional_amt)
                        },
                        "verificationMethod": if is_maker { "top_of_book" } else { "depth_vwap" },
                        "entryAt": observed_iso
                    }
                }));
            }

            if let (Some(anchor_mkt), Some(anchor_p)) = (
                kalshi_mkt_id.or(sb_mkt_id),
                side.kalshi_mid.or(side.sportsbook_prob),
            ) {
                let anchor_leg_idx = usize::from(entry_px_opt.is_some());
                let leg1_id =
                    format!("src:oppleg:nba:{date_iso}:{pair_key}:{team}:{anchor_leg_idx}");
                opportunity_leg_ids.push(leg1_id.clone());
                opportunity_legs.push(json!({
                    "key": leg1_id,
                    "properties": {
                        "title": format!("Leg {anchor_leg_idx} Institutional Pricing Anchor {team}"),
                        "opportunityRef": opp_id,
                        "marketRef": anchor_mkt,
                        "legIndex": anchor_leg_idx,
                        "mechanic": "clob_order",
                        "role": "hedge_taker",
                        "side": "sell",
                        "entryPrice": dec_unsigned(anchor_p),
                        "size": {
                            "assetId": "USD",
                            "amount": "0"
                        },
                        "verificationMethod": "top_of_book",
                        "entryAt": observed_iso
                    }
                }));
            }
        }
    }

    let open_makers_count = input.ledger.open_maker_quotes.len();
    let filled_count = input.ledger.filled_positions.len();
    let settled_pnls: Vec<f64> = input
        .ledger
        .filled_positions
        .iter()
        .filter_map(|p| p.realized_pnl_usd)
        .collect();
    let realized_pnl_usd: f64 = settled_pnls.iter().sum();
    let ref_cap_usd = frame
        .spec_params
        .as_ref()
        .map_or(5_000.0, |s| s.reference_capital_usd);
    let open_maker_notional_usd: f64 = input
        .ledger
        .open_maker_quotes
        .values()
        .map(|q| q.notional_usd)
        .sum();
    let unsettled_filled_notional_usd: f64 = input
        .ledger
        .filled_positions
        .iter()
        .filter(|p| p.realized_pnl_usd.is_none())
        .map(|p| p.notional_usd)
        .sum();
    // `realized_pnl_usd` on settled positions is net of their entry fees; for still-unsettled fills,
    // deduct `incurred_fee_usd()` immediately from both NAV and available cash so fees are never omitted
    // while open nor double-counted once `realized_pnl_usd` becomes `Some(...)`.
    let unsettled_fee_usd: f64 = input
        .ledger
        .filled_positions
        .iter()
        .filter(|p| p.realized_pnl_usd.is_none())
        .map(FilledShadowPosition::incurred_fee_usd)
        .sum();
    let net_pnl_after_open_fees_usd = realized_pnl_usd - unsettled_fee_usd;
    let raw_nav_usd = ref_cap_usd + net_pnl_after_open_fees_usd;
    let nav_usd = round2(raw_nav_usd.max(0.0));
    let ret_bps = round4((net_pnl_after_open_fees_usd / ref_cap_usd.max(1.0)) * 10_000.0);
    let wallet_usdc_usd = round2((raw_nav_usd - unsettled_filled_notional_usd).max(0.0));
    let available_usd =
        round2((raw_nav_usd - open_maker_notional_usd - unsettled_filled_notional_usd).max(0.0));

    let programs = vec![json!({
        "key": program_id,
        "properties": {
            "title": format!("NBA Cross-Market Weak-Signal L2 Prediction Parity ({year_month})"),
            "archetype": "ContinuousQuoting",
            "paradigm": "prediction_parity",
            "targetUnderlyingRefs": target_underlying_refs,
            "addressedDirectiveRefs": NBA_ADDRESSED_DIRECTIVES,
            "objective": "Single-venue Polymarket Protocol V2 NBA execution anchored by Kalshi CFTC orderbooks, vig-free sportsbook moneylines, and structured injury gates via Logit-Offset L2 shrinkage (SHADOW_ONLY_ZERO_REAL_MONEY)",
            "executionRules": {
                "toxicityGuardMode": "pull_quotes",
                "legFailurePolicy": "passive_flatten",
                "maxLegUnhedgedMs": 1000
            },
            "applicableRegimes": ["normal", "pre_resolution_jump"],
            "codeDigest": code_digest,
            "parameterDigest": frame.spec_sha256,
            "knownAt": observed_iso
        }
    })];

    let receipts = vec![json!({
        "key": receipt_id,
        "properties": {
            "title": format!("NBA Cross-Market Rust Shadow Scan Receipt (games={} signals={actionable_signals} open_makers={open_makers_count})", frame.games.len()),
            "mandateRef": mandate_id,
            "operationId": "nba-cross-market:rust-shadow-scan",
            "externalId": "polymarket-nba-cross-market",
            "providerRef": "gcp-tyo-control-plane",
            "computeEndpointResourceId": "gcp-tyo-control-plane",
            "status": if frame.games.is_empty() { "warming_up" } else { "active" },
            "sequence": input.frame_count.max(1),
            "observedAt": observed_iso,
            "payloadDigest": frame.frame_sha256,
            "verifiedSource": "monday:rust-nba-cross-market"
        }
    })];

    let portfolios = vec![json!({
        "key": portfolio_id,
        "properties": {
            "title": "NBA Cross-Market Prediction Parity Shadow Portfolio ($5000 Reference)",
            "kind": "shadow",
            "baseAsset": "USDC",
            "benchmark": "Event-disjoint Brier & post-V2-fee net return vs Polymarket pre-game midpoint",
            "status": "active",
            "navUsd": nav_usd,
            "equitySeriesRef": {
                "sync": "portfolio-equity-usd",
                "seriesId": portfolio_id,
                "valueKind": "numeric",
                "unit": "base_asset"
            }
        }
    })];

    let margin_accounts = vec![json!({
        "key": account_id,
        "properties": {
            "title": "Polymarket Polygon V2 Shadow Wallet (ZERO REAL MONEY)",
            "portfolioRef": portfolio_id,
            "venueRef": "src:market:polymarket",
            "accountMode": "SHADOW",
            "marginMode": "self_custody_wallet",
            "equityUsd": nav_usd,
            "asOf": observed_iso,
            "nativeSource": "monday:rust-nba-cross-market",
            "reconciliationStatus": "unknown",
            "status": "active"
        }
    })];

    let balances = vec![json!({
        "key": balance_id,
        "properties": {
            "title": format!("NBA Shadow Polygon USDC Collateral (${wallet_usdc_usd:.2})"),
            "accountRef": account_id,
            "settlementUnitRef": "src:unit:USDC-POLYGON",
            "amount": { "assetId": "USDC", "amount": dec_signed(wallet_usdc_usd) },
            "available": { "assetId": "USDC", "amount": dec_signed(available_usd) },
            "asOf": observed_iso,
            "nativeSource": "monday:rust-nba-cross-market",
            "reconciliationStatus": "unknown"
        }
    })];

    let mut mandate_props = Map::new();
    mandate_props.insert(
        "title".to_owned(),
        json!(format!(
            "NBA Cross-Market Prediction Parity Shadow Mandate ({year_month})"
        )),
    );
    mandate_props.insert("programRef".to_owned(), json!(program_id));
    mandate_props.insert("portfolioRef".to_owned(), json!(portfolio_id));
    mandate_props.insert("marginAccountRefs".to_owned(), json!([account_id]));
    if !target_market_refs.is_empty() {
        mandate_props.insert("targetMarketRefs".to_owned(), json!(target_market_refs));
    }
    mandate_props.insert(
        "riskPolicyRef".to_owned(),
        json!("gov:risk:shadow-readonly-default"),
    );
    mandate_props.insert("lastReceiptRef".to_owned(), json!(receipt_id));
    mandate_props.insert("lastTelemetryRef".to_owned(), json!(telemetry_id));
    mandate_props.insert(
        "computeEndpointResourceId".to_owned(),
        json!("gcp-tyo-control-plane"),
    );
    mandate_props.insert("environment".to_owned(), json!("shadow"));
    mandate_props.insert("desiredState".to_owned(), json!("active"));
    mandate_props.insert(
        "observedState".to_owned(),
        json!(if frame.games.is_empty() {
            "unknown"
        } else {
            "active"
        }),
    );
    mandate_props.insert(
        "syncDriftStatus".to_owned(),
        json!(if frame.games.is_empty() {
            "state_mismatch"
        } else {
            "in_sync"
        }),
    );
    mandate_props.insert(
        "allocatedCapital".to_owned(),
        json!({ "assetId": "USDC", "amount": dec_signed(ref_cap_usd) }),
    );
    mandate_props.insert("configDigest".to_owned(), json!(frame.spec_sha256));
    mandate_props.insert("observedDigest".to_owned(), json!(frame.spec_sha256));
    mandate_props.insert("requestedBy".to_owned(), json!("operator"));
    mandate_props.insert("observedAt".to_owned(), json!(observed_iso));
    mandate_props.insert(
        "netBpsSeriesRef".to_owned(),
        json!({
            "sync": "mandate-net-bps",
            "seriesId": mandate_id,
            "valueKind": "numeric",
            "unit": "bps"
        }),
    );
    mandate_props.insert("state".to_owned(), json!("ShadowProbing"));
    let mandates = vec![json!({ "key": mandate_id, "properties": mandate_props })];

    let mut valid_transitions = 0usize;
    let mut stale_transitions = 0usize;
    let mut crossed_transitions = 0usize;
    for g in &frame.games {
        for side in [&g.away_report, &g.home_report] {
            let is_crossed = matches!(
                (side.poly_best_bid, side.poly_best_ask),
                (Some(b), Some(a)) if b >= a
            );
            let is_valid_two_sided = matches!(
                (side.poly_best_bid, side.poly_best_ask),
                (Some(b), Some(a)) if a > b && b > 0.0 && a < 1.0
            );
            if is_crossed {
                crossed_transitions += 1;
            } else if !is_valid_two_sided
                || !g.injuries_verified
                || g.clock_window == ClockSafetyWindow::UnknownClock
                || g.volume_24h_usd.is_none()
            {
                stale_transitions += 1;
            } else {
                valid_transitions += 1;
            }
        }
    }

    let mut perf_props = Map::new();
    perf_props.insert("tradeCount".to_owned(), json!(filled_count));
    perf_props.insert("quoteAsset".to_owned(), json!("USDC"));
    if !settled_pnls.is_empty() {
        let wins = settled_pnls.iter().filter(|&&pnl| pnl > 0.0).count();
        let win_rate = round4(wins as f64 / settled_pnls.len() as f64);
        perf_props.insert("winRate".to_owned(), json!(win_rate));
        perf_props.insert("netReturnBps".to_owned(), json!(ret_bps));
        perf_props.insert("netPnl".to_owned(), json!(dec_signed(realized_pnl_usd)));
    }

    let telemetry = vec![json!({
        "key": telemetry_id,
        "properties": {
            "title": format!("NBA Rust Shadow Telemetry (games={}, signals={actionable_signals}, open_makers={open_makers_count}, fills={filled_count})", frame.games.len()),
            "mandateRef": mandate_id,
            "portfolioRef": portfolio_id,
            "environment": "shadow",
            "windowFrom": observed_iso,
            "windowTo": observed_iso,
            "knownAt": observed_iso,
            "evidenceDigest": frame.frame_sha256,
            "sourceSystem": "monday:rust-nba-cross-market",
            "performance": Value::Object(perf_props),
            "selectivity": {
                "evaluatedArmedSignals": frame.games.len() * 2,
                "submittedOrders": open_makers_count + filled_count + input.ledger.canceled_quotes.len(),
                "filledOrders": filled_count
            },
            "feedHealth": {
                "validTransitions": valid_transitions,
                "staleTransitions": stale_transitions,
                "crossedTransitions": crossed_transitions,
                "cancelAllTriggers": input.ledger.canceled_quotes.len(),
                "omsFatalRejects": 0
            }
        }
    })];

    let shadow_time_series_points = vec![
        TimeSeriesPointSpec {
            sync: "portfolio-equity-usd",
            datasource: "PortfolioSource",
            series_id: portfolio_id.clone(),
            ts: observed_iso.clone(),
            value: nav_usd,
        },
        TimeSeriesPointSpec {
            sync: "mandate-net-bps",
            datasource: "TradingMandateSource",
            series_id: mandate_id.clone(),
            ts: observed_iso.clone(),
            value: ret_bps,
        },
    ];

    // Live MondayV3 Ontology receives ONLY real cross-venue market/regime observations,
    // PlaybookProgram metadata, and non-executable research Opportunity records (9 sources).
    // Simulated Shadow accounts/balances/mandates/receipts/telemetry stay strictly in Research ETL (6 sources).
    let ordered_batches = vec![
        StreamBatchSpec {
            source: "ExecutionVenueSource",
            rows: venues,
        },
        StreamBatchSpec {
            source: "UnderlyingSource",
            rows: underlyings,
        },
        StreamBatchSpec {
            source: "SettlementUnitSource",
            rows: settlement_units,
        },
        StreamBatchSpec {
            source: "InstrumentSource",
            rows: instruments,
        },
        StreamBatchSpec {
            source: "MarketSource",
            rows: markets,
        },
        StreamBatchSpec {
            source: "MarketRegimeSource",
            rows: regimes,
        },
        StreamBatchSpec {
            source: "PlaybookProgramSource",
            rows: programs,
        },
        StreamBatchSpec {
            source: "OpportunitySource",
            rows: opportunities,
        },
        StreamBatchSpec {
            source: "OpportunityLegSource",
            rows: opportunity_legs,
        },
    ];

    let shadow_etl_batches = vec![
        StreamBatchSpec {
            source: "ExecutionReceiptSource",
            rows: receipts,
        },
        StreamBatchSpec {
            source: "PortfolioSource",
            rows: portfolios,
        },
        StreamBatchSpec {
            source: "MarginAccountSource",
            rows: margin_accounts,
        },
        StreamBatchSpec {
            source: "BalanceSource",
            rows: balances,
        },
        StreamBatchSpec {
            source: "TradingMandateSource",
            rows: mandates,
        },
        StreamBatchSpec {
            source: "ExecutionTelemetrySource",
            rows: telemetry,
        },
    ];

    let relate_plans = vec![
        RelateTypePlan {
            domain: "Market",
            object_type: "SettlementUnit",
            object_ids: settlement_unit_ids,
            relation_names: None,
        },
        RelateTypePlan {
            domain: "Market",
            object_type: "Instrument",
            object_ids: instrument_ids,
            relation_names: None,
        },
        RelateTypePlan {
            domain: "Market",
            object_type: "Market",
            object_ids: market_ids,
            relation_names: None,
        },
        RelateTypePlan {
            domain: "Market",
            object_type: "MarketRegime",
            object_ids: regime_ids,
            relation_names: None,
        },
        RelateTypePlan {
            domain: "Strategy",
            object_type: "PlaybookProgram",
            object_ids: vec![program_id.clone()],
            relation_names: Some(vec!["targetUnderlyings"]),
        },
        RelateTypePlan {
            domain: "Strategy",
            object_type: "PlaybookProgram",
            object_ids: vec![program_id.clone()],
            relation_names: Some(vec!["addressedDirectives"]),
        },
        RelateTypePlan {
            domain: "Opportunity",
            object_type: "Opportunity",
            object_ids: opportunity_ids,
            relation_names: None,
        },
        RelateTypePlan {
            domain: "Opportunity",
            object_type: "OpportunityLeg",
            object_ids: opportunity_leg_ids,
            relation_names: None,
        },
    ];

    Ok(BuiltMondayV3Projection {
        ontology_version: ONTOLOGY_VERSION,
        observed_iso,
        now_iso,
        frame_sha256: frame.frame_sha256.clone(),
        program_id,
        mandate_id,
        portfolio_id,
        receipt_id,
        telemetry_id,
        game_count: frame.games.len(),
        actionable_signals,
        open_makers_count,
        filled_count,
        ordered_batches,
        shadow_etl_batches,
        time_series_points,
        shadow_time_series_points,
        relate_plans,
    })
}

/// Fail-closed runtime boundary check refusing to emit simulated Shadow sources, Shadow TimeSeries,
/// or Shadow object relations into live `MondayV3` Ontology.
pub fn assert_live_ontology_storage_boundary(built: &BuiltMondayV3Projection) -> Result<()> {
    for batch in &built.ordered_batches {
        if !batch.rows.is_empty() && FORBIDDEN_LIVE_SHADOW_SOURCES.contains(&batch.source) {
            bail!(
                "Ontology storage boundary violation [{STREAM_NAME}]: refusing to write simulated shadow source {}({}) into live MondayV3 Ontology; use write_shadow_etl_snapshot",
                batch.source,
                batch.rows.len()
            );
        }
    }
    for pt in &built.time_series_points {
        if FORBIDDEN_LIVE_SHADOW_SOURCES.contains(&pt.datasource) {
            bail!(
                "Ontology storage boundary violation [{STREAM_NAME}]: refusing to ingest simulated shadow time series {} ({}) into live MondayV3 Ontology",
                pt.sync,
                pt.datasource
            );
        }
    }
    for plan in &built.relate_plans {
        if !plan.object_ids.is_empty()
            && FORBIDDEN_LIVE_SHADOW_OBJECT_TYPES.contains(&plan.object_type)
        {
            bail!(
                "Ontology storage boundary violation [{STREAM_NAME}]: refusing to relate simulated shadow object type {} in live MondayV3 Ontology",
                plan.object_type
            );
        }
    }
    Ok(())
}

/// Writes the 6 isolated simulated Shadow/Paper Research ETL batches and Shadow TimeSeries points
/// into local append-only Research ETL storage (`monday.shadow_etl_snapshot.v1`), matching
/// `monday-foundry-solution/research-pipeline/paper_engine/shadow_etl_boundary.mjs`.
pub fn write_shadow_etl_snapshot(
    built: &BuiltMondayV3Projection,
    etl_dir: &Path,
) -> Result<ShadowEtlReceipt> {
    let stream_dir = etl_dir.join(STREAM_NAME);
    fs::create_dir_all(&stream_dir)
        .with_context(|| format!("failed creating shadow ETL dir {}", stream_dir.display()))?;

    let mut batches_map = Map::new();
    let mut redirected_sources = Vec::new();
    let mut total_rows = 0usize;
    for batch in &built.shadow_etl_batches {
        if batch.rows.is_empty() {
            continue;
        }
        total_rows += batch.rows.len();
        batches_map.insert(batch.source.to_owned(), Value::Array(batch.rows.clone()));
        if FORBIDDEN_LIVE_SHADOW_SOURCES.contains(&batch.source) {
            redirected_sources.push(json!({
                "source": batch.source,
                "count": batch.rows.len(),
            }));
        }
    }

    let ts_values: Vec<Value> = built
        .shadow_time_series_points
        .iter()
        .map(|pt| {
            json!({
                "sync": pt.sync,
                "datasource": pt.datasource,
                "seriesId": pt.series_id,
                "ts": pt.ts,
                "value": pt.value,
            })
        })
        .collect();

    let record_body = json!({
        "schemaVersion": SHADOW_ETL_SCHEMA_VERSION,
        "stream": STREAM_NAME,
        "host": "gcp-tyo-control-plane",
        "recordedAt": built.now_iso,
        "sourceUpdatedAt": built.observed_iso,
        "ontologyVersionTarget": built.ontology_version,
        "programId": built.program_id,
        "receiptId": built.receipt_id,
        "ontologyWriteBlocked": true,
        "redirectedSources": redirected_sources,
        "batches": Value::Object(batches_map),
        "timeSeriesPoints": ts_values,
    });
    let snapshot_digest = sha256_jcs_value(&record_body);
    let mut record = match record_body {
        Value::Object(m) => m,
        _ => unreachable!("record_body is a JSON object"),
    };
    record.insert("snapshotDigest".to_owned(), json!(snapshot_digest));

    let snapshot_path = stream_dir.join(format!("snapshot-{}.json", &snapshot_digest[0..16]));
    let ledger_path = stream_dir.join("snapshots.jsonl");
    write_json_atomic(
        &snapshot_path,
        &Value::Object(record),
        WritePolicy::default(),
    )
    .with_context(|| {
        format!(
            "failed writing shadow ETL snapshot {}",
            snapshot_path.display()
        )
    })?;

    let ledger_line = json!({
        "recordedAt": built.now_iso,
        "snapshotDigest": snapshot_digest,
        "receiptId": built.receipt_id,
    });
    let mut ledger_file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&ledger_path)
        .with_context(|| format!("failed opening shadow ETL ledger {}", ledger_path.display()))?;
    writeln!(ledger_file, "{}", serde_json::to_string(&ledger_line)?).with_context(|| {
        format!(
            "failed appending shadow ETL ledger {}",
            ledger_path.display()
        )
    })?;
    ledger_file.sync_all().with_context(|| {
        format!(
            "failed fsyncing shadow ETL ledger {}",
            ledger_path.display()
        )
    })?;

    Ok(ShadowEtlReceipt {
        schema_version: SHADOW_ETL_SCHEMA_VERSION,
        sink: "research-etl",
        ontology_write_blocked: true,
        stream: STREAM_NAME,
        snapshot_digest,
        snapshot_path,
        ledger_path,
        redirected_source_count: redirected_sources.len(),
        total_rows,
        time_series_point_count: built.shadow_time_series_points.len(),
    })
}

fn validate_foundry_base_url(raw: &str) -> Result<String> {
    let parsed = Url::parse(raw.trim()).with_context(|| format!("Invalid Foundry URL: {raw}"))?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        bail!("Foundry URL must not embed credentials; pass --token-file");
    }
    let scheme = parsed.scheme();
    let host = parsed
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("Foundry URL missing host"))?;
    let is_loopback = host == "127.0.0.1" || host == "localhost" || host == "::1";
    if scheme != "https" && !(scheme == "http" && is_loopback) {
        bail!("Refusing non-HTTPS remote Foundry URL '{raw}'; use HTTPS or SSH loopback");
    }
    Ok(parsed.as_str().trim_end_matches('/').to_owned())
}

/// Tracks recently applied `RelateV3DomainRecords` plans so periodic daemon pushes skip
/// redundant link-reconciliation writes when a type's target keyset and reference fields
/// have not changed.
#[derive(Debug, Clone, Default)]
pub struct RelatePlanCache {
    applied_at_ms: BTreeMap<(String, String, Vec<String>), (String, i64)>,
}

fn collect_ref_fields<'a>(
    prefix: &str,
    value: &'a Value,
    out: &mut BTreeMap<String, &'a Value>,
) {
    if let Some(obj) = value.as_object() {
        for (k, v) in obj {
            let path = if prefix.is_empty() {
                k.clone()
            } else {
                format!("{prefix}.{k}")
            };
            if k.ends_with("Ref") || k.ends_with("Refs") {
                out.insert(path, v);
            } else if v.is_object() {
                collect_ref_fields(&path, v, out);
            }
        }
    }
}

impl RelatePlanCache {
    pub const DEFAULT_TTL_MS: i64 = 30 * 60 * 1_000;

    fn plan_key(plan: &RelateTypePlan) -> (String, String, Vec<String>) {
        (
            plan.domain.to_owned(),
            plan.object_type.to_owned(),
            plan.relation_names
                .as_ref()
                .map(|names| names.iter().map(|s| (*s).to_owned()).collect())
                .unwrap_or_default(),
        )
    }

    fn plan_digest(plan: &RelateTypePlan, ordered_batches: &[StreamBatchSpec]) -> String {
        let mut sorted_ids: Vec<&str> = plan.object_ids.iter().map(String::as_str).collect();
        sorted_ids.sort_unstable();
        sorted_ids.dedup();
        let id_set: BTreeSet<&str> = sorted_ids.iter().copied().collect();

        let expected_source = format!("{}Source", plan.object_type);
        let mut ref_fields_by_key: BTreeMap<&str, BTreeMap<String, &Value>> = BTreeMap::new();
        for batch in ordered_batches {
            if batch.source != expected_source {
                continue;
            }
            for row in &batch.rows {
                let Some(key) = row.get("key").and_then(Value::as_str) else {
                    continue;
                };
                if !id_set.contains(key) {
                    continue;
                }
                let mut refs = BTreeMap::new();
                if let Some(props) = row.get("properties") {
                    collect_ref_fields("", props, &mut refs);
                }
                ref_fields_by_key.insert(key, refs);
            }
        }
        sha256_jcs_value(&json!({
            "ids": sorted_ids,
            "refs": ref_fields_by_key,
        }))
    }

    pub fn should_apply(
        &self,
        plan: &RelateTypePlan,
        ordered_batches: &[StreamBatchSpec],
        now_ms: i64,
        ttl_ms: i64,
    ) -> bool {
        let digest = Self::plan_digest(plan, ordered_batches);
        let key = Self::plan_key(plan);
        !matches!(
            self.applied_at_ms.get(&key),
            Some((prev_digest, prev_ms))
                if prev_digest == &digest
                    && now_ms >= *prev_ms
                    && now_ms.saturating_sub(*prev_ms) < ttl_ms
        )
    }

    pub fn record_applied(
        &mut self,
        plan: &RelateTypePlan,
        ordered_batches: &[StreamBatchSpec],
        now_ms: i64,
    ) {
        let digest = Self::plan_digest(plan, ordered_batches);
        let key = Self::plan_key(plan);
        self.applied_at_ms.insert(key, (digest, now_ms));
    }
}

/// Pushes the 9 live `MondayV3 3.7.0` market/program/opportunity batches & real `market-mid-price`
/// TimeSeries to Foundry (`submit_stream_batch` -> `index_status` -> `ingest_time_series` ->
/// key-scoped chunked `RelateV3DomainRecords` -> `ScanCrossVenuePredictionOpportunities`),
/// failing closed if any simulated Shadow source/series/relation is present.
pub async fn push_projection_to_foundry(
    cfg: &FoundryTargetConfig,
    built: &BuiltMondayV3Projection,
) -> Result<FoundryPushReceipt> {
    push_projection_to_foundry_with_cache(cfg, built, None, 0).await
}

/// Same as [`push_projection_to_foundry`], but skips redundant `RelateV3DomainRecords` writes
/// when `relate_cache` already applied the exact same `(domain, object_type, relation_names, ids)`
/// within `RelatePlanCache::DEFAULT_TTL_MS`.
pub async fn push_projection_to_foundry_with_cache(
    cfg: &FoundryTargetConfig,
    built: &BuiltMondayV3Projection,
    mut relate_cache: Option<&mut RelatePlanCache>,
    now_ms: i64,
) -> Result<FoundryPushReceipt> {
    assert_live_ontology_storage_boundary(built)?;
    let base_url = validate_foundry_base_url(&cfg.foundry_url)?;
    if cfg.bearer_token.trim().is_empty() {
        bail!("Foundry bearer token is empty");
    }
    let http = Client::builder()
        .redirect(redirect::Policy::none())
        .timeout(Duration::from_secs(45))
        .build()
        .context("failed to build Foundry HTTP client")?;

    let run_tag = &built.frame_sha256[0..12];
    let mut submitted_batches = Vec::new();

    for batch in &built.ordered_batches {
        if batch.rows.is_empty() {
            continue;
        }
        let body = json!({
            "source": batch.source,
            "stream": STREAM_NAME,
            "observedAt": built.now_iso,
            "batchId": format!("nba-rust-v370-{}-{run_tag}", batch.source),
            "mode": "stream",
            "rows": batch.rows,
            "deleted": [],
            "_organization": cfg.organization,
            "_ontology": cfg.ontology,
        });
        let resp = foundry_post(
            &http,
            &base_url,
            &cfg.bearer_token,
            "/ontology/services/submit_stream_batch",
            &body,
        )
        .await
        .with_context(|| format!("submit_stream_batch source={}", batch.source))?;
        let tx_id = resp
            .get("transactionId")
            .or_else(|| resp.get("id"))
            .or_else(|| resp.pointer("/transaction/id"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let initial_state = resp
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("pending")
            .to_owned();
        submitted_batches.push(SubmittedBatchReceipt {
            source: batch.source.to_owned(),
            row_count: batch.rows.len(),
            tx_id,
            final_state: initial_state,
        });
    }

    for item in &mut submitted_batches {
        if !batch_requires_index_poll(item)? {
            continue;
        }
        let mut state = item.final_state.clone();
        for _ in 0..80 {
            let poll_body = json!({
                "id": item.tx_id,
                "_organization": cfg.organization,
                "_ontology": cfg.ontology,
            });
            let st_resp = foundry_post(
                &http,
                &base_url,
                &cfg.bearer_token,
                "/ontology/services/index_status",
                &poll_body,
            )
            .await?;
            if let Some(s) = st_resp
                .get("state")
                .or_else(|| st_resp.get("status"))
                .and_then(Value::as_str)
            {
                state = s.to_owned();
            }
            if state == "applied" || state == "failed" || state == "canceled" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        if state != "applied" {
            bail!(
                "Foundry stream batch {} ({}) ended in state={state}",
                item.source,
                item.tx_id
            );
        }
        item.final_state = state;
    }

    let mut time_series_ingested = 0usize;
    for pt in &built.time_series_points {
        if !pt.value.is_finite() {
            continue;
        }
        let ts_body = json!({
            "sync": pt.sync,
            "datasource": pt.datasource,
            "seriesId": pt.series_id,
            "points": [{ "ts": pt.ts, "value": pt.value }],
            "_organization": cfg.organization,
            "_ontology": cfg.ontology,
        });
        foundry_post(
            &http,
            &base_url,
            &cfg.bearer_token,
            "/ontology/services/ingest_time_series",
            &ts_body,
        )
        .await?;
        time_series_ingested += 1;
    }

    let mut relate_chunks_applied = 0usize;
    for plan in &built.relate_plans {
        if plan.object_ids.is_empty() {
            continue;
        }
        if let Some(cache) = relate_cache.as_deref() {
            if !cache.should_apply(plan, &built.ordered_batches, now_ms, RelatePlanCache::DEFAULT_TTL_MS) {
                continue;
            }
        }
        for (chunk_idx, chunk) in plan.object_ids.chunks(RELATE_KEY_CHUNK_SIZE).enumerate() {
            let mut action_input = Map::new();
            action_input.insert("domain".to_owned(), json!(plan.domain));
            action_input.insert("objectTypes".to_owned(), json!([plan.object_type]));
            action_input.insert("objectIds".to_owned(), json!(chunk));
            if let Some(rel_names) = &plan.relation_names {
                action_input.insert("relationNames".to_owned(), json!(rel_names));
            }
            let req_body = json!({
                "action": "RelateV3DomainRecords",
                "input": action_input,
                "requestId": format!("nba-rust-v359-rel-{}-{chunk_idx}-{run_tag}-{}", plan.object_type, &Uuid::new_v4().to_string()[0..8]),
                "organization": cfg.organization,
                "ontology": cfg.ontology,
            });
            foundry_post(
                &http,
                &base_url,
                &cfg.bearer_token,
                "/ontology/actions",
                &req_body,
            )
            .await
            .with_context(|| {
                format!(
                    "RelateV3DomainRecords failed for {} chunk {chunk_idx}",
                    plan.object_type
                )
            })?;
            relate_chunks_applied += 1;
        }
        if let Some(cache) = relate_cache.as_deref_mut() {
            cache.record_applied(plan, &built.ordered_batches, now_ms);
        }
    }

    let scan_body = json!({
        "function": "ScanCrossVenuePredictionOpportunities",
        "input": {
            "asOf": built.observed_iso,
            "includeRejected": false,
            "limit": 50
        },
        "organization": cfg.organization,
        "ontology": cfg.ontology,
    });
    let live_engine_scan = foundry_post(
        &http,
        &base_url,
        &cfg.bearer_token,
        "/ontology/functions",
        &scan_body,
    )
    .await?;

    let ontology_inplay_decisions =
        run_ontology_inplay_reasoning_pipeline(&http, &base_url, cfg, built, run_tag).await?;

    Ok(FoundryPushReceipt {
        ontology: cfg.ontology.clone(),
        organization: cfg.organization.clone(),
        observed_iso: built.observed_iso.clone(),
        frame_sha256: built.frame_sha256.clone(),
        submitted_batches,
        time_series_ingested,
        relate_chunks_applied,
        live_engine_scan,
        ontology_inplay_decisions,
    })
}

/// Runs `EvaluateSportsInPlayReversal` -> `RecordOpportunityTriage` ->
/// `ValidatePredictionOpportunityTriage` inside `MondayV3 3.8.0` whenever any NBA `Underlying`
/// enters a quiescent dead-ball intermission (`domainArchetype == "sports_inplay"`,
/// `windowRegime == "quiescent_safe"`), returning ONLY Ontology-validated dead-ball decisions.
async fn run_ontology_inplay_reasoning_pipeline(
    http: &Client,
    base_url: &str,
    cfg: &FoundryTargetConfig,
    built: &BuiltMondayV3Projection,
    run_tag: &str,
) -> Result<Vec<OntologyAdjudicatedInPlayDecision>> {
    let mut quiescent_underlyings = Vec::new();
    let mut opp_lookup: std::collections::HashMap<(String, String), (String, String, String)> =
        std::collections::HashMap::new();

    for batch in &built.ordered_batches {
        if batch.source == "UnderlyingSource" {
            for row in &batch.rows {
                let Some(u_id) = row.get("key").and_then(Value::as_str) else {
                    continue;
                };
                let is_quiescent_sports = row
                    .pointer("/properties/eventCheckpoint/domainArchetype")
                    .and_then(Value::as_str)
                    == Some("sports_inplay")
                    && row
                        .pointer("/properties/eventCheckpoint/windowRegime")
                        .and_then(Value::as_str)
                        == Some("quiescent_safe");
                if is_quiescent_sports {
                    quiescent_underlyings.push(u_id.to_owned());
                }
            }
        } else if batch.source == "InstrumentSource" {
            for row in &batch.rows {
                let Some(u_id) = row
                    .pointer("/properties/underlyingRef")
                    .and_then(Value::as_str)
                else {
                    continue;
                };
                let Some(outcome_team) = row
                    .pointer("/properties/predictionSpec/outcomeId")
                    .and_then(Value::as_str)
                else {
                    continue;
                };
                let Some(poly_slug) = row
                    .pointer("/properties/predictionSpec/eventId")
                    .and_then(Value::as_str)
                else {
                    continue;
                };
                let token_id = row
                    .pointer("/properties/predictionSpec/tokenId")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                // Opportunity ID pattern matches `src:opp:nba:{date_iso}:{away}-{home}:{team}`
                if let Some(rest) = u_id.strip_prefix("src:underlying:nba:") {
                    let opp_id = format!("src:opp:nba:{rest}:{outcome_team}");
                    opp_lookup.insert(
                        (u_id.to_owned(), outcome_team.to_owned()),
                        (opp_id, poly_slug.to_owned(), token_id),
                    );
                }
            }
        }
    }

    if quiescent_underlyings.is_empty() {
        return Ok(Vec::new());
    }

    let mut adjudicated = Vec::new();
    for u_id in quiescent_underlyings {
        let eval_body = json!({
            "function": "EvaluateSportsInPlayReversal",
            "input": {
                "underlying": { "type": "Underlying", "id": u_id },
                "asOf": built.observed_iso,
            },
            "organization": cfg.organization,
            "ontology": cfg.ontology,
        });
        let eval_resp = foundry_post(
            http,
            base_url,
            &cfg.bearer_token,
            "/ontology/functions",
            &eval_body,
        )
        .await
        .with_context(|| format!("EvaluateSportsInPlayReversal failed for {u_id}"))?;

        let Some(assessments) = eval_resp.get("assessments").and_then(Value::as_array) else {
            continue;
        };

        for item in assessments {
            let Some(outcome_team) = item.get("outcomeCode").and_then(Value::as_str) else {
                continue;
            };
            let Some((opp_id, poly_slug, token_id)) =
                opp_lookup.get(&(u_id.clone(), outcome_team.to_owned()))
            else {
                continue;
            };
            let risk_state = item
                .get("riskState")
                .and_then(Value::as_str)
                .unwrap_or("rejected");
            let rejection_reason = item
                .get("rejectionReason")
                .and_then(Value::as_str)
                .unwrap_or("cost_exceeds_edge");
            let Some(forecast_assessment) = item.get("forecastAssessment") else {
                continue;
            };
            let causal_summary = forecast_assessment
                .get("causalSummary")
                .and_then(Value::as_str)
                .unwrap_or("EvaluateSportsInPlayReversal")
                .to_owned();

            let net_maker_edge_bps = item
                .get("netMakerEdgeBps")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let net_taker_edge_bps = item
                .get("netTakerEdgeBps")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let tier_for_edge = forecast_assessment
                .get("recommendedExecutionTier")
                .and_then(Value::as_str)
                .unwrap_or("no_trade");
            let effective_edge_bps = if tier_for_edge == "taker_shock_snipe" {
                net_taker_edge_bps
            } else {
                net_maker_edge_bps
            };

            // Persist the Ontology forecast assessment & triage onto the Opportunity
            let triage_req = json!({
                "action": "RecordOpportunityTriage",
                "input": {
                    "opportunity": { "type": "Opportunity", "id": opp_id },
                    "riskState": risk_state,
                    "rejectionReason": rejection_reason,
                    "triageNotes": causal_summary,
                    "estimatedEdgeBps": effective_edge_bps,
                    "totalCostBps": 0.0,
                    "forecastAssessment": forecast_assessment,
                },
                "requestId": format!("nba-inplay-triage-{run_tag}-{}", &Uuid::new_v4().to_string()[0..8]),
                "organization": cfg.organization,
                "ontology": cfg.ontology,
            });
            foundry_post(
                http,
                base_url,
                &cfg.bearer_token,
                "/ontology/actions",
                &triage_req,
            )
            .await
            .with_context(|| format!("RecordOpportunityTriage failed for {opp_id}"))?;

            // Validate through the domain-agnostic Ontology triage gate
            let val_req = json!({
                "function": "ValidatePredictionOpportunityTriage",
                "input": {
                    "opportunity": { "type": "Opportunity", "id": opp_id },
                    "asOf": built.observed_iso,
                },
                "organization": cfg.organization,
                "ontology": cfg.ontology,
            });
            let val_resp = foundry_post(
                http,
                base_url,
                &cfg.bearer_token,
                "/ontology/functions",
                &val_req,
            )
            .await
            .with_context(|| format!("ValidatePredictionOpportunityTriage failed for {opp_id}"))?;

            let valid = val_resp
                .get("valid")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let disposition = val_resp
                .get("recommendedDisposition")
                .and_then(Value::as_str)
                .unwrap_or("reject_validation_gate")
                .to_owned();
            let tier = forecast_assessment
                .get("recommendedExecutionTier")
                .and_then(Value::as_str)
                .unwrap_or("no_trade")
                .to_owned();
            let cancel_before_live = forecast_assessment
                .get("cancelBeforeLiveResume")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let posterior_prob = forecast_assessment
                .get("posteriorProb")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let market_anchor_prob = forecast_assessment
                .get("marketAnchorProb")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let maker_bid_quote = item
                .get("makerBidQuote")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let net_maker_edge_bps = item
                .get("netMakerEdgeBps")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let recommended_usd = item
                .get("recommendedUsd")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);

            let is_approved = valid
                && disposition == "shadow_candidate"
                && tier == "maker_zero_fee_bid"
                && recommended_usd > 0.0;
            adjudicated.push(OntologyAdjudicatedInPlayDecision {
                opportunity_id: opp_id.clone(),
                underlying_id: u_id.clone(),
                poly_slug: poly_slug.clone(),
                outcome_team: outcome_team.to_owned(),
                token_id: token_id.clone(),
                maker_bid_quote,
                recommended_usd,
                posterior_prob,
                market_anchor_prob,
                net_maker_edge_bps,
                recommended_execution_tier: tier,
                cancel_before_live_resume: cancel_before_live,
                validation_passed: is_approved,
                recommended_disposition: disposition,
                causal_summary,
            });
        }
    }

    Ok(adjudicated)
}

async fn foundry_post(
    http: &Client,
    base_url: &str,
    bearer_token: &str,
    path: &str,
    body: &Value,
) -> Result<Value> {
    let url = format!("{base_url}{path}");
    let resp = http
        .post(&url)
        .bearer_auth(bearer_token.trim())
        .json(body)
        .send()
        .await
        .with_context(|| format!("Foundry POST failed on {path}"))?;
    let status = resp.status();
    if !status.is_success() {
        let err_text = resp
            .text()
            .await
            .unwrap_or_else(|err| format!("<failed reading error body: {err}>"));
        bail!(
            "Foundry POST {path} failed (HTTP {status}): {}",
            err_text.chars().take(320).collect::<String>()
        );
    }
    let text = resp
        .text()
        .await
        .with_context(|| format!("Failed reading Foundry HTTP {status} response body on {path}"))?;
    if text.trim().is_empty() {
        Ok(json!({}))
    } else {
        serde_json::from_str(&text).with_context(|| format!("Invalid JSON from Foundry {path}"))
    }
}

/// Validates the initial `submit_stream_batch` receipt. Returns `Ok(false)` only when already
/// explicitly `"applied"`; returns `Ok(true)` when polling by non-empty `tx_id` is required;
/// bails fail-closed when `"failed"`/`"canceled"` or missing `tx_id` while unapplied.
pub fn batch_requires_index_poll(item: &SubmittedBatchReceipt) -> Result<bool> {
    if item.final_state == "applied" {
        return Ok(false);
    }
    if item.final_state == "failed" || item.final_state == "canceled" {
        bail!(
            "Foundry submit_stream_batch for {} rejected immediately with state={}",
            item.source,
            item.final_state
        );
    }
    if item.tx_id.is_empty() {
        bail!(
            "Foundry submit_stream_batch for {} returned unapplied state={} without transactionId",
            item.source,
            item.final_state
        );
    }
    Ok(true)
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn round4(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0
}

#[cfg(test)]
mod relate_cache_tests {
    use super::*;

    #[test]
    fn relate_plan_cache_invalidates_on_ref_change_ttl_and_backward_clock() {
        let plan = RelateTypePlan {
            domain: "Strategy",
            object_type: "PlaybookProgram",
            object_ids: vec!["prog:nba".to_owned()],
            relation_names: Some(vec!["targetUnderlyings"]),
        };
        let batch_v1 = vec![StreamBatchSpec {
            source: "PlaybookProgramSource",
            rows: vec![json!({
                "key": "prog:nba",
                "properties": {
                    "targetUnderlyingRefs": ["src:underlying:nba:game-1"],
                    "knownAt": "2026-12-28T00:00:00Z"
                }
            })],
        }];
        let batch_same_refs_new_ts = vec![StreamBatchSpec {
            source: "PlaybookProgramSource",
            rows: vec![json!({
                "key": "prog:nba",
                "properties": {
                    "targetUnderlyingRefs": ["src:underlying:nba:game-1"],
                    "knownAt": "2026-12-28T00:01:00Z"
                }
            })],
        }];
        let batch_new_ref = vec![StreamBatchSpec {
            source: "PlaybookProgramSource",
            rows: vec![json!({
                "key": "prog:nba",
                "properties": {
                    "targetUnderlyingRefs": ["src:underlying:nba:game-1", "src:underlying:nba:game-2"],
                    "knownAt": "2026-12-28T00:02:00Z"
                }
            })],
        }];

        let mut cache = RelatePlanCache::default();
        assert!(cache.should_apply(&plan, &batch_v1, 1_000, RelatePlanCache::DEFAULT_TTL_MS));
        cache.record_applied(&plan, &batch_v1, 1_000);

        // Same keyset and refs with a newer volatile timestamp should be skipped within TTL.
        assert!(!cache.should_apply(
            &plan,
            &batch_same_refs_new_ts,
            61_000,
            RelatePlanCache::DEFAULT_TTL_MS
        ));
        // A new targetUnderlyingRef on the same PlaybookProgram key must immediately invalidate.
        assert!(cache.should_apply(
            &plan,
            &batch_new_ref,
            61_000,
            RelatePlanCache::DEFAULT_TTL_MS
        ));
        // Backward clock jump must fail-open to re-applying instead of staying cached.
        assert!(cache.should_apply(
            &plan,
            &batch_v1,
            500,
            RelatePlanCache::DEFAULT_TTL_MS
        ));
        // TTL expiry must re-apply.
        assert!(cache.should_apply(
            &plan,
            &batch_v1,
            1_000 + RelatePlanCache::DEFAULT_TTL_MS,
            RelatePlanCache::DEFAULT_TTL_MS
        ));
    }
}
