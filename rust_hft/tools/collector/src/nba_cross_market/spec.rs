//! Immutable specification, fee schedules, team normalization, and JCS hashing
//! for the NBA Cross-Market Prediction Parity Shadow Scanner.

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

pub const SPEC_VERSION: &str = "monday.nba_cross_market.v1";
pub const EXECUTION_MODE: &str = "SHADOW_ONLY_ZERO_REAL_MONEY";

/// NBA slate-day rollover offset from UTC (`UTC-7h`).
///
/// US NBA evening games tip off from 19:00–22:30 EST (`00:00–03:30 UTC` next day) and finish
/// before `07:00 UTC` (02:00 EST / 03:00 EDT), while the next day's earliest matinee never
/// starts before `17:00 UTC`. Shifting by `-7h` keeps evening and West Coast slates pinned to
/// their true US calendar date across UTC midnight.
pub const NBA_SLATE_ROLLOVER_UTC_OFFSET_HOURS: i64 = 7;

/// Computes the active US NBA slate date (`YYYY-MM-DD`) from a UTC timestamp using the
/// `UTC-7h` overnight rollover boundary.
pub fn default_nba_slate_date_iso(now_utc: chrono::DateTime<chrono::Utc>) -> String {
    (now_utc - chrono::Duration::hours(NBA_SLATE_ROLLOVER_UTC_OFFSET_HOURS))
        .format("%Y-%m-%d")
        .to_string()
}

/// Computes `(today_slate, tomorrow_slate)` (`YYYY-MM-DD`) for multi-day pre-game NBA watchers
/// anchored to the `UTC-7h` US-Eastern slate boundary.
pub fn default_nba_slate_date_pair_iso(
    now_utc: chrono::DateTime<chrono::Utc>,
) -> (String, String) {
    let shifted = now_utc - chrono::Duration::hours(NBA_SLATE_ROLLOVER_UTC_OFFSET_HOURS);
    let today = shifted.format("%Y-%m-%d").to_string();
    let tomorrow = (shifted + chrono::Duration::days(1))
        .format("%Y-%m-%d")
        .to_string();
    (today, tomorrow)
}

/// Pre-game vs in-play safety window protecting resting quotes from court-side latency sniping.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClockSafetyWindow {
    PreGameSafe,
    TipoffFreeze,
    InPlayLive,
    PostGame,
    UnknownClock,
}

impl ClockSafetyWindow {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PreGameSafe => "pre_game_safe",
            Self::TipoffFreeze => "tipoff_freeze",
            Self::InPlayLive => "in_play_live",
            Self::PostGame => "post_game",
            Self::UnknownClock => "unknown_clock",
        }
    }
}

/// Cost-matched execution tier selected by the Weak-Signal L2 model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionAction {
    NoTrade,
    MakerZeroFeeBid,
    TakerShockSnipe,
}

impl ExecutionAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NoTrade => "no_trade",
            Self::MakerZeroFeeBid => "maker_zero_fee_bid",
            Self::TakerShockSnipe => "taker_shock_snipe",
        }
    }
}

/// Settlement rule parity check between Polymarket NBA winner contracts and Kalshi KXNBAGAME.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleAlignmentVerdict {
    pub passed: bool,
    pub poly_includes_overtime: bool,
    pub kalshi_aligned: bool,
    #[serde(default)]
    pub rules_sha256: String,
    pub postponement_clause_note: String,
    pub block_reason: Option<String>,
}

/// Immutable strategy and fee parameters for NBA cross-market weak-signal pricing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NbaCrossMarketSpec {
    pub spec_version: String,
    pub execution_mode: String,
    pub poly_taker_fee_rate: f64,
    pub poly_taker_fee_exponent: f64,
    pub poly_maker_fee_rate: f64,
    pub l2_ridge_lambda: f64,
    pub w_kalshi_logit: f64,
    pub w_sportsbook_logit: f64,
    pub w_bpi_logit: f64,
    pub injury_out_logit_penalty: f64,
    pub min_net_taker_edge_prob: f64,
    pub min_net_maker_edge_prob: f64,
    pub min_maker_mid_alpha_prob: f64,
    pub min_game_volume_usd: f64,
    pub tipoff_freeze_seconds: i64,
    pub reference_capital_usd: f64,
    pub max_per_game_usd: f64,
    pub kelly_fraction: f64,
}

impl Default for NbaCrossMarketSpec {
    fn default() -> Self {
        Self {
            spec_version: SPEC_VERSION.to_owned(),
            execution_mode: EXECUTION_MODE.to_owned(),
            poly_taker_fee_rate: 0.05,
            poly_taker_fee_exponent: 1.0,
            poly_maker_fee_rate: 0.0,
            l2_ridge_lambda: 1.0,
            w_kalshi_logit: 0.55,
            w_sportsbook_logit: 0.55,
            w_bpi_logit: 0.25,
            injury_out_logit_penalty: 0.07,
            min_net_taker_edge_prob: 0.018,
            min_net_maker_edge_prob: 0.016,
            min_maker_mid_alpha_prob: 0.012,
            min_game_volume_usd: 2_000.0,
            tipoff_freeze_seconds: 180,
            reference_capital_usd: 5_000.0,
            max_per_game_usd: 150.0,
            kelly_fraction: 0.25,
        }
    }
}

impl NbaCrossMarketSpec {
    pub fn validate(&self) -> Result<()> {
        if self.execution_mode != EXECUTION_MODE {
            bail!(
                "Invalid execution_mode '{}': NBA cross-market scanner is strictly {}",
                self.execution_mode,
                EXECUTION_MODE
            );
        }
        if !self.l2_ridge_lambda.is_finite() || self.l2_ridge_lambda <= 0.0 {
            bail!("l2_ridge_lambda must be finite and > 0");
        }
        if !self.reference_capital_usd.is_finite() || self.reference_capital_usd <= 0.0 {
            bail!("reference_capital_usd must be finite and > 0");
        }
        if !self.max_per_game_usd.is_finite()
            || self.max_per_game_usd <= 0.0
            || self.max_per_game_usd > self.reference_capital_usd
        {
            bail!("max_per_game_usd must lie in (0, reference_capital_usd]");
        }
        if !self.kelly_fraction.is_finite()
            || self.kelly_fraction <= 0.0
            || self.kelly_fraction > 0.5
        {
            bail!("kelly_fraction must lie in (0, 0.5]");
        }
        Ok(())
    }

    pub fn sha256(&self) -> Result<String> {
        let val = serde_json::to_value(self)?;
        Ok(sha256_jcs_value(&val))
    }
}

/// Polymarket Protocol V2 exact parabolic taker fee per share (`rate * (p * (1 - p))^exponent`).
/// For NBA sports (`rate = 0.05, exponent = 1.0`), peaks at `1.25c/share` at `p = 0.50`.
pub fn polymarket_v2_taker_fee_per_share(price: f64, rate: f64, exponent: f64) -> f64 {
    if !price.is_finite() || price <= 0.0 || price >= 1.0 || rate <= 0.0 {
        return 0.0;
    }
    let variance_term = (price * (1.0 - price)).max(0.0);
    rate * variance_term.powf(exponent)
}

/// Normalizes ESPN team abbreviations (`WSH`, `SA`, `UTAH`, `NY`, `NO`, `GS`)
/// to canonical 3-letter Polymarket/Kalshi NBA team codes.
pub fn normalize_espn_team_abbr(raw: &str) -> String {
    let up = raw.trim().to_ascii_uppercase();
    match up.as_str() {
        "GS" => "GSW".to_owned(),
        "NO" => "NOP".to_owned(),
        "NY" => "NYK".to_owned(),
        "SA" => "SAS".to_owned(),
        "UTAH" => "UTA".to_owned(),
        "WSH" => "WAS".to_owned(),
        _ => up,
    }
}

/// Converts a 1-based calendar month (`1..=12`) to Kalshi's 3-letter uppercase code.
pub fn kalshi_month_code(month: u32) -> Result<&'static str> {
    match month {
        1 => Ok("JAN"),
        2 => Ok("FEB"),
        3 => Ok("MAR"),
        4 => Ok("APR"),
        5 => Ok("MAY"),
        6 => Ok("JUN"),
        7 => Ok("JUL"),
        8 => Ok("AUG"),
        9 => Ok("SEP"),
        10 => Ok("OCT"),
        11 => Ok("NOV"),
        12 => Ok("DEC"),
        _ => bail!("Invalid calendar month: {month}"),
    }
}

/// Formats `YYYY-MM-DD`, away team, and home team into Kalshi's `KXNBAGAME-YYMMMDD<AWAY><HOME>` ticker.
pub fn build_kalshi_nba_event_ticker(date_iso: &str, away_team: &str, home_team: &str) -> Result<String> {
    let parts: Vec<&str> = date_iso.split('-').collect();
    if parts.len() != 3 || parts[0].len() != 4 || parts[2].len() != 2 {
        bail!("Expected YYYY-MM-DD date_iso, got '{date_iso}'");
    }
    let yy = &parts[0][2..4];
    let month: u32 = parts[1].parse()?;
    let mmm = kalshi_month_code(month)?;
    let dd = parts[2];
    Ok(format!(
        "KXNBAGAME-{yy}{mmm}{dd}{}{}",
        away_team.trim().to_ascii_uppercase(),
        home_team.trim().to_ascii_uppercase()
    ))
}

/// Serializes a JSON `Value` in strict compliance with RFC 8785 (JSON Canonicalization Scheme / JCS):
/// UTF-16 code-unit object key ordering and ECMA-262 §6.1.6.1.20 IEEE-754 `Number::toString` formatting
/// (`0.0 -> 0`, `-0.0 -> 0`, `1e-6 -> 0.000001`, `1e-7 -> 1e-7`, `1e21 -> 1e+21`).
pub fn canonical_jcs_string(value: &Value) -> String {
    let mut out = String::new();
    write_jcs_value(value, &mut out);
    out
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

pub fn sha256_jcs_value(value: &Value) -> String {
    let canonical = canonical_jcs_string(value);
    sha256_hex(canonical.as_bytes())
}

/// Formats a finite `f64` according to ECMA-262 `Number::toString` / RFC 8785 §3.2.2.3.
pub fn format_jcs_f64(value: f64) -> String {
    if !value.is_finite() {
        return "null".to_owned();
    }
    if value == 0.0 {
        return "0".to_owned();
    }
    let negative = value.is_sign_negative();
    let abs_val = value.abs();
    let sci = format!("{abs_val:e}");
    let (mantissa, exp_part) = sci
        .split_once('e')
        .expect("Rust {:e} format always contains 'e'");
    let sci_exp: i32 = exp_part
        .parse()
        .expect("Rust {:e} exponent is a valid i32");

    let mut digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    while digits.len() > 1 && digits.ends_with('0') {
        digits.pop();
    }
    let k = digits.len() as i32;
    let n = sci_exp + 1;

    let mut out = String::with_capacity(digits.len() + 8);
    if negative {
        out.push('-');
    }
    if k <= n && n <= 21 {
        out.push_str(&digits);
        for _ in 0..(n - k) {
            out.push('0');
        }
    } else if 0 < n && n < k {
        let split_idx = n as usize;
        out.push_str(&digits[..split_idx]);
        out.push('.');
        out.push_str(&digits[split_idx..]);
    } else if -6 < n && n <= 0 {
        out.push_str("0.");
        for _ in 0..(-n) {
            out.push('0');
        }
        out.push_str(&digits);
    } else {
        out.push_str(&digits[..1]);
        if k > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        out.push('e');
        if sci_exp >= 0 {
            out.push('+');
            out.push_str(&sci_exp.to_string());
        } else {
            out.push_str(&sci_exp.to_string());
        }
    }
    out
}

fn write_jcs_value(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                if i.unsigned_abs() <= 9_007_199_254_740_991 {
                    out.push_str(&i.to_string());
                } else {
                    out.push_str(&format_jcs_f64(i as f64));
                }
            } else if let Some(u) = n.as_u64() {
                if u <= 9_007_199_254_740_991 {
                    out.push_str(&u.to_string());
                } else {
                    out.push_str(&format_jcs_f64(u as f64));
                }
            } else if let Some(f) = n.as_f64() {
                out.push_str(&format_jcs_f64(f));
            } else {
                out.push_str(&n.to_string());
            }
        }
        Value::String(s) => {
            out.push_str(&serde_json::to_string(s).expect("valid JSON string escape"));
        }
        Value::Array(items) => {
            out.push('[');
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                write_jcs_value(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
            for (idx, key) in keys.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(*key).expect("valid JSON key escape"));
                out.push(':');
                write_jcs_value(&map[*key], out);
            }
            out.push('}');
        }
    }
}
