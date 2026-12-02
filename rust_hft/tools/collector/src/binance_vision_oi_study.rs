//! Governed historical Binance Vision cross-sectional OI + Spot CVD + Basis event study.
//!
//! This module collects official `data.binance.vision` archives (`metrics`, USD-M `5m klines`,
//! Spot `5m klines`, and USD-M `5m premiumIndexKlines`), verifies every `.zip` payload against
//! its official `.CHECKSUM` SHA-256 sidecar, aligns timestamps strictly by point-in-time (PIT)
//! candle/snapshot availability without forward-filling gaps, and evaluates multi-horizon OI
//! (`4h`, `1h`, `15m`, `10m`) + Spot CVD + Basis fast-trend hypotheses against unscreened
//! baselines and round-trip transaction costs.

use anyhow::{bail, Context, Result};
use chrono::{NaiveDate, NaiveDateTime, TimeZone, Utc};
use flate2::read::DeflateDecoder;
use futures::{stream, StreamExt, TryStreamExt};
use reqwest::{redirect::Policy, Client, StatusCode};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tracing::{info, warn};

pub const BINANCE_VISION_ORIGIN: &str = "https://data.binance.vision";
pub const BINANCE_VISION_S3_LIST_URL: &str =
    "https://s3-ap-northeast-1.amazonaws.com/data.binance.vision";
pub const BAR_INTERVAL_MS: i64 = 300_000; // 5 minutes
pub const BARS_PER_DAY: usize = 288;
pub const ZSCORE_WINDOW_BARS: usize = 7 * BARS_PER_DAY; // 2,016 bars = 7 days
pub const ZSCORE_MIN_VALID_BARS: usize = 2 * BARS_PER_DAY; // 576 bars = 2 days minimum warmup
pub const MAX_UNCOMPRESSED_CSV_BYTES: usize = 64 * 1024 * 1024; // 64 MiB zip-bomb guard

const EXCLUDED_BASES: &[&str] = &[
    "BTC", "ETH", "USDC", "FDUSD", "BUSD", "TUSD", "USDP", "USDT", "DAI", "EUR", "AEUR", "PAXG",
    "XAU", "XAG", "BTCDOM", "DEFI", "WBTC",
];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SymbolPairBinding {
    pub usdm_symbol: String,
    pub spot_symbol: String,
    pub anchor_date: String,
    pub anchor_usdm_quote_volume: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArchiveVerificationRecord {
    pub relative_path: String,
    pub sha256: String,
    pub bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CollectionManifest {
    pub schema: String,
    pub source_origin: String,
    pub anchor_date: String,
    pub warmup_start_date: String,
    pub eval_start_date: String,
    pub eval_end_date: String,
    pub min_listing_age_days: i64,
    pub min_anchor_quote_volume: f64,
    pub selected_symbols: Vec<SymbolPairBinding>,
    pub verified_archives_count: usize,
    pub missing_archives_count: usize,
    pub manifest_sha256: String,
}

#[derive(Debug, Clone, Copy)]
pub struct Kline5m {
    pub open_time_ms: i64,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    pub quote_volume: f64,
    pub taker_buy_quote_volume: f64,
}

impl Kline5m {
    pub fn available_time_ms(&self) -> i64 {
        self.open_time_ms + BAR_INTERVAL_MS
    }

    pub fn net_taker_quote(&self) -> f64 {
        2.0 * self.taker_buy_quote_volume - self.quote_volume
    }
}

#[derive(Debug, Clone, Copy)]
pub struct MetricSnapshot5m {
    pub available_time_ms: i64,
    pub sum_open_interest: f64,
    pub sum_open_interest_value: f64,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct AlignedSlot5m {
    pub available_time_ms: i64,
    pub perp: Option<Kline5m>,
    pub spot: Option<Kline5m>,
    pub basis_close: Option<f64>,
    pub metric: Option<MetricSnapshot5m>,
}

/// Extract the single CSV entry from a standard PKZIP archive using the End of Central Directory
/// (`0x06054b50`) + Central Directory Header (`0x02014b50`) + Local Header (`0x04034b50`),
/// verifying CRC-32 and enforcing `MAX_UNCOMPRESSED_CSV_BYTES`.
pub fn extract_single_csv_from_zip(zip_bytes: &[u8]) -> Result<Vec<u8>> {
    if zip_bytes.len() < 22 {
        bail!("zip archive too small ({} bytes)", zip_bytes.len());
    }
    let search_back = zip_bytes.len().min(65_557);
    let tail_start = zip_bytes.len() - search_back;
    let mut eocd_pos = None;
    for idx in (tail_start..=zip_bytes.len() - 22).rev() {
        if zip_bytes[idx..idx + 4] == [0x50, 0x4b, 0x05, 0x06] {
            eocd_pos = Some(idx);
            break;
        }
    }
    let eocd = eocd_pos.context("zip archive missing End of Central Directory signature")?;
    let total_entries = u16::from_le_bytes([zip_bytes[eocd + 10], zip_bytes[eocd + 11]]);
    if total_entries != 1 {
        bail!("expected exactly 1 CSV entry in zip archive, found {total_entries}");
    }
    let cd_offset = u32::from_le_bytes([
        zip_bytes[eocd + 16],
        zip_bytes[eocd + 17],
        zip_bytes[eocd + 18],
        zip_bytes[eocd + 19],
    ]) as usize;
    if cd_offset + 46 > zip_bytes.len()
        || zip_bytes[cd_offset..cd_offset + 4] != [0x50, 0x4b, 0x01, 0x02]
    {
        bail!("invalid Central Directory header in zip archive");
    }
    let compression_method =
        u16::from_le_bytes([zip_bytes[cd_offset + 10], zip_bytes[cd_offset + 11]]);
    let expected_crc32 = u32::from_le_bytes([
        zip_bytes[cd_offset + 16],
        zip_bytes[cd_offset + 17],
        zip_bytes[cd_offset + 18],
        zip_bytes[cd_offset + 19],
    ]);
    let compressed_size = u32::from_le_bytes([
        zip_bytes[cd_offset + 20],
        zip_bytes[cd_offset + 21],
        zip_bytes[cd_offset + 22],
        zip_bytes[cd_offset + 23],
    ]) as usize;
    let uncompressed_size = u32::from_le_bytes([
        zip_bytes[cd_offset + 24],
        zip_bytes[cd_offset + 25],
        zip_bytes[cd_offset + 26],
        zip_bytes[cd_offset + 27],
    ]) as usize;
    if uncompressed_size > MAX_UNCOMPRESSED_CSV_BYTES {
        bail!(
            "uncompressed CSV size {} exceeds safety bound {}",
            uncompressed_size,
            MAX_UNCOMPRESSED_CSV_BYTES
        );
    }
    let local_header_offset = u32::from_le_bytes([
        zip_bytes[cd_offset + 42],
        zip_bytes[cd_offset + 43],
        zip_bytes[cd_offset + 44],
        zip_bytes[cd_offset + 45],
    ]) as usize;
    if local_header_offset + 30 > zip_bytes.len()
        || zip_bytes[local_header_offset..local_header_offset + 4] != [0x50, 0x4b, 0x03, 0x04]
    {
        bail!("invalid Local File header in zip archive");
    }
    let file_name_len = u16::from_le_bytes([
        zip_bytes[local_header_offset + 26],
        zip_bytes[local_header_offset + 27],
    ]) as usize;
    let extra_len = u16::from_le_bytes([
        zip_bytes[local_header_offset + 28],
        zip_bytes[local_header_offset + 29],
    ]) as usize;
    let data_start = local_header_offset
        .checked_add(30)
        .and_then(|v| v.checked_add(file_name_len))
        .and_then(|v| v.checked_add(extra_len))
        .context("zip local header offset overflow")?;
    let data_end = data_start
        .checked_add(compressed_size)
        .context("zip compressed data slice overflow")?;
    if data_end > zip_bytes.len() {
        bail!("zip compressed payload truncated");
    }
    let payload = &zip_bytes[data_start..data_end];
    let mut out = Vec::with_capacity(uncompressed_size);
    match compression_method {
        0 => out.extend_from_slice(payload),
        8 => {
            let mut decoder =
                DeflateDecoder::new(payload).take((MAX_UNCOMPRESSED_CSV_BYTES + 1) as u64);
            decoder
                .read_to_end(&mut out)
                .context("deflate decompression failed")?;
        }
        other => bail!("unsupported zip compression method {other}"),
    }
    if out.len() != uncompressed_size {
        bail!(
            "decompressed length mismatch: expected {}, got {}",
            uncompressed_size,
            out.len()
        );
    }
    let actual_crc32 = crc32_ieee(&out);
    if actual_crc32 != expected_crc32 {
        bail!(
            "zip payload CRC-32 mismatch: expected {:08x}, got {:08x}",
            expected_crc32,
            actual_crc32
        );
    }
    Ok(out)
}

fn crc32_ieee(bytes: &[u8]) -> u32 {
    let mut crc: u32 = 0xffff_ffff;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

pub fn parse_checksum_hex(checksum_text: &str) -> Result<String> {
    let token = checksum_text
        .split_whitespace()
        .next()
        .context("empty .CHECKSUM response")?
        .to_ascii_lowercase();
    if token.len() != 64 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("invalid SHA-256 hex in .CHECKSUM: {token}");
    }
    Ok(token)
}

pub fn verify_bytes_sha256(bytes: &[u8], expected_hex: &str) -> Result<String> {
    let expected = parse_checksum_hex(expected_hex)?;
    let actual = hex::encode(Sha256::digest(bytes));
    if actual != expected {
        bail!("SHA-256 mismatch: expected {expected}, got {actual}");
    }
    Ok(actual)
}

/// Normalize Binance timestamp (milliseconds vs post-2025-01-01 Spot microseconds) to milliseconds.
pub fn normalize_binance_timestamp_ms(raw: i64) -> Result<i64> {
    if raw <= 0 {
        bail!("timestamp must be positive: {raw}");
    }
    if raw >= 100_000_000_000_000 {
        if raw % 1_000 != 0 {
            // Close timestamps like 1795997099999999 normalize via integer division to ms.
            Ok(raw / 1_000)
        } else {
            Ok(raw / 1_000)
        }
    } else {
        Ok(raw)
    }
}

pub fn parse_kline_5m_csv(csv_bytes: &[u8], require_positive_prices: bool) -> Result<Vec<Kline5m>> {
    let text = std::str::from_utf8(csv_bytes).context("kline CSV is not valid UTF-8")?;
    let mut rows = Vec::new();
    let mut prev_open_ms: Option<i64> = None;
    for (line_idx, raw_line) in text.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if line_idx == 0 && line.starts_with("open_time") {
            continue;
        }
        let cols: Vec<&str> = line.split(',').collect();
        if cols.len() < 11 {
            bail!(
                "kline CSV line {} has {} columns (< 11)",
                line_idx + 1,
                cols.len()
            );
        }
        let raw_open: i64 = cols[0]
            .parse()
            .with_context(|| format!("invalid open_time on line {}", line_idx + 1))?;
        let open_time_ms = normalize_binance_timestamp_ms(raw_open)?;
        if open_time_ms % BAR_INTERVAL_MS != 0 {
            bail!(
                "5m kline open_time_ms {open_time_ms} is not aligned to 300_000ms on line {}",
                line_idx + 1
            );
        }
        if let Some(prev) = prev_open_ms {
            if open_time_ms <= prev {
                bail!(
                    "non-monotonic kline open_time_ms {open_time_ms} <= {prev} on line {}",
                    line_idx + 1
                );
            }
        }
        prev_open_ms = Some(open_time_ms);

        let open: f64 = cols[1].parse().context("invalid open")?;
        let high: f64 = cols[2].parse().context("invalid high")?;
        let low: f64 = cols[3].parse().context("invalid low")?;
        let close: f64 = cols[4].parse().context("invalid close")?;
        let quote_volume: f64 = cols[7].parse().context("invalid quote_volume")?;
        let taker_buy_quote_volume: f64 =
            cols[10].parse().context("invalid taker_buy_quote_volume")?;

        if !open.is_finite()
            || !high.is_finite()
            || !low.is_finite()
            || !close.is_finite()
            || !quote_volume.is_finite()
            || !taker_buy_quote_volume.is_finite()
        {
            bail!("non-finite kline value on line {}", line_idx + 1);
        }
        if require_positive_prices && (open <= 0.0 || high <= 0.0 || low <= 0.0 || close <= 0.0) {
            bail!("non-positive kline price on line {}", line_idx + 1);
        }
        if high + 1e-12 < low || high + 1e-12 < open.max(close) || low - 1e-12 > open.min(close) {
            bail!("invalid OHLC relationship on line {}", line_idx + 1);
        }
        if quote_volume < 0.0
            || taker_buy_quote_volume < 0.0
            || taker_buy_quote_volume > quote_volume * 1.000_001 + 1e-6
        {
            bail!(
                "invalid quote/taker_buy volume ({quote_volume}, {taker_buy_quote_volume}) on line {}",
                line_idx + 1
            );
        }
        rows.push(Kline5m {
            open_time_ms,
            open,
            high,
            low,
            close,
            quote_volume,
            taker_buy_quote_volume: taker_buy_quote_volume.min(quote_volume),
        });
    }
    Ok(rows)
}

pub fn parse_metrics_5m_csv(
    csv_bytes: &[u8],
    expected_symbol: &str,
) -> Result<Vec<MetricSnapshot5m>> {
    let text = std::str::from_utf8(csv_bytes).context("metrics CSV is not valid UTF-8")?;
    // Binance exports daily `metrics` CSVs shard-by-shard (not sorted by `create_time`).
    // Collect into a BTreeMap keyed by `available_time_ms`; if duplicate timestamps disagree,
    // mark that slot ambiguous (`None`) rather than guessing which shard won.
    let mut by_ts: BTreeMap<i64, Option<MetricSnapshot5m>> = BTreeMap::new();
    for (line_idx, raw_line) in text.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if line_idx == 0 && line.starts_with("create_time") {
            continue;
        }
        let cols: Vec<&str> = line.split(',').collect();
        if cols.len() < 4 {
            bail!(
                "metrics CSV line {} has {} columns (< 4)",
                line_idx + 1,
                cols.len()
            );
        }
        if cols[1].trim() != expected_symbol {
            bail!(
                "metrics symbol mismatch on line {}: expected {expected_symbol}, got {}",
                line_idx + 1,
                cols[1]
            );
        }
        let dt = NaiveDateTime::parse_from_str(cols[0].trim(), "%Y-%m-%d %H:%M:%S")
            .with_context(|| format!("invalid metrics create_time on line {}", line_idx + 1))?;
        let bucket_open_ms = Utc.from_utc_datetime(&dt).timestamp_millis();
        if bucket_open_ms % BAR_INTERVAL_MS != 0 {
            continue;
        }
        // Binance Vision daily `metrics` spans 288 rows (`00:00:00 .. 23:55:00`) labeled by
        // 5m bucket open time (`open_time_ms`), with `sum_open_interest_value / sum_open_interest`
        // matching `kline[create_time].close`; true PIT availability is `bucket_open_ms + 5m`.
        let available_time_ms = bucket_open_ms + BAR_INTERVAL_MS;
        if cols[2].trim().is_empty() || cols[3].trim().is_empty() {
            continue;
        }
        let sum_open_interest: f64 = cols[2]
            .trim()
            .parse()
            .with_context(|| format!("invalid sum_open_interest on line {}", line_idx + 1))?;
        let sum_open_interest_value: f64 = cols[3]
            .trim()
            .parse()
            .with_context(|| format!("invalid sum_open_interest_value on line {}", line_idx + 1))?;
        if !sum_open_interest.is_finite()
            || !sum_open_interest_value.is_finite()
            || sum_open_interest <= 0.0
            || sum_open_interest_value <= 0.0
        {
            continue;
        }
        let snap = MetricSnapshot5m {
            available_time_ms,
            sum_open_interest,
            sum_open_interest_value,
        };
        match by_ts.get_mut(&available_time_ms) {
            None => {
                by_ts.insert(available_time_ms, Some(snap));
            }
            Some(Some(existing)) => {
                let oi_conflict = (existing.sum_open_interest - snap.sum_open_interest).abs()
                    > 1e-6 * existing.sum_open_interest.max(1.0);
                let val_conflict =
                    (existing.sum_open_interest_value - snap.sum_open_interest_value).abs()
                        > 1e-4 * existing.sum_open_interest_value.max(1.0);
                if oi_conflict || val_conflict {
                    *by_ts.get_mut(&available_time_ms).expect("present") = None;
                }
            }
            Some(None) => {}
        }
    }
    Ok(by_ts.into_values().flatten().collect())
}

pub fn map_usdm_to_spot_symbol(
    usdm_symbol: &str,
    spot_symbols: &BTreeSet<String>,
) -> Option<String> {
    if !usdm_symbol.ends_with("USDT") {
        return None;
    }
    let base = &usdm_symbol[..usdm_symbol.len() - 4];
    if EXCLUDED_BASES.contains(&base) {
        return None;
    }
    let stripped_base = base
        .strip_prefix("1000000")
        .or_else(|| base.strip_prefix("1000"))
        .unwrap_or(base);
    if EXCLUDED_BASES.contains(&stripped_base) {
        return None;
    }
    if spot_symbols.contains(usdm_symbol) {
        return Some(usdm_symbol.to_owned());
    }
    for prefix in ["1000000", "1000"] {
        if let Some(rest) = base.strip_prefix(prefix) {
            let candidate = format!("{rest}USDT");
            if spot_symbols.contains(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

fn parse_xml_tags(xml: &str, open_tag: &str, close_tag: &str) -> Vec<String> {
    let mut results = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find(open_tag) {
        let after = &rest[start + open_tag.len()..];
        let Some(end) = after.find(close_tag) else {
            break;
        };
        results.push(after[..end].to_owned());
        rest = &after[end + close_tag.len()..];
    }
    results
}

#[derive(Clone)]
pub struct VisionArchiveClient {
    http: Client,
    cache_dir: PathBuf,
}

#[derive(Debug, Clone)]
pub enum FetchOutcome {
    Verified {
        relative_path: String,
        sha256: String,
        zip_bytes: Vec<u8>,
    },
    NotFound {
        relative_path: String,
    },
}

impl VisionArchiveClient {
    pub fn new(cache_dir: PathBuf, timeout: Duration) -> Result<Self> {
        let http = Client::builder()
            .timeout(timeout)
            .user_agent("Monday-BinanceVision-OIStudy/1.0")
            .redirect(Policy::none())
            .build()
            .context("failed to build Vision HTTP client")?;
        fs::create_dir_all(cache_dir.join("raw")).context("failed to create raw cache dir")?;
        Ok(Self { http, cache_dir })
    }

    pub async fn list_s3_symbols(&self, prefix: &str) -> Result<BTreeSet<String>> {
        let mut symbols = BTreeSet::new();
        let mut marker = String::new();
        loop {
            let mut req = self.http.get(BINANCE_VISION_S3_LIST_URL).query(&[
                ("delimiter", "/"),
                ("prefix", prefix),
                ("max-keys", "1000"),
            ]);
            if !marker.is_empty() {
                req = req.query(&[("marker", marker.as_str())]);
            }
            let xml = req
                .send()
                .await
                .with_context(|| format!("S3 list failed for prefix {prefix}"))?
                .error_for_status()
                .with_context(|| format!("S3 list non-200 for prefix {prefix}"))?
                .text()
                .await
                .context("failed to read S3 XML body")?;

            for p in parse_xml_tags(&xml, "<Prefix>", "</Prefix>") {
                if let Some(rest) = p.strip_prefix(prefix) {
                    let sym = rest.trim_end_matches('/');
                    if !sym.is_empty() && sym.bytes().all(|b| b.is_ascii_alphanumeric()) {
                        symbols.insert(sym.to_owned());
                    }
                }
            }
            let is_truncated = parse_xml_tags(&xml, "<IsTruncated>", "</IsTruncated>")
                .first()
                .is_some_and(|v| v.eq_ignore_ascii_case("true"));
            if !is_truncated {
                break;
            }
            let Some(next_marker) = parse_xml_tags(&xml, "<NextMarker>", "</NextMarker>")
                .into_iter()
                .next()
            else {
                break;
            };
            marker = next_marker;
        }
        Ok(symbols)
    }

    pub async fn fetch_verified_zip(&self, relative_path: &str) -> Result<FetchOutcome> {
        let zip_disk = self.cache_dir.join("raw").join(relative_path);
        let checksum_rel = format!("{relative_path}.CHECKSUM");
        let checksum_disk = self.cache_dir.join("raw").join(&checksum_rel);
        let missing_marker = self
            .cache_dir
            .join("raw")
            .join(format!("{relative_path}.404"));

        if zip_disk.exists() && checksum_disk.exists() {
            let zip_bytes = fs::read(&zip_disk)
                .with_context(|| format!("read cached {}", zip_disk.display()))?;
            let checksum_text = fs::read_to_string(&checksum_disk)
                .with_context(|| format!("read cached {}", checksum_disk.display()))?;
            let sha256 = verify_bytes_sha256(&zip_bytes, &checksum_text)
                .with_context(|| format!("cached archive tampered: {relative_path}"))?;
            return Ok(FetchOutcome::Verified {
                relative_path: relative_path.to_owned(),
                sha256,
                zip_bytes,
            });
        }
        if missing_marker.exists() {
            return Ok(FetchOutcome::NotFound {
                relative_path: relative_path.to_owned(),
            });
        }

        let zip_url = format!("{BINANCE_VISION_ORIGIN}/{relative_path}");
        let checksum_url = format!("{BINANCE_VISION_ORIGIN}/{checksum_rel}");

        let mut last_err = None;
        for attempt in 0..3 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(300 * (1 << attempt))).await;
            }
            let zip_resp = match self.http.get(&zip_url).send().await {
                Ok(resp) => resp,
                Err(err) => {
                    last_err = Some(anyhow::anyhow!("GET {zip_url}: {err}"));
                    continue;
                }
            };
            if zip_resp.status() == StatusCode::NOT_FOUND {
                if let Some(parent) = missing_marker.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                let _ = fs::write(&missing_marker, b"404\n");
                return Ok(FetchOutcome::NotFound {
                    relative_path: relative_path.to_owned(),
                });
            }
            if !zip_resp.status().is_success() {
                last_err = Some(anyhow::anyhow!(
                    "GET {zip_url} returned HTTP {}",
                    zip_resp.status()
                ));
                continue;
            }
            let zip_bytes = match zip_resp.bytes().await {
                Ok(b) => b.to_vec(),
                Err(err) => {
                    last_err = Some(anyhow::anyhow!("read body {zip_url}: {err}"));
                    continue;
                }
            };

            let cs_resp = match self.http.get(&checksum_url).send().await {
                Ok(resp) => resp,
                Err(err) => {
                    last_err = Some(anyhow::anyhow!("GET {checksum_url}: {err}"));
                    continue;
                }
            };
            if !cs_resp.status().is_success() {
                last_err = Some(anyhow::anyhow!(
                    "GET {checksum_url} returned HTTP {}",
                    cs_resp.status()
                ));
                continue;
            }
            let cs_text = match cs_resp.text().await {
                Ok(t) => t,
                Err(err) => {
                    last_err = Some(anyhow::anyhow!("read body {checksum_url}: {err}"));
                    continue;
                }
            };

            let sha256 = verify_bytes_sha256(&zip_bytes, &cs_text)
                .with_context(|| format!("SHA-256 verification failed for {relative_path}"))?;

            if let Some(parent) = zip_disk.parent() {
                fs::create_dir_all(parent)?;
            }
            atomic_write(&zip_disk, &zip_bytes)?;
            atomic_write(&checksum_disk, cs_text.as_bytes())?;
            return Ok(FetchOutcome::Verified {
                relative_path: relative_path.to_owned(),
                sha256,
                zip_bytes,
            });
        }
        Err(last_err.unwrap_or_else(|| anyhow::anyhow!("exhausted retries for {relative_path}")))
    }
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_extension(format!(
        "{}.tmp.{}",
        path.extension().and_then(|e| e.to_str()).unwrap_or("bin"),
        std::process::id()
    ));
    fs::write(&tmp, bytes).with_context(|| format!("write temp {}", tmp.display()))?;
    fs::rename(&tmp, path).with_context(|| format!("rename temp to {}", path.display()))?;
    Ok(())
}

pub fn usdm_metrics_daily_path(symbol: &str, date: NaiveDate) -> String {
    let d = date.format("%Y-%m-%d");
    format!("data/futures/um/daily/metrics/{symbol}/{symbol}-metrics-{d}.zip")
}

pub fn usdm_klines_daily_path(symbol: &str, date: NaiveDate) -> String {
    let d = date.format("%Y-%m-%d");
    format!("data/futures/um/daily/klines/{symbol}/5m/{symbol}-5m-{d}.zip")
}

pub fn usdm_klines_monthly_path(symbol: &str, year_month: &str) -> String {
    format!("data/futures/um/monthly/klines/{symbol}/5m/{symbol}-5m-{year_month}.zip")
}

pub fn spot_klines_daily_path(symbol: &str, date: NaiveDate) -> String {
    let d = date.format("%Y-%m-%d");
    format!("data/spot/daily/klines/{symbol}/5m/{symbol}-5m-{d}.zip")
}

pub fn spot_klines_monthly_path(symbol: &str, year_month: &str) -> String {
    format!("data/spot/monthly/klines/{symbol}/5m/{symbol}-5m-{year_month}.zip")
}

pub fn premium_klines_daily_path(symbol: &str, date: NaiveDate) -> String {
    let d = date.format("%Y-%m-%d");
    format!("data/futures/um/daily/premiumIndexKlines/{symbol}/5m/{symbol}-5m-{d}.zip")
}

pub fn premium_klines_monthly_path(symbol: &str, year_month: &str) -> String {
    format!("data/futures/um/monthly/premiumIndexKlines/{symbol}/5m/{symbol}-5m-{year_month}.zip")
}

#[derive(Debug, Clone)]
pub struct CollectConfig {
    pub cache_dir: PathBuf,
    pub warmup_start: NaiveDate,
    pub eval_start: NaiveDate,
    pub eval_end: NaiveDate,
    pub min_listing_age_days: i64,
    pub min_anchor_quote_volume: f64,
    pub max_symbols: usize,
    pub concurrency: usize,
}

/// Discover liquid altcoin pairs as of `eval_start` (without peeking into future survival/returns)
/// and collect SHA-256 verified archives across `[warmup_start, eval_end]`.
pub async fn collect_cross_sectional_dataset(cfg: &CollectConfig) -> Result<CollectionManifest> {
    if cfg.warmup_start >= cfg.eval_start || cfg.eval_start > cfg.eval_end {
        bail!("invalid date ordering: warmup_start < eval_start <= eval_end required");
    }
    let client = Arc::new(VisionArchiveClient::new(
        cfg.cache_dir.clone(),
        Duration::from_secs(25),
    )?);

    info!("Listing USD-M metrics and Spot kline symbol universes on data.binance.vision...");
    let (usdm_syms, spot_syms) = tokio::try_join!(
        client.list_s3_symbols("data/futures/um/daily/metrics/"),
        client.list_s3_symbols("data/spot/daily/klines/")
    )?;
    let candidates: Vec<(String, String)> = usdm_syms
        .iter()
        .filter_map(|u| map_usdm_to_spot_symbol(u, &spot_syms).map(|s| (u.clone(), s)))
        .collect();
    info!(
        usdm_count = usdm_syms.len(),
        spot_count = spot_syms.len(),
        paired_altcoins = candidates.len(),
        "Discovered paired USD-M + Spot altcoin candidates"
    );

    let anchor_date = cfg
        .eval_start
        .pred_opt()
        .context("eval_start has no preceding completed calendar day")?;
    if anchor_date < cfg.warmup_start {
        bail!(
            "warmup_start ({}) must be on or before anchor_date ({anchor_date})",
            cfg.warmup_start
        );
    }
    let listing_gate_date = anchor_date - chrono::Duration::days(cfg.min_listing_age_days);

    info!(
        anchor_date = %anchor_date,
        listing_gate_date = %listing_gate_date,
        "Screening point-in-time eligibility & 24h volume on completed pre-eval anchor_date..."
    );

    let mut eligible: Vec<SymbolPairBinding> = stream::iter(candidates)
        .map(|(usdm_sym, spot_sym)| {
            let client = Arc::clone(&client);
            async move {
                // Must already trade on both USD-M and Spot at `listing_gate_date` (>= N days old).
                // Propagate network, checksum, and parse errors fail-closed; only HTTP 404 or
                // sub-threshold volume/bar-count disqualifies a candidate cleanly.
                let gate_metrics = client
                    .fetch_verified_zip(&usdm_metrics_daily_path(&usdm_sym, listing_gate_date))
                    .await?;
                if matches!(gate_metrics, FetchOutcome::NotFound { .. }) {
                    return Ok::<Option<SymbolPairBinding>, anyhow::Error>(None);
                }
                let gate_spot = client
                    .fetch_verified_zip(&spot_klines_daily_path(&spot_sym, listing_gate_date))
                    .await?;
                if matches!(gate_spot, FetchOutcome::NotFound { .. }) {
                    return Ok(None);
                }
                let anchor_kline = client
                    .fetch_verified_zip(&usdm_klines_daily_path(&usdm_sym, anchor_date))
                    .await?;
                let FetchOutcome::Verified { zip_bytes, .. } = anchor_kline else {
                    return Ok(None);
                };
                let anchor_spot = client
                    .fetch_verified_zip(&spot_klines_daily_path(&spot_sym, anchor_date))
                    .await?;
                if matches!(anchor_spot, FetchOutcome::NotFound { .. }) {
                    return Ok(None);
                }
                let anchor_metrics = client
                    .fetch_verified_zip(&usdm_metrics_daily_path(&usdm_sym, anchor_date))
                    .await?;
                if matches!(anchor_metrics, FetchOutcome::NotFound { .. }) {
                    return Ok(None);
                }

                let csv = extract_single_csv_from_zip(&zip_bytes)
                    .with_context(|| format!("extract anchor kline zip for {usdm_sym}"))?;
                let bars = parse_kline_5m_csv(&csv, true)
                    .with_context(|| format!("parse anchor kline CSV for {usdm_sym}"))?;
                if bars.len() < 240 {
                    return Ok(None);
                }
                let quote_vol_24h: f64 = bars.iter().map(|b| b.quote_volume).sum();
                if quote_vol_24h < cfg.min_anchor_quote_volume {
                    return Ok(None);
                }
                Ok(Some(SymbolPairBinding {
                    usdm_symbol: usdm_sym,
                    spot_symbol: spot_sym,
                    anchor_date: anchor_date.format("%Y-%m-%d").to_string(),
                    anchor_usdm_quote_volume: quote_vol_24h,
                }))
            }
        })
        .buffer_unordered(cfg.concurrency)
        .try_filter_map(|opt| async move { Ok(opt) })
        .try_collect()
        .await?;

    eligible.sort_by(|a, b| {
        b.anchor_usdm_quote_volume
            .partial_cmp(&a.anchor_usdm_quote_volume)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.usdm_symbol.cmp(&b.usdm_symbol))
    });
    eligible.truncate(cfg.max_symbols);

    if eligible.is_empty() {
        bail!("no symbols passed anchor_date point-in-time liquidity screening");
    }
    info!(
        selected = eligible.len(),
        top_symbol = %eligible[0].usdm_symbol,
        top_vol_musd = eligible[0].anchor_usdm_quote_volume / 1e6,
        floor_symbol = %eligible.last().expect("non-empty").usdm_symbol,
        floor_vol_musd = eligible.last().expect("non-empty").anchor_usdm_quote_volume / 1e6,
        "Selected point-in-time universe on anchor_date"
    );

    // Partition [warmup_start, eval_end] into full calendar months (for monthly kline zips)
    // plus partial leading/trailing days, while metrics always fetch daily zips.
    let (full_months, partial_days) = partition_months_and_days(cfg.warmup_start, cfg.eval_end);
    let all_days = each_day(cfg.warmup_start, cfg.eval_end);

    let mut verified_records: BTreeMap<String, ArchiveVerificationRecord> = BTreeMap::new();
    let mut missing_paths: BTreeSet<String> = BTreeSet::new();

    // 1. Fetch daily metrics for all days across selected symbols.
    let mut metric_tasks = Vec::with_capacity(eligible.len() * all_days.len());
    for pair in &eligible {
        for &day in &all_days {
            metric_tasks.push(usdm_metrics_daily_path(&pair.usdm_symbol, day));
        }
        for &day in &partial_days {
            metric_tasks.push(usdm_klines_daily_path(&pair.usdm_symbol, day));
            metric_tasks.push(spot_klines_daily_path(&pair.spot_symbol, day));
            metric_tasks.push(premium_klines_daily_path(&pair.usdm_symbol, day));
        }
    }

    // 2. Fetch monthly klines (USD-M, Spot, PremiumIndex) for full months; if any monthly zip is 404
    // (e.g. mid-month delisting), fallback to daily zips for that symbol-month so partial pre-delisting
    // bars are preserved without survivorship bias.
    #[derive(Clone)]
    enum MonthSeries {
        Usdm(String, String),
        Spot(String, String),
        Premium(String, String),
    }
    let mut month_tasks = Vec::new();
    for pair in &eligible {
        for ym in &full_months {
            month_tasks.push(MonthSeries::Usdm(pair.usdm_symbol.clone(), ym.clone()));
            month_tasks.push(MonthSeries::Spot(pair.spot_symbol.clone(), ym.clone()));
            month_tasks.push(MonthSeries::Premium(pair.usdm_symbol.clone(), ym.clone()));
        }
    }

    info!(
        monthly_archives = month_tasks.len(),
        daily_archives = metric_tasks.len(),
        "Downloading and verifying SHA-256 checksums from data.binance.vision..."
    );

    let mut fallback_daily_paths = Vec::new();
    let month_outcomes: Vec<Result<(FetchOutcome, MonthSeries)>> = stream::iter(month_tasks)
        .map(|ms| {
            let client = Arc::clone(&client);
            async move {
                let path = match &ms {
                    MonthSeries::Usdm(s, ym) => usdm_klines_monthly_path(s, ym),
                    MonthSeries::Spot(s, ym) => spot_klines_monthly_path(s, ym),
                    MonthSeries::Premium(s, ym) => premium_klines_monthly_path(s, ym),
                };
                let outcome = client.fetch_verified_zip(&path).await?;
                Ok((outcome, ms))
            }
        })
        .buffer_unordered(cfg.concurrency)
        .collect()
        .await;

    for res in month_outcomes {
        let (outcome, ms) = res?;
        match outcome {
            FetchOutcome::Verified {
                relative_path,
                sha256,
                zip_bytes,
            } => {
                verified_records.insert(
                    relative_path.clone(),
                    ArchiveVerificationRecord {
                        relative_path,
                        sha256,
                        bytes: zip_bytes.len() as u64,
                    },
                );
            }
            FetchOutcome::NotFound { relative_path } => {
                missing_paths.insert(relative_path);
                let (sym_days, kind) = match ms {
                    MonthSeries::Usdm(s, ym) => (days_in_year_month(&ym)?, (0u8, s)),
                    MonthSeries::Spot(s, ym) => (days_in_year_month(&ym)?, (1u8, s)),
                    MonthSeries::Premium(s, ym) => (days_in_year_month(&ym)?, (2u8, s)),
                };
                for d in sym_days {
                    let p = match kind.0 {
                        0 => usdm_klines_daily_path(&kind.1, d),
                        1 => spot_klines_daily_path(&kind.1, d),
                        _ => premium_klines_daily_path(&kind.1, d),
                    };
                    fallback_daily_paths.push(p);
                }
            }
        }
    }

    metric_tasks.extend(fallback_daily_paths);
    let daily_outcomes: Vec<Result<FetchOutcome>> = stream::iter(metric_tasks)
        .map(|path| {
            let client = Arc::clone(&client);
            async move { client.fetch_verified_zip(&path).await }
        })
        .buffer_unordered(cfg.concurrency)
        .collect()
        .await;

    for res in daily_outcomes {
        match res? {
            FetchOutcome::Verified {
                relative_path,
                sha256,
                zip_bytes,
            } => {
                verified_records.insert(
                    relative_path.clone(),
                    ArchiveVerificationRecord {
                        relative_path,
                        sha256,
                        bytes: zip_bytes.len() as u64,
                    },
                );
            }
            FetchOutcome::NotFound { relative_path } => {
                missing_paths.insert(relative_path);
            }
        }
    }

    let records_vec: Vec<ArchiveVerificationRecord> = verified_records.into_values().collect();
    let mut manifest = CollectionManifest {
        schema: "monday.binance_vision_oi_study_manifest.v1".to_owned(),
        source_origin: BINANCE_VISION_ORIGIN.to_owned(),
        anchor_date: anchor_date.format("%Y-%m-%d").to_string(),
        warmup_start_date: cfg.warmup_start.format("%Y-%m-%d").to_string(),
        eval_start_date: cfg.eval_start.format("%Y-%m-%d").to_string(),
        eval_end_date: cfg.eval_end.format("%Y-%m-%d").to_string(),
        min_listing_age_days: cfg.min_listing_age_days,
        min_anchor_quote_volume: cfg.min_anchor_quote_volume,
        selected_symbols: eligible,
        verified_archives_count: records_vec.len(),
        missing_archives_count: missing_paths.len(),
        manifest_sha256: String::new(),
    };
    manifest.manifest_sha256 = compute_manifest_sha256(&manifest, &records_vec, &missing_paths)?;

    let manifest_path = cfg.cache_dir.join("collection_manifest.json");
    atomic_write(&manifest_path, &serde_json::to_vec_pretty(&manifest)?)?;
    let ledger_path = cfg.cache_dir.join("verified_archives.json");
    atomic_write(&ledger_path, &serde_json::to_vec_pretty(&records_vec)?)?;
    let missing_path = cfg.cache_dir.join("missing_archives.json");
    atomic_write(&missing_path, &serde_json::to_vec_pretty(&missing_paths)?)?;
    info!(
        verified_archives = manifest.verified_archives_count,
        missing_archives = manifest.missing_archives_count,
        manifest_sha256 = %manifest.manifest_sha256,
        path = %manifest_path.display(),
        "Persisted verified collection manifest"
    );
    Ok(manifest)
}

fn each_day(start: NaiveDate, end: NaiveDate) -> Vec<NaiveDate> {
    let mut out = Vec::new();
    let mut cur = start;
    while cur <= end {
        out.push(cur);
        let Some(next) = cur.succ_opt() else { break };
        cur = next;
    }
    out
}

fn days_in_year_month(ym: &str) -> Result<Vec<NaiveDate>> {
    let parts: Vec<&str> = ym.split('-').collect();
    if parts.len() != 2 {
        bail!("invalid year-month {ym}");
    }
    let year: i32 = parts[0].parse()?;
    let month: u32 = parts[1].parse()?;
    let first = NaiveDate::from_ymd_opt(year, month, 1).context("invalid month start")?;
    let next_month = if month == 12 {
        NaiveDate::from_ymd_opt(year + 1, 1, 1).context("invalid next year")?
    } else {
        NaiveDate::from_ymd_opt(year, month + 1, 1).context("invalid next month")?
    };
    let last = next_month.pred_opt().context("invalid month end")?;
    Ok(each_day(first, last))
}

fn partition_months_and_days(start: NaiveDate, end: NaiveDate) -> (Vec<String>, Vec<NaiveDate>) {
    let mut by_ym: BTreeMap<String, Vec<NaiveDate>> = BTreeMap::new();
    for d in each_day(start, end) {
        by_ym
            .entry(d.format("%Y-%m").to_string())
            .or_default()
            .push(d);
    }
    let mut full_months = Vec::new();
    let mut partial_days = Vec::new();
    for (ym, days) in by_ym {
        if let Ok(expected) = days_in_year_month(&ym) {
            if expected == days {
                full_months.push(ym);
                continue;
            }
        }
        partial_days.extend(days);
    }
    (full_months, partial_days)
}

#[derive(Serialize)]
struct CanonicalManifestDigestInput<'a> {
    schema: &'a str,
    source_origin: &'a str,
    anchor_date: &'a str,
    warmup_start_date: &'a str,
    eval_start_date: &'a str,
    eval_end_date: &'a str,
    min_listing_age_days: i64,
    min_anchor_quote_volume: f64,
    selected_symbols: &'a [SymbolPairBinding],
    verified_archives_count: usize,
    missing_archives_count: usize,
    verified_archives: &'a [ArchiveVerificationRecord],
    missing_archives: &'a BTreeSet<String>,
}

pub fn compute_manifest_sha256(
    manifest: &CollectionManifest,
    records_vec: &[ArchiveVerificationRecord],
    missing_paths: &BTreeSet<String>,
) -> Result<String> {
    let canonical = CanonicalManifestDigestInput {
        schema: &manifest.schema,
        source_origin: &manifest.source_origin,
        anchor_date: &manifest.anchor_date,
        warmup_start_date: &manifest.warmup_start_date,
        eval_start_date: &manifest.eval_start_date,
        eval_end_date: &manifest.eval_end_date,
        min_listing_age_days: manifest.min_listing_age_days,
        min_anchor_quote_volume: manifest.min_anchor_quote_volume,
        selected_symbols: &manifest.selected_symbols,
        verified_archives_count: manifest.verified_archives_count,
        missing_archives_count: manifest.missing_archives_count,
        verified_archives: records_vec,
        missing_archives: missing_paths,
    };
    Ok(hex::encode(Sha256::digest(serde_json::to_vec(&canonical)?)))
}

#[derive(Debug, Clone)]
pub struct VerifiedCacheIndex {
    verified: BTreeMap<String, ArchiveVerificationRecord>,
    missing: BTreeSet<String>,
}

/// Cryptographically bind all manifest configuration fields, `verified_archives.json`, and
/// `missing_archives.json` to `manifest.manifest_sha256`, and verify date ordering.
pub fn verify_cache_against_manifest(
    cache_dir: &Path,
    manifest: &CollectionManifest,
) -> Result<VerifiedCacheIndex> {
    let warmup_start = NaiveDate::parse_from_str(&manifest.warmup_start_date, "%Y-%m-%d")
        .context("invalid warmup_start_date in manifest")?;
    let anchor_date = NaiveDate::parse_from_str(&manifest.anchor_date, "%Y-%m-%d")
        .context("invalid anchor_date in manifest")?;
    let eval_start = NaiveDate::parse_from_str(&manifest.eval_start_date, "%Y-%m-%d")
        .context("invalid eval_start_date in manifest")?;
    let eval_end = NaiveDate::parse_from_str(&manifest.eval_end_date, "%Y-%m-%d")
        .context("invalid eval_end_date in manifest")?;
    if warmup_start > anchor_date || anchor_date >= eval_start || eval_start > eval_end {
        bail!(
            "invalid manifest date ordering: warmup_start ({warmup_start}) <= anchor_date ({anchor_date}) < eval_start ({eval_start}) <= eval_end ({eval_end}) required"
        );
    }

    let ledger_path = cache_dir.join("verified_archives.json");
    let missing_path = cache_dir.join("missing_archives.json");
    let records_vec: Vec<ArchiveVerificationRecord> = serde_json::from_slice(
        &fs::read(&ledger_path)
            .with_context(|| format!("missing verified ledger {}", ledger_path.display()))?,
    )
    .context("invalid verified_archives.json")?;
    let missing_paths: BTreeSet<String> = serde_json::from_slice(
        &fs::read(&missing_path)
            .with_context(|| format!("missing absence ledger {}", missing_path.display()))?,
    )
    .context("invalid missing_archives.json")?;

    if records_vec.len() != manifest.verified_archives_count {
        bail!(
            "verified archive count mismatch: ledger has {}, manifest expects {}",
            records_vec.len(),
            manifest.verified_archives_count
        );
    }
    if missing_paths.len() != manifest.missing_archives_count {
        bail!(
            "missing archive count mismatch: ledger has {}, manifest expects {}",
            missing_paths.len(),
            manifest.missing_archives_count
        );
    }

    let recomputed_sha256 = compute_manifest_sha256(manifest, &records_vec, &missing_paths)?;
    if recomputed_sha256 != manifest.manifest_sha256 {
        bail!(
            "manifest_sha256 mismatch: recomputed {recomputed_sha256}, manifest declares {}",
            manifest.manifest_sha256
        );
    }

    let mut verified = BTreeMap::new();
    for rec in records_vec {
        if missing_paths.contains(&rec.relative_path) {
            bail!(
                "archive {} appears in both verified and missing ledgers",
                rec.relative_path
            );
        }
        if verified.insert(rec.relative_path.clone(), rec).is_some() {
            bail!("duplicate archive path in verified_archives.json");
        }
    }
    Ok(VerifiedCacheIndex {
        verified,
        missing: missing_paths,
    })
}

fn read_verified_cached_zip(
    cache_dir: &Path,
    index: &VerifiedCacheIndex,
    relative_path: &str,
) -> Result<Option<Vec<u8>>> {
    if let Some(expected) = index.verified.get(relative_path) {
        let zip_disk = cache_dir.join("raw").join(relative_path);
        let cs_disk = cache_dir
            .join("raw")
            .join(format!("{relative_path}.CHECKSUM"));
        if !zip_disk.exists() || !cs_disk.exists() {
            bail!("verified archive missing from disk cache: {relative_path}");
        }
        let zip_bytes = fs::read(&zip_disk)?;
        if zip_bytes.len() as u64 != expected.bytes {
            bail!(
                "verified archive byte length mismatch for {relative_path}: expected {}, got {}",
                expected.bytes,
                zip_bytes.len()
            );
        }
        let cs_text = fs::read_to_string(&cs_disk)?;
        let actual_sha = verify_bytes_sha256(&zip_bytes, &cs_text)
            .with_context(|| format!("cached SHA-256 verification failed for {relative_path}"))?;
        if actual_sha != expected.sha256 {
            bail!(
                "verified archive SHA-256 drift vs manifest ledger for {relative_path}: expected {}, got {actual_sha}",
                expected.sha256
            );
        }
        Ok(Some(zip_bytes))
    } else if index.missing.contains(relative_path) {
        Ok(None)
    } else {
        bail!("archive path {relative_path} is not bound in collection manifest ledgers")
    }
}

pub fn load_aligned_symbol_series(
    cache_dir: &Path,
    index: &VerifiedCacheIndex,
    binding: &SymbolPairBinding,
    warmup_start: NaiveDate,
    eval_end: NaiveDate,
) -> Result<Vec<AlignedSlot5m>> {
    let start_open_ms = Utc
        .from_utc_datetime(&warmup_start.and_hms_opt(0, 0, 0).expect("valid midnight"))
        .timestamp_millis();
    let end_exclusive_open_ms = Utc
        .from_utc_datetime(
            &eval_end
                .succ_opt()
                .expect("valid next day")
                .and_hms_opt(0, 0, 0)
                .expect("valid midnight"),
        )
        .timestamp_millis();

    let total_slots = ((end_exclusive_open_ms - start_open_ms) / BAR_INTERVAL_MS) as usize;
    let mut slots: Vec<AlignedSlot5m> = (0..total_slots)
        .map(|i| AlignedSlot5m {
            available_time_ms: start_open_ms + ((i as i64) + 1) * BAR_INTERVAL_MS,
            ..AlignedSlot5m::default()
        })
        .collect();

    let (full_months, partial_days) = partition_months_and_days(warmup_start, eval_end);
    let all_days = each_day(warmup_start, eval_end);

    // Load USD-M klines, Spot klines, Premium klines (monthly first, fallback daily)
    for ym in &full_months {
        if let Some(zb) = read_verified_cached_zip(
            cache_dir,
            index,
            &usdm_klines_monthly_path(&binding.usdm_symbol, ym),
        )? {
            for b in parse_kline_5m_csv(&extract_single_csv_from_zip(&zb)?, true)? {
                put_perp_bar(&mut slots, start_open_ms, b);
            }
        } else {
            for d in days_in_year_month(ym)? {
                if let Some(zb) = read_verified_cached_zip(
                    cache_dir,
                    index,
                    &usdm_klines_daily_path(&binding.usdm_symbol, d),
                )? {
                    for b in parse_kline_5m_csv(&extract_single_csv_from_zip(&zb)?, true)? {
                        put_perp_bar(&mut slots, start_open_ms, b);
                    }
                }
            }
        }

        if let Some(zb) = read_verified_cached_zip(
            cache_dir,
            index,
            &spot_klines_monthly_path(&binding.spot_symbol, ym),
        )? {
            for b in parse_kline_5m_csv(&extract_single_csv_from_zip(&zb)?, true)? {
                put_spot_bar(&mut slots, start_open_ms, b);
            }
        } else {
            for d in days_in_year_month(ym)? {
                if let Some(zb) = read_verified_cached_zip(
                    cache_dir,
                    index,
                    &spot_klines_daily_path(&binding.spot_symbol, d),
                )? {
                    for b in parse_kline_5m_csv(&extract_single_csv_from_zip(&zb)?, true)? {
                        put_spot_bar(&mut slots, start_open_ms, b);
                    }
                }
            }
        }

        if let Some(zb) = read_verified_cached_zip(
            cache_dir,
            index,
            &premium_klines_monthly_path(&binding.usdm_symbol, ym),
        )? {
            for b in parse_kline_5m_csv(&extract_single_csv_from_zip(&zb)?, false)? {
                put_basis_bar(&mut slots, start_open_ms, b.open_time_ms, b.close);
            }
        } else {
            for d in days_in_year_month(ym)? {
                if let Some(zb) = read_verified_cached_zip(
                    cache_dir,
                    index,
                    &premium_klines_daily_path(&binding.usdm_symbol, d),
                )? {
                    for b in parse_kline_5m_csv(&extract_single_csv_from_zip(&zb)?, false)? {
                        put_basis_bar(&mut slots, start_open_ms, b.open_time_ms, b.close);
                    }
                }
            }
        }
    }

    for &d in &partial_days {
        if let Some(zb) = read_verified_cached_zip(
            cache_dir,
            index,
            &usdm_klines_daily_path(&binding.usdm_symbol, d),
        )? {
            for b in parse_kline_5m_csv(&extract_single_csv_from_zip(&zb)?, true)? {
                put_perp_bar(&mut slots, start_open_ms, b);
            }
        }
        if let Some(zb) = read_verified_cached_zip(
            cache_dir,
            index,
            &spot_klines_daily_path(&binding.spot_symbol, d),
        )? {
            for b in parse_kline_5m_csv(&extract_single_csv_from_zip(&zb)?, true)? {
                put_spot_bar(&mut slots, start_open_ms, b);
            }
        }
        if let Some(zb) = read_verified_cached_zip(
            cache_dir,
            index,
            &premium_klines_daily_path(&binding.usdm_symbol, d),
        )? {
            for b in parse_kline_5m_csv(&extract_single_csv_from_zip(&zb)?, false)? {
                put_basis_bar(&mut slots, start_open_ms, b.open_time_ms, b.close);
            }
        }
    }

    for &d in &all_days {
        if let Some(zb) = read_verified_cached_zip(
            cache_dir,
            index,
            &usdm_metrics_daily_path(&binding.usdm_symbol, d),
        )? {
            for m in parse_metrics_5m_csv(&extract_single_csv_from_zip(&zb)?, &binding.usdm_symbol)?
            {
                let open_equivalent = m.available_time_ms - BAR_INTERVAL_MS;
                if open_equivalent >= start_open_ms {
                    let idx = ((open_equivalent - start_open_ms) / BAR_INTERVAL_MS) as usize;
                    if idx < slots.len() {
                        slots[idx].metric = Some(m);
                    }
                }
            }
        }
    }

    Ok(slots)
}

fn put_perp_bar(slots: &mut [AlignedSlot5m], start_open_ms: i64, bar: Kline5m) {
    if bar.open_time_ms >= start_open_ms {
        let idx = ((bar.open_time_ms - start_open_ms) / BAR_INTERVAL_MS) as usize;
        if idx < slots.len() {
            slots[idx].perp = Some(bar);
        }
    }
}

fn put_spot_bar(slots: &mut [AlignedSlot5m], start_open_ms: i64, bar: Kline5m) {
    if bar.open_time_ms >= start_open_ms {
        let idx = ((bar.open_time_ms - start_open_ms) / BAR_INTERVAL_MS) as usize;
        if idx < slots.len() {
            slots[idx].spot = Some(bar);
        }
    }
}

fn put_basis_bar(slots: &mut [AlignedSlot5m], start_open_ms: i64, open_time_ms: i64, close: f64) {
    if open_time_ms >= start_open_ms {
        let idx = ((open_time_ms - start_open_ms) / BAR_INTERVAL_MS) as usize;
        if idx < slots.len() {
            slots[idx].basis_close = Some(close);
        }
    }
}

// ============================================================================
// Event-Study & Expected-Value (EV) Evaluation Engine
// ============================================================================

pub const HORIZONS_BARS: &[(usize, &str)] =
    &[(3, "15m"), (6, "30m"), (12, "1h"), (24, "2h"), (48, "4h")];

const COOLDOWN_BARS: usize = 24; // 2 hours non-overlapping per-symbol lock

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeasurementPitfallReport {
    pub total_valid_15m_oi_bars: u64,
    pub usd_oi_up_over_1pct_bars: u64,
    pub usd_oi_up_1pct_while_coin_oi_nonpositive_bars: u64,
    pub fake_usd_oi_expansion_ratio: f64,
    pub top10_liquidity_fixed_3pct_1h_oi_rate: f64,
    pub bottom10_liquidity_fixed_3pct_1h_oi_rate: f64,
    pub top10_liquidity_z2_1h_oi_rate: f64,
    pub bottom10_liquidity_z2_1h_oi_rate: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VolatilityRegimeSummary {
    pub regime_name: String,
    pub description: String,
    pub events: usize,
    pub mean_1h_range_bps: f64,
    pub median_1h_range_bps: f64,
    pub p90_1h_range_bps: f64,
    pub mean_4h_range_bps: f64,
    pub median_4h_range_bps: f64,
    pub p90_4h_range_bps: f64,
    pub mean_1h_abs_ret_bps: f64,
    pub mean_4h_abs_ret_bps: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HorizonStats {
    pub horizon: String,
    pub events: usize,
    pub gross_win_rate: f64,
    pub net_win_rate_20bps: f64,
    pub mean_gross_bps: f64,
    pub median_gross_bps: f64,
    pub mean_mfe_bps: f64,
    pub median_mfe_bps: f64,
    pub mean_mae_bps: f64,
    pub median_mae_bps: f64,
    pub mfe_mae_ratio: f64,
    pub ev_net_10bps: f64,
    pub ev_net_20bps: f64,
    pub ev_net_30bps: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManagedTradeSummary {
    pub rule_name: String,
    pub events: usize,
    pub win_rate_20bps: f64,
    pub avg_win_bps_20bps: f64,
    pub avg_loss_bps_20bps: f64,
    pub payoff_ratio_20bps: f64,
    pub profit_factor_20bps: f64,
    pub ev_net_10bps: f64,
    pub ev_net_20bps: f64,
    pub ev_net_30bps: f64,
    pub mean_hold_minutes: f64,
    pub tp_exit_share: f64,
    pub sl_exit_share: f64,
    pub oi_decay_exit_share: f64,
    pub time_exit_share: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DirectionalArmReport {
    pub arm_id: String,
    pub description: String,
    pub total_events: usize,
    pub long_events: usize,
    pub short_events: usize,
    pub long_ev_1h_net_20bps: f64,
    pub short_ev_1h_net_20bps: f64,
    pub period1_events: usize,
    pub period1_ev_1h_net_20bps: f64,
    pub period2_events: usize,
    pub period2_ev_1h_net_20bps: f64,
    pub horizons: Vec<HorizonStats>,
    pub triple_barrier_2h: ManagedTradeSummary,
    pub triple_barrier_plus_oi_decay: ManagedTradeSummary,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StudyEvaluationReport {
    pub schema: String,
    pub manifest_sha256: String,
    pub eval_start_date: String,
    pub eval_end_date: String,
    pub split_midpoint_date: String,
    pub symbols_evaluated: usize,
    pub total_aligned_eval_bars: u64,
    pub measurement_pitfalls: MeasurementPitfallReport,
    pub volatility_regimes: Vec<VolatilityRegimeSummary>,
    pub directional_arms: Vec<DirectionalArmReport>,
}

fn causal_zscore_series(
    values: &[Option<f64>],
    window: usize,
    min_valid: usize,
) -> Vec<Option<f64>> {
    let mut out = vec![None; values.len()];
    let mut sum = 0.0_f64;
    let mut sum_sq = 0.0_f64;
    let mut count = 0_usize;

    for i in 0..values.len() {
        if let Some(v) = values[i] {
            sum += v;
            sum_sq += v * v;
            count += 1;
        }
        if i >= window {
            if let Some(old) = values[i - window] {
                sum -= old;
                sum_sq -= old * old;
                count -= 1;
            }
        }
        // Periodically recompute exact sums to eliminate floating-point drift over 20k bars.
        if i > 0 && i % 4_096 == 0 {
            let start = i.saturating_sub(window - 1);
            sum = 0.0;
            sum_sq = 0.0;
            count = 0;
            for v in values[start..=i].iter().flatten() {
                sum += *v;
                sum_sq += *v * *v;
                count += 1;
            }
        }
        if let Some(cur) = values[i] {
            if count >= min_valid {
                let n = count as f64;
                let mean = sum / n;
                let var = (sum_sq / n - mean * mean).max(0.0);
                let std = var.sqrt();
                if std > 1e-9 {
                    out[i] = Some((cur - mean) / std);
                }
            }
        }
    }
    out
}

#[derive(Clone, Copy)]
struct ForwardHorizonObservation {
    gross_bps: f64,
    mfe_bps: f64,
    mae_bps: f64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ExitReason {
    TakeProfit,
    StopLoss,
    OiDecay,
    TimeStop,
}

#[derive(Clone, Copy)]
struct ManagedOutcome {
    gross_bps: f64,
    hold_bars: usize,
    reason: ExitReason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SplitBucket {
    Dev,
    PurgedBoundary,
    Oos,
}

pub fn classify_purged_split(
    signal_avail_ms: i64,
    exit_avail_ms: i64,
    split_boundary_ms: i64,
) -> SplitBucket {
    if signal_avail_ms >= split_boundary_ms {
        SplitBucket::Oos
    } else if exit_avail_ms <= split_boundary_ms {
        SplitBucket::Dev
    } else {
        SplitBucket::PurgedBoundary
    }
}

#[derive(Clone)]
struct TradeEventRecord {
    direction: i8, // +1 Long, -1 Short
    split_1h: SplitBucket,
    horizon_obs: [ForwardHorizonObservation; 5],
    tb_2h: ManagedOutcome,
    tb_oi_decay: ManagedOutcome,
}

#[derive(Clone, Copy)]
struct VolSample {
    range_1h_bps: f64,
    range_4h_bps: f64,
    abs_ret_1h_bps: f64,
    abs_ret_4h_bps: f64,
}

pub fn evaluate_cross_sectional_study(
    cache_dir: &Path,
    manifest: &CollectionManifest,
) -> Result<StudyEvaluationReport> {
    let cache_index = verify_cache_against_manifest(cache_dir, manifest)?;
    let warmup_start = NaiveDate::parse_from_str(&manifest.warmup_start_date, "%Y-%m-%d")?;
    let eval_start = NaiveDate::parse_from_str(&manifest.eval_start_date, "%Y-%m-%d")?;
    let eval_end = NaiveDate::parse_from_str(&manifest.eval_end_date, "%Y-%m-%d")?;
    let eval_days = (eval_end - eval_start).num_days() + 1;
    let midpoint_date = eval_start + chrono::Duration::days((eval_days + 1) / 2);

    let eval_start_avail_ms = Utc
        .from_utc_datetime(&eval_start.and_hms_opt(0, 0, 0).expect("valid"))
        .timestamp_millis()
        + BAR_INTERVAL_MS;
    let midpoint_boundary_ms = Utc
        .from_utc_datetime(&midpoint_date.and_hms_opt(0, 0, 0).expect("valid"))
        .timestamp_millis();

    let mut total_aligned_eval_bars = 0_u64;
    let mut total_valid_15m_oi_bars = 0_u64;
    let mut usd_oi_up_over_1pct_bars = 0_u64;
    let mut usd_oi_up_fake_bars = 0_u64;

    let mut top10_1h_total = 0_u64;
    let mut top10_1h_3pct = 0_u64;
    let mut top10_1h_z2 = 0_u64;
    let mut bot10_1h_total = 0_u64;
    let mut bot10_1h_3pct = 0_u64;
    let mut bot10_1h_z2 = 0_u64;

    let mut vol_buckets: [Vec<VolSample>; 4] = Default::default();
    let mut arm_events: [Vec<TradeEventRecord>; 7] = Default::default();

    let n_syms = manifest.selected_symbols.len();
    let tier_size = n_syms.clamp(1, 10);

    for (sym_rank, binding) in manifest.selected_symbols.iter().enumerate() {
        let slots =
            load_aligned_symbol_series(cache_dir, &cache_index, binding, warmup_start, eval_end)?;
        let len = slots.len();

        let mut doi_10m = vec![None; len];
        let mut doi_15m = vec![None; len];
        let mut doi_1h = vec![None; len];
        let mut doi_4h = vec![None; len];
        let mut doi_usd_15m = vec![None; len];
        let mut spot_q15m = vec![None; len];

        for i in 0..len {
            if let Some(m_now) = slots[i].metric {
                if i >= 2 {
                    if let Some(m_prev) = slots[i - 2].metric {
                        doi_10m[i] = Some(
                            (m_now.sum_open_interest - m_prev.sum_open_interest)
                                / m_prev.sum_open_interest,
                        );
                    }
                }
                if i >= 3 {
                    if let Some(m_prev) = slots[i - 3].metric {
                        doi_15m[i] = Some(
                            (m_now.sum_open_interest - m_prev.sum_open_interest)
                                / m_prev.sum_open_interest,
                        );
                        doi_usd_15m[i] = Some(
                            (m_now.sum_open_interest_value - m_prev.sum_open_interest_value)
                                / m_prev.sum_open_interest_value,
                        );
                    }
                }
                if i >= 12 {
                    if let Some(m_prev) = slots[i - 12].metric {
                        doi_1h[i] = Some(
                            (m_now.sum_open_interest - m_prev.sum_open_interest)
                                / m_prev.sum_open_interest,
                        );
                    }
                }
                if i >= 48 {
                    if let Some(m_prev) = slots[i - 48].metric {
                        doi_4h[i] = Some(
                            (m_now.sum_open_interest - m_prev.sum_open_interest)
                                / m_prev.sum_open_interest,
                        );
                    }
                }
            }
            if i >= 2
                && slots[i - 2].spot.is_some()
                && slots[i - 1].spot.is_some()
                && slots[i].spot.is_some()
            {
                let q = slots[i - 2].spot.expect("checked").quote_volume
                    + slots[i - 1].spot.expect("checked").quote_volume
                    + slots[i].spot.expect("checked").quote_volume;
                spot_q15m[i] = Some(q);
            }
        }

        let z_oi_10m = causal_zscore_series(&doi_10m, ZSCORE_WINDOW_BARS, ZSCORE_MIN_VALID_BARS);
        let z_oi_15m = causal_zscore_series(&doi_15m, ZSCORE_WINDOW_BARS, ZSCORE_MIN_VALID_BARS);
        let z_oi_1h = causal_zscore_series(&doi_1h, ZSCORE_WINDOW_BARS, ZSCORE_MIN_VALID_BARS);
        let z_oi_4h = causal_zscore_series(&doi_4h, ZSCORE_WINDOW_BARS, ZSCORE_MIN_VALID_BARS);

        // Rolling 7d mean of 15m Spot quote volume for surge normalization
        let mut spot_q15m_mean7d = vec![None; len];
        {
            let mut sum = 0.0_f64;
            let mut cnt = 0_usize;
            for i in 0..len {
                if let Some(v) = spot_q15m[i] {
                    sum += v;
                    cnt += 1;
                }
                if i >= ZSCORE_WINDOW_BARS {
                    if let Some(old) = spot_q15m[i - ZSCORE_WINDOW_BARS] {
                        sum -= old;
                        cnt -= 1;
                    }
                }
                if cnt >= ZSCORE_MIN_VALID_BARS && sum > 0.0 {
                    spot_q15m_mean7d[i] = Some(sum / (cnt as f64));
                }
            }
        }

        let mut next_allowed_vol_bar = [0_usize; 4];
        let mut next_allowed_arm_bar = [0_usize; 7];

        for i in 51..len.saturating_sub(49) {
            let slot = &slots[i];
            if slot.available_time_ms < eval_start_avail_ms {
                continue;
            }
            let Some(cur_perp) = slot.perp else { continue };
            if slot.spot.is_some() && slot.metric.is_some() {
                total_aligned_eval_bars += 1;
            }

            // 1. Measurement pitfall telemetry
            if let (Some(d_coin), Some(d_usd)) = (doi_15m[i], doi_usd_15m[i]) {
                total_valid_15m_oi_bars += 1;
                if d_usd >= 0.01 {
                    usd_oi_up_over_1pct_bars += 1;
                    if d_coin <= 0.0 {
                        usd_oi_up_fake_bars += 1;
                    }
                }
            }
            if let (Some(d1h), Some(z1h)) = (doi_1h[i], z_oi_1h[i]) {
                // Independent top/bottom tier checks so small universes (`n_syms < 20`) still
                // count the true bottom `tier_size` symbols without starving the second bucket.
                if sym_rank < tier_size {
                    top10_1h_total += 1;
                    if d1h.abs() >= 0.03 {
                        top10_1h_3pct += 1;
                    }
                    if z1h.abs() >= 2.0 {
                        top10_1h_z2 += 1;
                    }
                }
                if sym_rank >= n_syms.saturating_sub(tier_size) {
                    bot10_1h_total += 1;
                    if d1h.abs() >= 0.03 {
                        bot10_1h_3pct += 1;
                    }
                    if z1h.abs() >= 2.0 {
                        bot10_1h_z2 += 1;
                    }
                }
            }

            // Ensure unbroken 48-bar trailing history + 48-bar forward execution window on perp
            if !slots[i - 51..=i + 48].iter().all(|s| s.perp.is_some()) {
                continue;
            }

            // Compute trailing 15m ATR % (over 16 non-overlapping 15m blocks = 4h) and 4h move scale
            let mut tr_15m_sum = 0.0_f64;
            for blk in 0..16 {
                let end_idx = i - blk * 3;
                let start_idx = end_idx - 2;
                let prev_close = slots[start_idx - 1].perp.expect("checked").close;
                let mut hi = f64::NEG_INFINITY;
                let mut lo = f64::INFINITY;
                for s in &slots[start_idx..=end_idx] {
                    let p = s.perp.expect("checked");
                    hi = hi.max(p.high);
                    lo = lo.min(p.low);
                }
                let tr = (hi - lo)
                    .max((hi - prev_close).abs())
                    .max((lo - prev_close).abs());
                tr_15m_sum += tr / prev_close;
            }
            let atr_15m_pct = (tr_15m_sum / 16.0).max(0.0005);
            let atr_4h_scale = atr_15m_pct * 4.0; // sqrt(16) = 4

            let close_now = cur_perp.close;
            let close_15m_ago = slots[i - 3].perp.expect("checked").close;
            let close_4h_ago = slots[i - 48].perp.expect("checked").close;
            let ret_15m = close_now / close_15m_ago - 1.0;
            let ret_4h = close_now / close_4h_ago - 1.0;
            // Prior 4h move BEFORE the current 15m breakout impulse
            let ret_prior_4h = close_15m_ago / slots[i - 51].perp.expect("checked").close - 1.0;

            // 2. Volatility expansion evaluation (non-overlapping 12-bar = 1h stride per bucket)
            if let Some(vs) = compute_vol_sample(&slots, i) {
                if i >= next_allowed_vol_bar[0] && i % 12 == 0 {
                    vol_buckets[0].push(vs);
                    next_allowed_vol_bar[0] = i + 12;
                }
                if let (Some(z4h), Some(z1h)) = (z_oi_4h[i], z_oi_1h[i]) {
                    if z4h >= 1.5 && z1h >= 1.5 && i >= next_allowed_vol_bar[1] {
                        vol_buckets[1].push(vs);
                        next_allowed_vol_bar[1] = i + 12;
                    }
                    if z4h >= 1.5
                        && z1h >= 1.5
                        && ret_4h.abs() <= 1.5 * atr_4h_scale
                        && i >= next_allowed_vol_bar[2]
                    {
                        vol_buckets[2].push(vs);
                        next_allowed_vol_bar[2] = i + 12;
                    }
                    let short_ignition = z_oi_15m[i].is_some_and(|z| z >= 2.0)
                        || z_oi_10m[i].is_some_and(|z| z >= 2.0);
                    if z4h >= 1.0 && z1h >= 1.5 && short_ignition && i >= next_allowed_vol_bar[3] {
                        vol_buckets[3].push(vs);
                        next_allowed_vol_bar[3] = i + 12;
                    }
                }
            }

            // 3. Directional fast-trend arms
            let mut prior_1h_high = f64::NEG_INFINITY;
            let mut prior_1h_low = f64::INFINITY;
            for s in &slots[i - 12..i] {
                let p = s.perp.expect("checked");
                prior_1h_high = prior_1h_high.max(p.high);
                prior_1h_low = prior_1h_low.min(p.low);
            }
            let breakout_up = close_now > prior_1h_high && ret_15m >= 0.8 * atr_15m_pct;
            let breakout_dn = close_now < prior_1h_low && ret_15m <= -0.8 * atr_15m_pct;
            if !breakout_up && !breakout_dn {
                continue;
            }
            let dir: i8 = if breakout_up { 1 } else { -1 };

            let spot_flow = if slots[i - 2].spot.is_some()
                && slots[i - 1].spot.is_some()
                && slots[i].spot.is_some()
            {
                let s0 = slots[i - 2].spot.expect("checked");
                let s1 = slots[i - 1].spot.expect("checked");
                let s2 = slots[i].spot.expect("checked");
                let q = s0.quote_volume + s1.quote_volume + s2.quote_volume;
                let net = s0.net_taker_quote() + s1.net_taker_quote() + s2.net_taker_quote();
                if q > 0.0 {
                    let imb = net / q;
                    let surge = spot_q15m_mean7d[i].map(|m| q / m).unwrap_or(0.0);
                    Some((imb, surge))
                } else {
                    None
                }
            } else {
                None
            };

            let basis_bps = slot.basis_close.map(|b| b * 10_000.0);
            let not_overextended = ret_prior_4h.abs() <= 2.5 * atr_4h_scale;

            let z10 = z_oi_10m[i];
            let z15 = z_oi_15m[i];
            let z1h = z_oi_1h[i];
            let z4h = z_oi_4h[i];

            let triggers: [bool; 7] = [
                // C0: Plain 1h price breakout (no OI / Spot filter)
                true,
                // C1: Textbook Price + 15m OI expansion quadrant
                z15.is_some_and(|z| z >= 1.5),
                // C2: Multi-horizon OI cascade (4h + 1h + 15m + 10m) with prior range compression
                not_overextended
                    && z4h.is_some_and(|z| z >= 1.0)
                    && z1h.is_some_and(|z| z >= 1.5)
                    && z15.is_some_and(|z| z >= 1.5)
                    && z10.is_some_and(|z| z >= 1.0),
                // C3: Spot-Perp Resonance (multi-horizon OI + Spot active CVD + non-overheated basis)
                not_overextended
                    && z1h.is_some_and(|z| z >= 1.2)
                    && z15.is_some_and(|z| z >= 1.5)
                    && spot_flow.is_some_and(|(imb, surge)| {
                        surge >= 1.2 && if dir > 0 { imb >= 0.08 } else { imb <= -0.08 }
                    })
                    && basis_bps.is_some_and(|b| if dir > 0 { b <= 8.0 } else { b >= -8.0 }),
                // C4: Trapped Counter-Trend / Basis Squeeze (breakout WITH OI surge AGAINST basis)
                (z1h.is_some_and(|z| z >= 1.0) || z4h.is_some_and(|z| z >= 1.0))
                    && z15.is_some_and(|z| z >= 1.5)
                    && basis_bps.is_some_and(|b| if dir > 0 { b <= -5.0 } else { b >= 5.0 }),
                // C5: Anti-pattern — Perp OI chasing while Spot is net selling/buying opposite
                z15.is_some_and(|z| z >= 1.5)
                    && spot_flow
                        .is_some_and(|(imb, _)| if dir > 0 { imb <= -0.05 } else { imb >= 0.05 }),
                // C6: Anti-pattern — Breakout driven by OI drop / position unwind
                z15.is_some_and(|z| z <= -1.5),
            ];

            if !triggers.iter().any(|&t| t) {
                continue;
            }
            let split_1h = classify_purged_split(
                slot.available_time_ms,
                slots[i + 12].available_time_ms,
                midpoint_boundary_ms,
            );
            let event = build_trade_event_record(&slots, &doi_10m, i, dir, atr_15m_pct, split_1h);
            for arm_idx in 0..7 {
                if triggers[arm_idx] && i >= next_allowed_arm_bar[arm_idx] {
                    arm_events[arm_idx].push(event.clone());
                    next_allowed_arm_bar[arm_idx] = i + COOLDOWN_BARS;
                }
            }
        }
    }

    let measurement_pitfalls = MeasurementPitfallReport {
        total_valid_15m_oi_bars,
        usd_oi_up_over_1pct_bars,
        usd_oi_up_1pct_while_coin_oi_nonpositive_bars: usd_oi_up_fake_bars,
        fake_usd_oi_expansion_ratio: if usd_oi_up_over_1pct_bars > 0 {
            (usd_oi_up_fake_bars as f64) / (usd_oi_up_over_1pct_bars as f64)
        } else {
            0.0
        },
        top10_liquidity_fixed_3pct_1h_oi_rate: safe_rate(top10_1h_3pct, top10_1h_total),
        bottom10_liquidity_fixed_3pct_1h_oi_rate: safe_rate(bot10_1h_3pct, bot10_1h_total),
        top10_liquidity_z2_1h_oi_rate: safe_rate(top10_1h_z2, top10_1h_total),
        bottom10_liquidity_z2_1h_oi_rate: safe_rate(bot10_1h_z2, bot10_1h_total),
    };

    let vol_meta = [
        ("V0_Unconditional", "全样本无条件基准（每 1h 抽样一次）"),
        (
            "V1_4h_1h_OI_Build",
            "4h 与 1h 币本位 Z_OI >= 1.5（双周期持续增仓）",
        ),
        (
            "V2_Compressed_OI_Build",
            "4h/1h Z_OI >= 1.5 且 4h 涨跌幅 <= 1.5x ATR（窄幅蓄力未透支）",
        ),
        (
            "V3_MultiHorizon_Cascade",
            "4h/1h 蓄力 + 10m/15m Z_OI >= 2.0 短窗急剧点火",
        ),
    ];
    let volatility_regimes = vol_meta
        .iter()
        .enumerate()
        .map(|(idx, (name, desc))| summarize_vol_regime(name, desc, &vol_buckets[idx]))
        .collect();

    let arm_meta = [
        (
            "C0_Plain_Breakout",
            "纯价格突破基准（15m 突破前 1h 高低点，无 OI/现货过滤）",
        ),
        (
            "C1_Naive_Price_OI_Quad",
            "教材原版四象限（15m 突破 + 15m Z_OI >= 1.5）",
        ),
        (
            "C2_MultiHorizon_OI_Only",
            "多周期累积 OI 共振（4h/1h/15m/10m Z_OI 齐升 + 前序压缩，不看现货）",
        ),
        (
            "C3_Spot_Perp_Resonance",
            "期现共振顺势（1h/15m OI 齐升 + Spot CVD 同向放量 + 基差未过热）",
        ),
        (
            "C4_Basis_Squeeze",
            "逆势被套轧空/多杀多（1h/15m OI 激增 + 突破方向与合约贴水/升水相反）",
        ),
        (
            "C5_Anti_PerpChase_SpotOppose",
            "反面教材 A：合约增仓突破但现货主动净反向派发/承接",
        ),
        (
            "C6_Anti_Breakout_OIDrop",
            "反面教材 B：突破伴随 15m OI 骤降（Z_OI <= -1.5，纯平仓回补驱动）",
        ),
    ];
    let directional_arms = arm_meta
        .iter()
        .enumerate()
        .map(|(idx, (id, desc))| summarize_directional_arm(id, desc, &arm_events[idx]))
        .collect();

    Ok(StudyEvaluationReport {
        schema: "monday.binance_vision_oi_study_report.v1".to_owned(),
        manifest_sha256: manifest.manifest_sha256.clone(),
        eval_start_date: manifest.eval_start_date.clone(),
        eval_end_date: manifest.eval_end_date.clone(),
        split_midpoint_date: midpoint_date.format("%Y-%m-%d").to_string(),
        symbols_evaluated: manifest.selected_symbols.len(),
        total_aligned_eval_bars,
        measurement_pitfalls,
        volatility_regimes,
        directional_arms,
    })
}

fn safe_rate(num: u64, den: u64) -> f64 {
    if den == 0 {
        0.0
    } else {
        (num as f64) / (den as f64)
    }
}

fn compute_vol_sample(slots: &[AlignedSlot5m], i: usize) -> Option<VolSample> {
    let entry_open = slots.get(i + 1)?.perp?.open;
    let mut hi_1h = f64::NEG_INFINITY;
    let mut lo_1h = f64::INFINITY;
    for k in 1..=12 {
        let p = slots.get(i + k)?.perp?;
        hi_1h = hi_1h.max(p.high);
        lo_1h = lo_1h.min(p.low);
    }
    let close_1h = slots.get(i + 12)?.perp?.close;

    let mut hi_4h = hi_1h;
    let mut lo_4h = lo_1h;
    for k in 13..=48 {
        let p = slots.get(i + k)?.perp?;
        hi_4h = hi_4h.max(p.high);
        lo_4h = lo_4h.min(p.low);
    }
    let close_4h = slots.get(i + 48)?.perp?.close;

    Some(VolSample {
        range_1h_bps: (hi_1h - lo_1h) / entry_open * 10_000.0,
        range_4h_bps: (hi_4h - lo_4h) / entry_open * 10_000.0,
        abs_ret_1h_bps: (close_1h / entry_open - 1.0).abs() * 10_000.0,
        abs_ret_4h_bps: (close_4h / entry_open - 1.0).abs() * 10_000.0,
    })
}

fn build_trade_event_record(
    slots: &[AlignedSlot5m],
    doi_10m: &[Option<f64>],
    i: usize,
    dir: i8,
    atr_15m_pct: f64,
    split_1h: SplitBucket,
) -> TradeEventRecord {
    let entry_px = slots[i + 1].perp.expect("checked").open;
    let d_sign = f64::from(dir);

    let mut horizon_obs = [ForwardHorizonObservation {
        gross_bps: 0.0,
        mfe_bps: 0.0,
        mae_bps: 0.0,
    }; 5];

    for (h_idx, &(bars, _)) in HORIZONS_BARS.iter().enumerate() {
        let mut max_fav = 0.0_f64;
        let mut max_adv = 0.0_f64;
        for step in 1..=bars {
            let p = slots[i + step].perp.expect("checked");
            if dir > 0 {
                max_fav = max_fav.max((p.high / entry_px - 1.0) * 10_000.0);
                max_adv = max_adv.max((1.0 - p.low / entry_px) * 10_000.0);
            } else {
                max_fav = max_fav.max((1.0 - p.low / entry_px) * 10_000.0);
                max_adv = max_adv.max((p.high / entry_px - 1.0) * 10_000.0);
            }
        }
        let exit_px = slots[i + bars].perp.expect("checked").close;
        let gross_bps = d_sign * (exit_px / entry_px - 1.0) * 10_000.0;
        horizon_obs[h_idx] = ForwardHorizonObservation {
            gross_bps,
            mfe_bps: max_fav,
            mae_bps: max_adv,
        };
    }

    let tb_2h = simulate_managed_trade(slots, doi_10m, i, dir, atr_15m_pct, false);
    let tb_oi_decay = simulate_managed_trade(slots, doi_10m, i, dir, atr_15m_pct, true);

    TradeEventRecord {
        direction: dir,
        split_1h,
        horizon_obs,
        tb_2h,
        tb_oi_decay,
    }
}

/// Compute executable stop-loss / take-profit fill bps accounting for bar-open gaps past the trigger level.
/// Returns `Some((gross_bps, is_stop_loss))` if either stop-loss or take-profit triggered on `bar`.
/// When both SL and TP touch within the same bar, SL takes precedence (conservative).
fn executable_barrier_exit_bps(
    entry_px: f64,
    dir: i8,
    sl_px: f64,
    tp_px: Option<f64>,
    bar: &Kline5m,
) -> Option<(f64, bool)> {
    if dir > 0 {
        if bar.low <= sl_px {
            let fill_px = bar.open.min(sl_px);
            return Some(((fill_px / entry_px - 1.0) * 10_000.0, true));
        }
        if let Some(tp) = tp_px {
            if bar.high >= tp {
                let fill_px = bar.open.max(tp);
                return Some(((fill_px / entry_px - 1.0) * 10_000.0, false));
            }
        }
    } else {
        if bar.high >= sl_px {
            let fill_px = bar.open.max(sl_px);
            return Some(((1.0 - fill_px / entry_px) * 10_000.0, true));
        }
        if let Some(tp) = tp_px {
            if bar.low <= tp {
                let fill_px = bar.open.min(tp);
                return Some(((1.0 - fill_px / entry_px) * 10_000.0, false));
            }
        }
    }
    None
}

/// Fail-closed intrabar Triple-Barrier simulation:
/// - Entry at `open[i + 1]`.
/// - SL = `1.5 * atr_15m_pct`, TP = `3.5 * atr_15m_pct`, Max hold = 24 bars (2h).
/// - Uses gap-aware executable exit prices (`open.min(sl)` / `open.max(sl)`), SL wins same-bar ties.
/// - When `enable_oi_decay_exit` is true, if at bar close `k` unrealized profit >= `0.5 * atr_15m_pct`
///   and `doi_10m[i + k] <= -0.005` (-0.5% 10m OI unwind), exit at next bar open `open[i + k + 1]`.
fn simulate_managed_trade(
    slots: &[AlignedSlot5m],
    doi_10m: &[Option<f64>],
    i: usize,
    dir: i8,
    atr_15m_pct: f64,
    enable_oi_decay_exit: bool,
) -> ManagedOutcome {
    let entry_px = slots[i + 1].perp.expect("checked").open;
    let d_sign = f64::from(dir);
    let sl_dist = 1.5 * atr_15m_pct;
    let tp_dist = 3.5 * atr_15m_pct;
    let sl_px = entry_px * (1.0 - d_sign * sl_dist);
    let tp_px = entry_px * (1.0 + d_sign * tp_dist);
    let decay_profit_gate = 0.5 * atr_15m_pct;
    let max_bars = 24_usize;

    for step in 1..=max_bars {
        let p = slots[i + step].perp.expect("checked");
        if let Some((gross_bps, is_sl)) =
            executable_barrier_exit_bps(entry_px, dir, sl_px, Some(tp_px), &p)
        {
            return ManagedOutcome {
                gross_bps,
                hold_bars: step,
                reason: if is_sl {
                    ExitReason::StopLoss
                } else {
                    ExitReason::TakeProfit
                },
            };
        }
        if enable_oi_decay_exit && step < max_bars {
            let unrealized = d_sign * (p.close / entry_px - 1.0);
            if unrealized >= decay_profit_gate && doi_10m[i + step].is_some_and(|d| d <= -0.005) {
                let next_open = slots[i + step + 1].perp.expect("checked").open;
                let gross_bps = d_sign * (next_open / entry_px - 1.0) * 10_000.0;
                return ManagedOutcome {
                    gross_bps,
                    hold_bars: step,
                    reason: ExitReason::OiDecay,
                };
            }
        }
    }

    let final_close = slots[i + max_bars].perp.expect("checked").close;
    ManagedOutcome {
        gross_bps: d_sign * (final_close / entry_px - 1.0) * 10_000.0,
        hold_bars: max_bars,
        reason: ExitReason::TimeStop,
    }
}

fn quantile(sorted: &[f64], q: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let pos = ((sorted.len() - 1) as f64) * q.clamp(0.0, 1.0);
    let lo = pos.floor() as usize;
    let hi = pos.ceil() as usize;
    if lo == hi {
        sorted[lo]
    } else {
        let w = pos - (lo as f64);
        sorted[lo] * (1.0 - w) + sorted[hi] * w
    }
}

fn mean(vals: &[f64]) -> f64 {
    if vals.is_empty() {
        0.0
    } else {
        vals.iter().sum::<f64>() / (vals.len() as f64)
    }
}

fn summarize_vol_regime(name: &str, desc: &str, samples: &[VolSample]) -> VolatilityRegimeSummary {
    let mut r1h: Vec<f64> = samples.iter().map(|s| s.range_1h_bps).collect();
    let mut r4h: Vec<f64> = samples.iter().map(|s| s.range_4h_bps).collect();
    let a1h: Vec<f64> = samples.iter().map(|s| s.abs_ret_1h_bps).collect();
    let a4h: Vec<f64> = samples.iter().map(|s| s.abs_ret_4h_bps).collect();
    r1h.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    r4h.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));

    VolatilityRegimeSummary {
        regime_name: name.to_owned(),
        description: desc.to_owned(),
        events: samples.len(),
        mean_1h_range_bps: mean(&r1h),
        median_1h_range_bps: quantile(&r1h, 0.5),
        p90_1h_range_bps: quantile(&r1h, 0.9),
        mean_4h_range_bps: mean(&r4h),
        median_4h_range_bps: quantile(&r4h, 0.5),
        p90_4h_range_bps: quantile(&r4h, 0.9),
        mean_1h_abs_ret_bps: mean(&a1h),
        mean_4h_abs_ret_bps: mean(&a4h),
    }
}

fn summarize_directional_arm(
    arm_id: &str,
    desc: &str,
    events: &[TradeEventRecord],
) -> DirectionalArmReport {
    let n = events.len();
    let long_vals_1h: Vec<f64> = events
        .iter()
        .filter(|e| e.direction > 0)
        .map(|e| e.horizon_obs[2].gross_bps - 20.0)
        .collect();
    let short_vals_1h: Vec<f64> = events
        .iter()
        .filter(|e| e.direction < 0)
        .map(|e| e.horizon_obs[2].gross_bps - 20.0)
        .collect();
    let p1_vals_1h: Vec<f64> = events
        .iter()
        .filter(|e| e.split_1h == SplitBucket::Dev)
        .map(|e| e.horizon_obs[2].gross_bps - 20.0)
        .collect();
    let p2_vals_1h: Vec<f64> = events
        .iter()
        .filter(|e| e.split_1h == SplitBucket::Oos)
        .map(|e| e.horizon_obs[2].gross_bps - 20.0)
        .collect();

    let horizons = HORIZONS_BARS
        .iter()
        .enumerate()
        .map(|(h_idx, &(_, label))| {
            let mut gross: Vec<f64> = events
                .iter()
                .map(|e| e.horizon_obs[h_idx].gross_bps)
                .collect();
            let mut mfe: Vec<f64> = events
                .iter()
                .map(|e| e.horizon_obs[h_idx].mfe_bps)
                .collect();
            let mut mae: Vec<f64> = events
                .iter()
                .map(|e| e.horizon_obs[h_idx].mae_bps)
                .collect();
            gross.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            mfe.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            mae.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));

            let mean_gross = mean(&gross);
            let mean_mfe = mean(&mfe);
            let mean_mae = mean(&mae);
            let gross_wins = gross.iter().filter(|&&v| v > 0.0).count();
            let net20_wins = gross.iter().filter(|&&v| v > 20.0).count();

            HorizonStats {
                horizon: label.to_owned(),
                events: n,
                gross_win_rate: if n > 0 {
                    (gross_wins as f64) / (n as f64)
                } else {
                    0.0
                },
                net_win_rate_20bps: if n > 0 {
                    (net20_wins as f64) / (n as f64)
                } else {
                    0.0
                },
                mean_gross_bps: mean_gross,
                median_gross_bps: quantile(&gross, 0.5),
                mean_mfe_bps: mean_mfe,
                median_mfe_bps: quantile(&mfe, 0.5),
                mean_mae_bps: mean_mae,
                median_mae_bps: quantile(&mae, 0.5),
                mfe_mae_ratio: if mean_mae > 1e-9 {
                    mean_mfe / mean_mae
                } else {
                    0.0
                },
                ev_net_10bps: if n > 0 { mean_gross - 10.0 } else { 0.0 },
                ev_net_20bps: if n > 0 { mean_gross - 20.0 } else { 0.0 },
                ev_net_30bps: if n > 0 { mean_gross - 30.0 } else { 0.0 },
            }
        })
        .collect();

    let tb_2h_outcomes: Vec<ManagedOutcome> = events.iter().map(|e| e.tb_2h).collect();
    let tb_decay_outcomes: Vec<ManagedOutcome> = events.iter().map(|e| e.tb_oi_decay).collect();

    DirectionalArmReport {
        arm_id: arm_id.to_owned(),
        description: desc.to_owned(),
        total_events: n,
        long_events: long_vals_1h.len(),
        short_events: short_vals_1h.len(),
        long_ev_1h_net_20bps: mean(&long_vals_1h),
        short_ev_1h_net_20bps: mean(&short_vals_1h),
        period1_events: p1_vals_1h.len(),
        period1_ev_1h_net_20bps: mean(&p1_vals_1h),
        period2_events: p2_vals_1h.len(),
        period2_ev_1h_net_20bps: mean(&p2_vals_1h),
        horizons,
        triple_barrier_2h: summarize_managed(
            "TripleBarrier_2h (1.5R SL / 3.5R TP / 2h)",
            &tb_2h_outcomes,
        ),
        triple_barrier_plus_oi_decay: summarize_managed(
            "TripleBarrier + 10m OI-Decay Profit Lock",
            &tb_decay_outcomes,
        ),
    }
}

fn summarize_managed(rule_name: &str, outcomes: &[ManagedOutcome]) -> ManagedTradeSummary {
    let n = outcomes.len();
    if n == 0 {
        return ManagedTradeSummary {
            rule_name: rule_name.to_owned(),
            events: 0,
            win_rate_20bps: 0.0,
            avg_win_bps_20bps: 0.0,
            avg_loss_bps_20bps: 0.0,
            payoff_ratio_20bps: 0.0,
            profit_factor_20bps: 0.0,
            ev_net_10bps: 0.0,
            ev_net_20bps: 0.0,
            ev_net_30bps: 0.0,
            mean_hold_minutes: 0.0,
            tp_exit_share: 0.0,
            sl_exit_share: 0.0,
            oi_decay_exit_share: 0.0,
            time_exit_share: 0.0,
        };
    }
    let gross_vals: Vec<f64> = outcomes.iter().map(|o| o.gross_bps).collect();
    let mean_gross = mean(&gross_vals);
    let mut wins_20 = Vec::new();
    let mut losses_20 = Vec::new();
    let mut tp = 0_usize;
    let mut sl = 0_usize;
    let mut decay = 0_usize;
    let mut time = 0_usize;
    let mut total_bars = 0_usize;

    for o in outcomes {
        let net20 = o.gross_bps - 20.0;
        if net20 > 0.0 {
            wins_20.push(net20);
        } else {
            losses_20.push(net20.abs());
        }
        total_bars += o.hold_bars;
        match o.reason {
            ExitReason::TakeProfit => tp += 1,
            ExitReason::StopLoss => sl += 1,
            ExitReason::OiDecay => decay += 1,
            ExitReason::TimeStop => time += 1,
        }
    }

    let avg_win = mean(&wins_20);
    let avg_loss = mean(&losses_20);
    let sum_win: f64 = wins_20.iter().sum();
    let sum_loss: f64 = losses_20.iter().sum();

    ManagedTradeSummary {
        rule_name: rule_name.to_owned(),
        events: n,
        win_rate_20bps: (wins_20.len() as f64) / (n as f64),
        avg_win_bps_20bps: avg_win,
        avg_loss_bps_20bps: avg_loss,
        payoff_ratio_20bps: if avg_loss > 1e-9 {
            avg_win / avg_loss
        } else {
            0.0
        },
        profit_factor_20bps: if sum_loss > 1e-9 {
            sum_win / sum_loss
        } else {
            0.0
        },
        ev_net_10bps: mean_gross - 10.0,
        ev_net_20bps: mean_gross - 20.0,
        ev_net_30bps: mean_gross - 30.0,
        mean_hold_minutes: (total_bars as f64) * 5.0 / (n as f64),
        tp_exit_share: (tp as f64) / (n as f64),
        sl_exit_share: (sl as f64) / (n as f64),
        oi_decay_exit_share: (decay as f64) / (n as f64),
        time_exit_share: (time as f64) / (n as f64),
    }
}

pub fn warn_if_empty_arms(report: &StudyEvaluationReport) {
    for arm in &report.directional_arms {
        if arm.total_events == 0 {
            warn!(arm = %arm.arm_id, "Directional arm had zero qualifying events");
        }
    }
}

// ============================================================================
// Phase 2: Strict Dev (Oct) -> Out-of-Sample (Nov) Sub-Strategy Refinement &
// Inverse-ATR Portfolio Position Sizing Verification
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MakerFastConfigResult {
    pub config_id: String,
    pub direction_filter: String,
    pub entry_mode: String,
    pub exit_profile: String,
    pub assumed_cost_bps: f64,
    pub dev_signals: usize,
    pub dev_fills: usize,
    pub dev_fill_rate: f64,
    pub dev_win_rate: f64,
    pub dev_payoff_ratio: f64,
    pub dev_ev_net_bps: f64,
    pub dev_ev_conservative_plus4bps: f64,
    pub oos_signals: usize,
    pub oos_fills: usize,
    pub oos_fill_rate: f64,
    pub oos_win_rate: f64,
    pub oos_payoff_ratio: f64,
    pub oos_ev_net_bps: f64,
    pub oos_ev_conservative_plus4bps: f64,
    pub mean_hold_minutes: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShortCascadeConfigResult {
    pub config_id: String,
    pub signal_filter: String,
    pub stop_exit_profile: String,
    pub sl_atr_mult: f64,
    pub max_hold_minutes: usize,
    pub dev_events: usize,
    pub dev_win_rate_20bps: f64,
    pub dev_payoff_ratio_20bps: f64,
    pub dev_profit_factor_20bps: f64,
    pub dev_ev_net_20bps: f64,
    pub oos_events: usize,
    pub oos_win_rate_20bps: f64,
    pub oos_payoff_ratio_20bps: f64,
    pub oos_profit_factor_20bps: f64,
    pub oos_ev_net_20bps: f64,
    pub oos_ev_net_30bps: f64,
    pub mean_sl_distance_bps: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PortfolioSizingSummary {
    pub sizing_name: String,
    pub description: String,
    pub max_concurrent_positions: usize,
    pub single_coin_cap_pct: f64,
    pub dev_executed_trades: usize,
    pub dev_skipped_by_cap: usize,
    pub dev_compounded_return_pct: f64,
    pub dev_max_drawdown_pct: f64,
    pub oos_executed_trades: usize,
    pub oos_skipped_by_cap: usize,
    pub oos_compounded_return_pct: f64,
    pub oos_max_drawdown_pct: f64,
    pub full_compounded_return_pct: f64,
    pub full_max_drawdown_pct: f64,
    pub return_to_max_dd: f64,
    pub mean_notional_weight_pct: f64,
    pub worst_losing_streak: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RefinementStudyReport {
    pub schema: String,
    pub manifest_sha256: String,
    pub dev_window: String,
    pub oos_window: String,
    pub maker_fast_grid: Vec<MakerFastConfigResult>,
    pub selected_maker_fast_config_id: String,
    pub short_cascade_grid: Vec<ShortCascadeConfigResult>,
    pub selected_short_cascade_config_id: String,
    pub short_cascade_portfolio_sizing: Vec<PortfolioSizingSummary>,
}

#[derive(Clone, Copy)]
enum MakerEntrySpec {
    MarketNextOpen,
    LimitAtCloseTt5bp,
    LimitPullback025AtrTt5bp,
}

impl MakerEntrySpec {
    fn label(self) -> &'static str {
        match self {
            Self::MarketNextOpen => "Market_NextOpen",
            Self::LimitAtCloseTt5bp => "Limit_Close_TT5bp",
            Self::LimitPullback025AtrTt5bp => "Limit_Pull0.25ATR_TT5bp",
        }
    }

    fn base_cost_bps(self) -> f64 {
        match self {
            Self::MarketNextOpen => 20.0,
            Self::LimitAtCloseTt5bp | Self::LimitPullback025AtrTt5bp => 10.0,
        }
    }
}

#[derive(Clone, Copy)]
struct FastExitSpec {
    label: &'static str,
    sl_mult: f64,
    tp_mult: f64,
    max_bars: usize,
}

#[derive(Clone, Copy)]
struct CascadeExitSpec {
    label: &'static str,
    sl_mult: f64,
    trail_mult: Option<f64>,
    max_bars: usize,
}

#[derive(Clone, Copy)]
pub struct ChronologicalTrade {
    pub entry_avail_ms: i64,
    pub exit_avail_ms: i64,
    /// Pre-evaluation `anchor_date` liquidity rank (`0..N`), strictly known before `eval_start`.
    pub symbol_rank: usize,
    pub split_bucket: SplitBucket,
    pub net_return_frac: f64,
    pub sl_distance_frac: f64,
}

/// Simulate passive limit or next-open market entry followed by fast Triple-Barrier + 10m OI-decay exit.
/// Returns `Some((gross_bps, hold_bars, exit_avail_ms))`, or `None` if a passive limit order did not
/// trade through by at least 5 bps within 2 bars (10m).
fn simulate_maker_fast_trade(
    slots: &[AlignedSlot5m],
    doi_10m: &[Option<f64>],
    sig_idx: usize,
    dir: i8,
    atr_15m_pct: f64,
    entry_spec: MakerEntrySpec,
    exit_spec: FastExitSpec,
) -> Option<(f64, usize, i64)> {
    let close_sig = slots[sig_idx].perp?.close;
    let d_sign = f64::from(dir);
    let trade_through = 0.0005_f64; // 5 bps strict trade-through requirement

    let (fill_bar, entry_px) = match entry_spec {
        MakerEntrySpec::MarketNextOpen => (sig_idx + 1, slots[sig_idx + 1].perp?.open),
        MakerEntrySpec::LimitAtCloseTt5bp | MakerEntrySpec::LimitPullback025AtrTt5bp => {
            let pullback = match entry_spec {
                MakerEntrySpec::LimitPullback025AtrTt5bp => 0.25 * atr_15m_pct,
                _ => 0.0,
            };
            let limit_px = close_sig * (1.0 - d_sign * pullback);
            let mut filled = None;
            for wait in 1..=2 {
                let p = slots.get(sig_idx + wait)?.perp?;
                let hit = if dir > 0 {
                    p.low <= limit_px * (1.0 - trade_through)
                } else {
                    p.high >= limit_px * (1.0 + trade_through)
                };
                if hit {
                    let fill_px = if dir > 0 {
                        p.open.min(limit_px)
                    } else {
                        p.open.max(limit_px)
                    };
                    filled = Some((sig_idx + wait, fill_px));
                    break;
                }
            }
            filled?
        }
    };

    let sl_dist = exit_spec.sl_mult * atr_15m_pct;
    let tp_dist = exit_spec.tp_mult * atr_15m_pct;
    let sl_px = entry_px * (1.0 - d_sign * sl_dist);
    let tp_px = entry_px * (1.0 + d_sign * tp_dist);
    let decay_gate = 0.4 * atr_15m_pct;

    // Conservative same-bar adverse-selection check on `fill_bar` for limit orders:
    // if the fill bar itself breached SL, count immediate Stop-Loss hit on `fill_bar`!
    if !matches!(entry_spec, MakerEntrySpec::MarketNextOpen) {
        let p_fill = slots[fill_bar].perp?;
        let same_bar_sl = if dir > 0 {
            p_fill.low <= sl_px
        } else {
            p_fill.high >= sl_px
        };
        if same_bar_sl {
            let fill_px = if dir > 0 {
                p_fill.open.min(sl_px)
            } else {
                p_fill.open.max(sl_px)
            };
            let gross_bps = d_sign * (fill_px / entry_px - 1.0) * 10_000.0;
            return Some((gross_bps, 1, slots[fill_bar].available_time_ms));
        }
    }

    let start_step = if matches!(entry_spec, MakerEntrySpec::MarketNextOpen) {
        0
    } else {
        1
    };

    for step in start_step..exit_spec.max_bars {
        let idx = fill_bar + step;
        let p = slots.get(idx)?.perp?;
        let hold_bars = step + 1;
        if let Some((gross_bps, _is_sl)) =
            executable_barrier_exit_bps(entry_px, dir, sl_px, Some(tp_px), &p)
        {
            return Some((gross_bps, hold_bars, slots[idx].available_time_ms));
        }
        if step + 1 < exit_spec.max_bars {
            let unreal = d_sign * (p.close / entry_px - 1.0);
            if unreal >= decay_gate
                && doi_10m
                    .get(idx)
                    .copied()
                    .flatten()
                    .is_some_and(|d| d <= -0.005)
            {
                let next_slot = slots.get(idx + 1)?;
                let next_open = next_slot.perp?.open;
                // `open[idx + 1]` executes at `slots[idx].available_time_ms` (`open_time_ms(idx + 1)`).
                return Some((
                    d_sign * (next_open / entry_px - 1.0) * 10_000.0,
                    hold_bars,
                    slots[idx].available_time_ms,
                ));
            }
        }
    }

    let last_idx = fill_bar + exit_spec.max_bars - 1;
    let last_slot = slots.get(last_idx)?;
    let final_close = last_slot.perp?.close;
    Some((
        d_sign * (final_close / entry_px - 1.0) * 10_000.0,
        exit_spec.max_bars,
        last_slot.available_time_ms,
    ))
}

/// Simulate short liquidation cascade trade from `open[sig_idx + 1]` with fixed SL, optional
/// causal Chandelier trailing stop (anchored on prior completed bars' lowest low), and max hold.
/// Gap-opens above `active_stop_px` fill at `bar.open.max(active_stop_px)`.
pub fn simulate_short_cascade_trade(
    slots: &[AlignedSlot5m],
    sig_idx: usize,
    atr_15m_pct: f64,
    sl_mult: f64,
    trail_mult: Option<f64>,
    max_bars: usize,
) -> Option<(f64, usize)> {
    let entry_px = slots.get(sig_idx + 1)?.perp?.open;
    let sl_dist = sl_mult * atr_15m_pct;
    let initial_stop_px = entry_px * (1.0 + sl_dist);
    let mut active_stop_px = initial_stop_px;
    let mut lowest_low = entry_px;

    for step in 1..=max_bars {
        let p = slots.get(sig_idx + step)?.perp?;
        // Check stop against active_stop_px updated strictly from PRIOR bars (causal!)
        if p.high >= active_stop_px {
            let fill_px = p.open.max(active_stop_px);
            let gross_bps = (1.0 - fill_px / entry_px) * 10_000.0;
            return Some((gross_bps, step));
        }
        lowest_low = lowest_low.min(p.low);
        if let Some(t_mult) = trail_mult {
            let candidate_stop = lowest_low * (1.0 + t_mult * atr_15m_pct);
            active_stop_px = active_stop_px.min(candidate_stop);
        }
    }

    let final_close = slots.get(sig_idx + max_bars)?.perp?.close;
    Some(((1.0 - final_close / entry_px) * 10_000.0, max_bars))
}

#[derive(Clone, Copy)]
struct SinglePeriodLedgerStats {
    executed: usize,
    skipped: usize,
    return_pct: f64,
    max_drawdown_pct: f64,
    weights_sum: f64,
    worst_losing_streak: usize,
}

fn run_single_period_ledger(
    trades: &[ChronologicalTrade],
    max_concurrent: usize,
    single_cap: f64,
    risk_budget_frac: Option<f64>,
) -> SinglePeriodLedgerStats {
    // Candidate ordering uses ONLY entry-time-known fields: `(entry_avail_ms, symbol_rank)`.
    // Future `exit_avail_ms` is NEVER consulted when prioritizing concurrent entries.
    let mut sorted = trades.to_vec();
    sorted.sort_by_key(|t| (t.entry_avail_ms, t.symbol_rank));

    #[derive(Clone, Copy)]
    struct OpenPosition {
        exit_avail_ms: i64,
        symbol_rank: usize,
        locked_notional: f64,
        dollar_pnl: f64,
    }

    let mut active: Vec<OpenPosition> = Vec::new();
    let mut equity = 1.0_f64;
    let mut peak = 1.0_f64;
    let mut max_dd = 0.0_f64;
    let mut executed = 0_usize;
    let mut skipped = 0_usize;
    let mut weights_sum = 0.0_f64;
    let mut cur_streak = 0_usize;
    let mut worst_streak = 0_usize;

    let settle_closed = |now_ms: i64,
                         open_pos: &mut Vec<OpenPosition>,
                         eq: &mut f64,
                         pk: &mut f64,
                         dd: &mut f64,
                         streak: &mut usize,
                         worst: &mut usize| {
        // Aggregate all positions closing at the exact same `exit_avail_ms` into one atomic
        // timestamp settlement before updating equity, peak, and drawdown so symbol ordering
        // among simultaneous exits can never create phantom intra-timestamp drawdowns.
        let mut by_exit_ts: BTreeMap<i64, (f64, Vec<(usize, f64)>)> = BTreeMap::new();
        let mut still_open = Vec::with_capacity(open_pos.len());
        for pos in open_pos.drain(..) {
            if pos.exit_avail_ms <= now_ms {
                let entry = by_exit_ts.entry(pos.exit_avail_ms).or_default();
                entry.0 += pos.dollar_pnl;
                entry.1.push((pos.symbol_rank, pos.dollar_pnl));
            } else {
                still_open.push(pos);
            }
        }
        for (_exit_ts, (batch_pnl, mut items)) in by_exit_ts {
            *eq = (*eq + batch_pnl).max(0.0);
            *pk = pk.max(*eq);
            if *pk > 0.0 {
                *dd = dd.max(1.0 - *eq / *pk);
            }
            items.sort_by_key(|x| x.0);
            for (_rank, pnl) in items {
                if pnl < 0.0 {
                    *streak += 1;
                    *worst = (*worst).max(*streak);
                } else {
                    *streak = 0;
                }
            }
        }
        *open_pos = still_open;
    };

    for tr in &sorted {
        settle_closed(
            tr.entry_avail_ms,
            &mut active,
            &mut equity,
            &mut peak,
            &mut max_dd,
            &mut cur_streak,
            &mut worst_streak,
        );

        if active.len() >= max_concurrent || equity <= 1e-9 {
            skipped += 1;
            continue;
        }
        let target_weight = match risk_budget_frac {
            None => single_cap,
            Some(rb) => (rb / tr.sl_distance_frac.max(0.002)).min(single_cap),
        };
        let committed_notional: f64 = active.iter().map(|p| p.locked_notional).sum();
        let remaining_unlevered = (equity - committed_notional).max(0.0);
        let locked_notional = (equity * target_weight).min(remaining_unlevered);
        if locked_notional <= 1e-9 {
            skipped += 1;
            continue;
        }
        let actual_weight = locked_notional / equity;
        weights_sum += actual_weight;
        executed += 1;
        active.push(OpenPosition {
            exit_avail_ms: tr.exit_avail_ms,
            symbol_rank: tr.symbol_rank,
            locked_notional,
            dollar_pnl: locked_notional * tr.net_return_frac,
        });
    }

    settle_closed(
        i64::MAX,
        &mut active,
        &mut equity,
        &mut peak,
        &mut max_dd,
        &mut cur_streak,
        &mut worst_streak,
    );

    SinglePeriodLedgerStats {
        executed,
        skipped,
        return_pct: (equity - 1.0) * 100.0,
        max_drawdown_pct: max_dd * 100.0,
        weights_sum,
        worst_losing_streak: worst_streak,
    }
}

/// Chronological unlevered portfolio simulator enforcing `max_concurrent_positions`, entry-time
/// `symbol_rank` priority, and entry-locked dollar notional settlement (`locked_notional * return`).
pub fn simulate_chronological_portfolio(
    sizing_name: &str,
    description: &str,
    trades: &[ChronologicalTrade],
    max_concurrent: usize,
    single_cap: f64,
    risk_budget_frac: Option<f64>,
) -> PortfolioSizingSummary {
    let dev_trades: Vec<ChronologicalTrade> = trades
        .iter()
        .copied()
        .filter(|t| t.split_bucket == SplitBucket::Dev)
        .collect();
    let oos_trades: Vec<ChronologicalTrade> = trades
        .iter()
        .copied()
        .filter(|t| t.split_bucket == SplitBucket::Oos)
        .collect();

    let dev = run_single_period_ledger(&dev_trades, max_concurrent, single_cap, risk_budget_frac);
    let oos = run_single_period_ledger(&oos_trades, max_concurrent, single_cap, risk_budget_frac);
    let full = run_single_period_ledger(trades, max_concurrent, single_cap, risk_budget_frac);

    PortfolioSizingSummary {
        sizing_name: sizing_name.to_owned(),
        description: description.to_owned(),
        max_concurrent_positions: max_concurrent,
        single_coin_cap_pct: single_cap * 100.0,
        dev_executed_trades: dev.executed,
        dev_skipped_by_cap: dev.skipped,
        dev_compounded_return_pct: dev.return_pct,
        dev_max_drawdown_pct: dev.max_drawdown_pct,
        oos_executed_trades: oos.executed,
        oos_skipped_by_cap: oos.skipped,
        oos_compounded_return_pct: oos.return_pct,
        oos_max_drawdown_pct: oos.max_drawdown_pct,
        full_compounded_return_pct: full.return_pct,
        full_max_drawdown_pct: full.max_drawdown_pct,
        return_to_max_dd: if full.max_drawdown_pct > 1e-6 {
            full.return_pct / full.max_drawdown_pct
        } else {
            0.0
        },
        mean_notional_weight_pct: if full.executed > 0 {
            full.weights_sum / (full.executed as f64) * 100.0
        } else {
            0.0
        },
        worst_losing_streak: full.worst_losing_streak,
    }
}

pub fn resolve_and_validate_split_date(
    eval_start: NaiveDate,
    eval_end: NaiveDate,
    split_date_override: Option<NaiveDate>,
) -> Result<NaiveDate> {
    let eval_days = (eval_end - eval_start).num_days() + 1;
    if eval_days < 4 {
        bail!(
            "evaluation window {}..{} ({eval_days} days) is too short for purged Dev/OOS split (need >= 4 days)",
            eval_start,
            eval_end
        );
    }
    let split_date = match split_date_override {
        Some(d) => d,
        None => eval_start + chrono::Duration::days((eval_days + 1) / 2),
    };
    if split_date <= eval_start || split_date > eval_end {
        bail!(
            "split_date ({split_date}) must satisfy eval_start ({eval_start}) < split_date <= eval_end ({eval_end})"
        );
    }
    Ok(split_date)
}

pub fn evaluate_refined_substrategies(
    cache_dir: &Path,
    manifest: &CollectionManifest,
    split_date_override: Option<NaiveDate>,
) -> Result<RefinementStudyReport> {
    let cache_index = verify_cache_against_manifest(cache_dir, manifest)?;
    let warmup_start = NaiveDate::parse_from_str(&manifest.warmup_start_date, "%Y-%m-%d")?;
    let eval_start = NaiveDate::parse_from_str(&manifest.eval_start_date, "%Y-%m-%d")?;
    let eval_end = NaiveDate::parse_from_str(&manifest.eval_end_date, "%Y-%m-%d")?;
    let split_date = resolve_and_validate_split_date(eval_start, eval_end, split_date_override)?;
    let dev_end_date = split_date.pred_opt().context("invalid split_date")?;

    let eval_start_avail_ms = Utc
        .from_utc_datetime(&eval_start.and_hms_opt(0, 0, 0).expect("valid"))
        .timestamp_millis()
        + BAR_INTERVAL_MS;
    // Exact UTC midnight of `split_date` (e.g. `2026-11-01 00:00:00.000 UTC`).
    // Dev trades must have `exit_avail_ms <= split_boundary_ms` (zero post-split price exposure).
    // OOS trades must have `signal_avail_ms >= split_boundary_ms`.
    let split_boundary_ms = Utc
        .from_utc_datetime(&split_date.and_hms_opt(0, 0, 0).expect("valid"))
        .timestamp_millis();

    let maker_entries = [
        MakerEntrySpec::MarketNextOpen,
        MakerEntrySpec::LimitAtCloseTt5bp,
        MakerEntrySpec::LimitPullback025AtrTt5bp,
    ];
    let fast_exits = [
        FastExitSpec {
            label: "15m_SL1.0_TP1.8",
            sl_mult: 1.0,
            tp_mult: 1.8,
            max_bars: 3,
        },
        FastExitSpec {
            label: "30m_SL1.2_TP2.2",
            sl_mult: 1.2,
            tp_mult: 2.2,
            max_bars: 6,
        },
    ];
    let dir_filters = ["Both", "ShortOnly", "AsymSpotLong+Short"];
    #[derive(Default)]
    struct MakerAcc {
        dev_signals: usize,
        oos_signals: usize,
        dev_gross: Vec<f64>,
        oos_gross: Vec<f64>,
        hold_bars: Vec<usize>,
    }
    let mut maker_accs: Vec<MakerAcc> = (0..18).map(|_| MakerAcc::default()).collect();

    let cascade_signals = [
        "S0_Z15_le_-1.5",
        "S1_Z15_le_-1.5_SpotDump",
        "S2_Z15_le_-1.5_PriorCrowd",
        "S3_Z15_le_-2.0_DeepFlush",
    ];
    let cascade_exits = [
        CascadeExitSpec {
            label: "SL1.2_Hold1h",
            sl_mult: 1.2,
            trail_mult: None,
            max_bars: 12,
        },
        CascadeExitSpec {
            label: "SL1.5_Hold1h",
            sl_mult: 1.5,
            trail_mult: None,
            max_bars: 12,
        },
        CascadeExitSpec {
            label: "SL1.5_Hold2h",
            sl_mult: 1.5,
            trail_mult: None,
            max_bars: 24,
        },
        CascadeExitSpec {
            label: "SL2.0_Hold2h",
            sl_mult: 2.0,
            trail_mult: None,
            max_bars: 24,
        },
        CascadeExitSpec {
            label: "SL1.5_Trail2.0_2h",
            sl_mult: 1.5,
            trail_mult: Some(2.0),
            max_bars: 24,
        },
    ];
    #[derive(Default)]
    struct CascadeAcc {
        dev_gross: Vec<f64>,
        oos_gross: Vec<f64>,
        sl_bps: Vec<f64>,
        chrono_trades: Vec<ChronologicalTrade>,
    }
    let mut cascade_accs: Vec<CascadeAcc> = (0..20).map(|_| CascadeAcc::default()).collect();

    for (sym_rank, binding) in manifest.selected_symbols.iter().enumerate() {
        let slots =
            load_aligned_symbol_series(cache_dir, &cache_index, binding, warmup_start, eval_end)?;
        let len = slots.len();

        let mut doi_10m = vec![None; len];
        let mut doi_15m = vec![None; len];
        let mut doi_1h = vec![None; len];
        let mut doi_4h = vec![None; len];
        for i in 0..len {
            if let Some(m_now) = slots[i].metric {
                if i >= 2 {
                    if let Some(m_prev) = slots[i - 2].metric {
                        doi_10m[i] = Some(
                            (m_now.sum_open_interest - m_prev.sum_open_interest)
                                / m_prev.sum_open_interest,
                        );
                    }
                }
                if i >= 3 {
                    if let Some(m_prev) = slots[i - 3].metric {
                        doi_15m[i] = Some(
                            (m_now.sum_open_interest - m_prev.sum_open_interest)
                                / m_prev.sum_open_interest,
                        );
                    }
                }
                if i >= 12 {
                    if let Some(m_prev) = slots[i - 12].metric {
                        doi_1h[i] = Some(
                            (m_now.sum_open_interest - m_prev.sum_open_interest)
                                / m_prev.sum_open_interest,
                        );
                    }
                }
                if i >= 48 {
                    if let Some(m_prev) = slots[i - 48].metric {
                        doi_4h[i] = Some(
                            (m_now.sum_open_interest - m_prev.sum_open_interest)
                                / m_prev.sum_open_interest,
                        );
                    }
                }
            }
        }

        let z_oi_10m = causal_zscore_series(&doi_10m, ZSCORE_WINDOW_BARS, ZSCORE_MIN_VALID_BARS);
        let z_oi_15m = causal_zscore_series(&doi_15m, ZSCORE_WINDOW_BARS, ZSCORE_MIN_VALID_BARS);
        let z_oi_1h = causal_zscore_series(&doi_1h, ZSCORE_WINDOW_BARS, ZSCORE_MIN_VALID_BARS);
        let z_oi_4h = causal_zscore_series(&doi_4h, ZSCORE_WINDOW_BARS, ZSCORE_MIN_VALID_BARS);

        let mut next_maker_bar = [0_usize; 18];
        let mut next_cascade_bar = [0_usize; 20];

        for i in 51..len.saturating_sub(30) {
            let slot = &slots[i];
            if slot.available_time_ms < eval_start_avail_ms {
                continue;
            }
            if !slots[i - 51..=i + 26].iter().all(|s| s.perp.is_some()) {
                continue;
            }

            let mut tr_15m_sum = 0.0_f64;
            for blk in 0..16 {
                let end_idx = i - blk * 3;
                let start_idx = end_idx - 2;
                let prev_close = slots[start_idx - 1].perp.expect("checked").close;
                let mut hi = f64::NEG_INFINITY;
                let mut lo = f64::INFINITY;
                for s in &slots[start_idx..=end_idx] {
                    let p = s.perp.expect("checked");
                    hi = hi.max(p.high);
                    lo = lo.min(p.low);
                }
                let tr = (hi - lo)
                    .max((hi - prev_close).abs())
                    .max((lo - prev_close).abs());
                tr_15m_sum += tr / prev_close;
            }
            let atr_15m_pct = (tr_15m_sum / 16.0).max(0.0005);
            let atr_4h_scale = atr_15m_pct * 4.0;

            let cur_perp = slot.perp.expect("checked");
            let close_now = cur_perp.close;
            let close_15m_ago = slots[i - 3].perp.expect("checked").close;
            let ret_15m = close_now / close_15m_ago - 1.0;
            let ret_prior_4h = close_15m_ago / slots[i - 51].perp.expect("checked").close - 1.0;

            let mut prior_1h_high = f64::NEG_INFINITY;
            let mut prior_1h_low = f64::INFINITY;
            for s in &slots[i - 12..i] {
                let p = s.perp.expect("checked");
                prior_1h_high = prior_1h_high.max(p.high);
                prior_1h_low = prior_1h_low.min(p.low);
            }
            let breakout_up = close_now > prior_1h_high && ret_15m >= 0.8 * atr_15m_pct;
            let breakout_dn = close_now < prior_1h_low && ret_15m <= -0.8 * atr_15m_pct;
            if !breakout_up && !breakout_dn {
                continue;
            }
            let dir: i8 = if breakout_up { 1 } else { -1 };

            let spot_imb_15m = if slots[i - 2].spot.is_some()
                && slots[i - 1].spot.is_some()
                && slots[i].spot.is_some()
            {
                let s0 = slots[i - 2].spot.expect("checked");
                let s1 = slots[i - 1].spot.expect("checked");
                let s2 = slots[i].spot.expect("checked");
                let q = s0.quote_volume + s1.quote_volume + s2.quote_volume;
                if q > 0.0 {
                    Some((s0.net_taker_quote() + s1.net_taker_quote() + s2.net_taker_quote()) / q)
                } else {
                    None
                }
            } else {
                None
            };
            let basis_bps = slot.basis_close.map(|b| b * 10_000.0);

            // --- Sub-Direction A: Multi-Horizon OI Cascade (15m/30m Fast Maker) ---
            let is_c2 = ret_prior_4h.abs() <= 2.5 * atr_4h_scale
                && z_oi_4h[i].is_some_and(|z| z >= 1.0)
                && z_oi_1h[i].is_some_and(|z| z >= 1.5)
                && z_oi_15m[i].is_some_and(|z| z >= 1.5)
                && z_oi_10m[i].is_some_and(|z| z >= 1.0);

            if is_c2 {
                let dir_pass = [
                    true,
                    dir < 0,
                    dir < 0
                        || (spot_imb_15m.is_some_and(|imb| imb >= 0.08)
                            && basis_bps.is_some_and(|b| b <= 3.0)),
                ];
                for (d_idx, &passed) in dir_pass.iter().enumerate() {
                    if !passed {
                        continue;
                    }
                    for (e_idx, &entry_spec) in maker_entries.iter().enumerate() {
                        for (x_idx, &exit_spec) in fast_exits.iter().enumerate() {
                            let cfg_idx = d_idx * 6 + e_idx * 2 + x_idx;
                            if i < next_maker_bar[cfg_idx] {
                                continue;
                            }
                            let acc = &mut maker_accs[cfg_idx];
                            if let Some((gross_bps, held, exit_avail_ms)) =
                                simulate_maker_fast_trade(
                                    &slots,
                                    &doi_10m,
                                    i,
                                    dir,
                                    atr_15m_pct,
                                    entry_spec,
                                    exit_spec,
                                )
                            {
                                match classify_purged_split(
                                    slot.available_time_ms,
                                    exit_avail_ms,
                                    split_boundary_ms,
                                ) {
                                    SplitBucket::Dev => {
                                        acc.dev_signals += 1;
                                        acc.dev_gross.push(gross_bps);
                                    }
                                    SplitBucket::Oos => {
                                        acc.oos_signals += 1;
                                        acc.oos_gross.push(gross_bps);
                                    }
                                    SplitBucket::PurgedBoundary => {}
                                }
                                acc.hold_bars.push(held);
                                next_maker_bar[cfg_idx] = i + exit_spec.max_bars + 3;
                            } else {
                                let wait_end_avail_ms = slots[i + 2].available_time_ms;
                                match classify_purged_split(
                                    slot.available_time_ms,
                                    wait_end_avail_ms,
                                    split_boundary_ms,
                                ) {
                                    SplitBucket::Dev => acc.dev_signals += 1,
                                    SplitBucket::Oos => acc.oos_signals += 1,
                                    SplitBucket::PurgedBoundary => {}
                                }
                                next_maker_bar[cfg_idx] = i + 3;
                            }
                        }
                    }
                }
            }

            // --- Sub-Direction B: Downside Breakdown + Sharp OI Drop (Short Liquidation Cascade) ---
            if breakout_dn {
                let prior_crowded = z_oi_4h[i - 3].is_some_and(|z| z >= 0.0)
                    || slots[i - 3]
                        .basis_close
                        .is_some_and(|b| b * 10_000.0 >= -2.0);
                let sig_pass = [
                    z_oi_15m[i].is_some_and(|z| z <= -1.5),
                    z_oi_15m[i].is_some_and(|z| z <= -1.5)
                        && spot_imb_15m.is_some_and(|imb| imb <= -0.05),
                    z_oi_15m[i].is_some_and(|z| z <= -1.5) && prior_crowded,
                    z_oi_15m[i].is_some_and(|z| z <= -2.0),
                ];
                for (s_idx, &passed) in sig_pass.iter().enumerate() {
                    if !passed {
                        continue;
                    }
                    for (x_idx, &x_spec) in cascade_exits.iter().enumerate() {
                        let cfg_idx = s_idx * 5 + x_idx;
                        if i < next_cascade_bar[cfg_idx] {
                            continue;
                        }
                        if let Some((gross_bps, held)) = simulate_short_cascade_trade(
                            &slots,
                            i,
                            atr_15m_pct,
                            x_spec.sl_mult,
                            x_spec.trail_mult,
                            x_spec.max_bars,
                        ) {
                            let acc = &mut cascade_accs[cfg_idx];
                            let exit_avail_ms = slots[i + held].available_time_ms;
                            let bucket = classify_purged_split(
                                slot.available_time_ms,
                                exit_avail_ms,
                                split_boundary_ms,
                            );
                            match bucket {
                                SplitBucket::Dev => acc.dev_gross.push(gross_bps),
                                SplitBucket::Oos => acc.oos_gross.push(gross_bps),
                                SplitBucket::PurgedBoundary => {}
                            }
                            let sl_frac = x_spec.sl_mult * atr_15m_pct;
                            acc.sl_bps.push(sl_frac * 10_000.0);
                            acc.chrono_trades.push(ChronologicalTrade {
                                entry_avail_ms: slot.available_time_ms,
                                exit_avail_ms,
                                symbol_rank: sym_rank,
                                split_bucket: bucket,
                                net_return_frac: (gross_bps - 20.0) / 10_000.0,
                                sl_distance_frac: sl_frac,
                            });
                            next_cascade_bar[cfg_idx] = i + x_spec.max_bars;
                        }
                    }
                }
            }
        }
    }

    let mut maker_fast_grid = Vec::with_capacity(18);
    let mut best_maker_idx = 0_usize;
    let mut best_maker_dev_score = f64::NEG_INFINITY;

    for (d_idx, &dir_label) in dir_filters.iter().enumerate() {
        for (e_idx, &entry_spec) in maker_entries.iter().enumerate() {
            for (x_idx, &exit_spec) in fast_exits.iter().enumerate() {
                let cfg_idx = d_idx * 6 + e_idx * 2 + x_idx;
                let acc = &maker_accs[cfg_idx];
                let cost = entry_spec.base_cost_bps();
                let (dev_wr, dev_rr, _, dev_ev) = stats_at_cost(&acc.dev_gross, cost);
                let (oos_wr, oos_rr, _, oos_ev) = stats_at_cost(&acc.oos_gross, cost);
                if acc.dev_gross.len() >= 40 && dev_ev > best_maker_dev_score {
                    best_maker_dev_score = dev_ev;
                    best_maker_idx = cfg_idx;
                }
                let mean_hold = if acc.hold_bars.is_empty() {
                    0.0
                } else {
                    (acc.hold_bars.iter().sum::<usize>() as f64) * 5.0
                        / (acc.hold_bars.len() as f64)
                };
                maker_fast_grid.push(MakerFastConfigResult {
                    config_id: format!(
                        "A{:02}_{}_{}_{}",
                        cfg_idx + 1,
                        dir_label,
                        entry_spec.label(),
                        exit_spec.label
                    ),
                    direction_filter: dir_label.to_owned(),
                    entry_mode: entry_spec.label().to_owned(),
                    exit_profile: exit_spec.label.to_owned(),
                    assumed_cost_bps: cost,
                    dev_signals: acc.dev_signals,
                    dev_fills: acc.dev_gross.len(),
                    dev_fill_rate: safe_rate(acc.dev_gross.len() as u64, acc.dev_signals as u64),
                    dev_win_rate: dev_wr,
                    dev_payoff_ratio: dev_rr,
                    dev_ev_net_bps: dev_ev,
                    dev_ev_conservative_plus4bps: if acc.dev_gross.is_empty() {
                        0.0
                    } else {
                        dev_ev - 4.0
                    },
                    oos_signals: acc.oos_signals,
                    oos_fills: acc.oos_gross.len(),
                    oos_fill_rate: safe_rate(acc.oos_gross.len() as u64, acc.oos_signals as u64),
                    oos_win_rate: oos_wr,
                    oos_payoff_ratio: oos_rr,
                    oos_ev_net_bps: oos_ev,
                    oos_ev_conservative_plus4bps: if acc.oos_gross.is_empty() {
                        0.0
                    } else {
                        oos_ev - 4.0
                    },
                    mean_hold_minutes: mean_hold,
                });
            }
        }
    }

    if best_maker_dev_score.is_infinite() {
        bail!("no Maker fast-trend configuration had >= 40 purged Dev fills in {eval_start}..{dev_end_date}");
    }

    let mut short_cascade_grid = Vec::with_capacity(20);
    let mut best_cascade_idx = 0_usize;
    let mut best_cascade_dev_score = f64::NEG_INFINITY;

    for (s_idx, &sig_label) in cascade_signals.iter().enumerate() {
        for (x_idx, &x_spec) in cascade_exits.iter().enumerate() {
            let cfg_idx = s_idx * 5 + x_idx;
            let acc = &cascade_accs[cfg_idx];
            let (dev_wr, dev_rr, dev_pf, dev_ev) = stats_at_cost(&acc.dev_gross, 20.0);
            let (oos_wr, oos_rr, oos_pf, oos_ev) = stats_at_cost(&acc.oos_gross, 20.0);
            if acc.dev_gross.len() >= 150 && dev_ev > best_cascade_dev_score {
                best_cascade_dev_score = dev_ev;
                best_cascade_idx = cfg_idx;
            }
            short_cascade_grid.push(ShortCascadeConfigResult {
                config_id: format!("B{:02}_{}_{}", cfg_idx + 1, sig_label, x_spec.label),
                signal_filter: sig_label.to_owned(),
                stop_exit_profile: x_spec.label.to_owned(),
                sl_atr_mult: x_spec.sl_mult,
                max_hold_minutes: x_spec.max_bars * 5,
                dev_events: acc.dev_gross.len(),
                dev_win_rate_20bps: dev_wr,
                dev_payoff_ratio_20bps: dev_rr,
                dev_profit_factor_20bps: dev_pf,
                dev_ev_net_20bps: dev_ev,
                oos_events: acc.oos_gross.len(),
                oos_win_rate_20bps: oos_wr,
                oos_payoff_ratio_20bps: oos_rr,
                oos_profit_factor_20bps: oos_pf,
                oos_ev_net_20bps: oos_ev,
                oos_ev_net_30bps: if acc.oos_gross.is_empty() {
                    0.0
                } else {
                    oos_ev - 10.0
                },
                mean_sl_distance_bps: mean(&acc.sl_bps),
            });
        }
    }

    if best_cascade_dev_score.is_infinite() {
        bail!("no Short cascade configuration had >= 150 purged Dev events in {eval_start}..{dev_end_date}");
    }

    let winner_trades = &cascade_accs[best_cascade_idx].chrono_trades;
    let short_cascade_portfolio_sizing = vec![
        simulate_chronological_portfolio(
            "EqualNotional_20pct_Cap4",
            "固定单笔 20% 名义仓位，最多同时持仓 4 币（总敞口 <= 80%）",
            winner_trades,
            4,
            0.20,
            None,
        ),
        simulate_chronological_portfolio(
            "InvATR_Risk35bps_Cap4",
            "反 ATR 波动率定仓：单笔止损风险固定为净值 0.35%，单币上限 25%，最多 4 币并发",
            winner_trades,
            4,
            0.25,
            Some(0.0035),
        ),
        simulate_chronological_portfolio(
            "InvATR_Risk50bps_Cap4",
            "反 ATR 波动率定仓：单笔止损风险固定为净值 0.50%，单币上限 25%，最多 4 币并发",
            winner_trades,
            4,
            0.25,
            Some(0.0050),
        ),
    ];

    Ok(RefinementStudyReport {
        schema: "monday.binance_vision_oi_refinement_report.v1".to_owned(),
        manifest_sha256: manifest.manifest_sha256.clone(),
        dev_window: format!(
            "{}..{}",
            eval_start.format("%Y-%m-%d"),
            dev_end_date.format("%Y-%m-%d")
        ),
        oos_window: format!(
            "{}..{}",
            split_date.format("%Y-%m-%d"),
            eval_end.format("%Y-%m-%d")
        ),
        selected_maker_fast_config_id: maker_fast_grid[best_maker_idx].config_id.clone(),
        maker_fast_grid,
        selected_short_cascade_config_id: short_cascade_grid[best_cascade_idx].config_id.clone(),
        short_cascade_grid,
        short_cascade_portfolio_sizing,
    })
}

fn stats_at_cost(gross_bps: &[f64], cost_bps: f64) -> (f64, f64, f64, f64) {
    if gross_bps.is_empty() {
        return (0.0, 0.0, 0.0, 0.0);
    }
    let mut wins = Vec::new();
    let mut losses = Vec::new();
    for &g in gross_bps {
        let net = g - cost_bps;
        if net > 0.0 {
            wins.push(net);
        } else {
            losses.push(net.abs());
        }
    }
    let wr = (wins.len() as f64) / (gross_bps.len() as f64);
    let avg_w = mean(&wins);
    let avg_l = mean(&losses);
    let rr = if avg_l > 1e-9 { avg_w / avg_l } else { 0.0 };
    let sum_w: f64 = wins.iter().sum();
    let sum_l: f64 = losses.iter().sum();
    let pf = if sum_l > 1e-9 { sum_w / sum_l } else { 0.0 };
    let ev = mean(gross_bps) - cost_bps;
    (wr, rr, pf, ev)
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::DeflateEncoder;
    use flate2::Compression;
    use std::io::Write;

    fn build_test_zip(filename: &str, content: &[u8]) -> Vec<u8> {
        let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(content).unwrap();
        let compressed = encoder.finish().unwrap();
        let crc = crc32_ieee(content);
        let name_bytes = filename.as_bytes();

        let mut zip = Vec::new();
        // Local File Header
        zip.extend_from_slice(&[0x50, 0x4b, 0x03, 0x04]);
        zip.extend_from_slice(&20u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&8u16.to_le_bytes()); // Deflate
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&crc.to_le_bytes());
        zip.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(content.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(name_bytes);
        zip.extend_from_slice(&compressed);

        let cd_offset = zip.len() as u32;
        // Central Directory Header
        zip.extend_from_slice(&[0x50, 0x4b, 0x01, 0x02]);
        zip.extend_from_slice(&20u16.to_le_bytes());
        zip.extend_from_slice(&20u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&8u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&crc.to_le_bytes());
        zip.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(content.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u32.to_le_bytes());
        zip.extend_from_slice(&0u32.to_le_bytes()); // local header offset 0
        zip.extend_from_slice(name_bytes);
        let cd_size = (zip.len() as u32) - cd_offset;

        // EOCD
        zip.extend_from_slice(&[0x50, 0x4b, 0x05, 0x06]);
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&1u16.to_le_bytes());
        zip.extend_from_slice(&1u16.to_le_bytes());
        zip.extend_from_slice(&cd_size.to_le_bytes());
        zip.extend_from_slice(&cd_offset.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip
    }

    #[test]
    fn zip_extractor_verifies_crc_and_rejects_tampering() {
        let payload = b"open_time,open,high,low,close\n1795996800000,71.35,71.39,71.17,71.35\n";
        let mut zip = build_test_zip("sample.csv", payload);
        let extracted = extract_single_csv_from_zip(&zip).unwrap();
        assert_eq!(extracted, payload);

        // Flip one compressed payload byte (after 30-byte local header + 10-byte filename) -> must fail closed
        let flip_idx = 30 + "sample.csv".len() + 2;
        zip[flip_idx] ^= 0xff;
        assert!(extract_single_csv_from_zip(&zip).is_err());
    }

    #[test]
    fn spot_microsecond_and_usdm_millisecond_klines_align_to_exact_pit_clock() {
        let usdm_csv = b"open_time,open,high,low,close,volume,close_time,quote_volume,count,taker_buy_volume,taker_buy_quote_volume,ignore\n\
1795996800000,71.35,71.39,71.17,71.35,75539.13,1795997099999,5383566.7391,8673,30208.74,2153371.8321,0\n";
        let spot_csv = b"1795996800000000,71.39,71.43,71.21,71.39,6346.747,1795997099999999,452419.82608,2199,3850.784,274507.10986,0\n";

        let u_bars = parse_kline_5m_csv(usdm_csv, true).unwrap();
        let s_bars = parse_kline_5m_csv(spot_csv, true).unwrap();
        assert_eq!(u_bars.len(), 1);
        assert_eq!(s_bars.len(), 1);
        assert_eq!(u_bars[0].open_time_ms, s_bars[0].open_time_ms);
        assert_eq!(u_bars[0].available_time_ms(), 1_795_997_100_000);
        assert!((s_bars[0].net_taker_quote() - (2.0 * 274507.10986 - 452419.82608)).abs() < 1e-6);
    }

    #[test]
    fn metrics_parser_matches_candle_close_availability_and_rejects_wrong_symbol() {
        let metrics_csv = b"create_time,symbol,sum_open_interest,sum_open_interest_value,count_toptrader_long_short_ratio\n\
2026-11-30 00:00:00,SOLUSDT,7500000.0,535000000.0,4.5\n\
2026-11-30 00:05:00,SOLUSDT,7495761.43,535114598.12,4.55\n";
        let rows = parse_metrics_5m_csv(metrics_csv, "SOLUSDT").unwrap();
        assert_eq!(rows.len(), 2);
        // `create_time = 00:00:00` is bucket `[00:00, 00:05)`, available at `00:05:00` (1795997100000 ms)
        assert_eq!(rows[0].available_time_ms, 1_795_997_100_000);
        assert!(parse_metrics_5m_csv(metrics_csv, "BTCUSDT").is_err());
    }

    #[test]
    fn symbol_mapping_handles_1000_multiplier_and_excludes_majors_and_stables() {
        let spot: BTreeSet<String> = ["SOLUSDT", "PEPEUSDT", "BONKUSDT", "BTCUSDT", "USDCUSDT"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        assert_eq!(
            map_usdm_to_spot_symbol("SOLUSDT", &spot).as_deref(),
            Some("SOLUSDT")
        );
        assert_eq!(
            map_usdm_to_spot_symbol("1000PEPEUSDT", &spot).as_deref(),
            Some("PEPEUSDT")
        );
        assert_eq!(map_usdm_to_spot_symbol("BTCUSDT", &spot), None);
        assert_eq!(map_usdm_to_spot_symbol("USDCUSDT", &spot), None);
    }

    #[test]
    fn sha256_checksum_parser_enforces_exact_digest() {
        let data = b"monday-governed-bytes";
        let expected = format!("{}  sample.zip\n", hex::encode(Sha256::digest(data)));
        assert!(verify_bytes_sha256(data, &expected).is_ok());
        assert!(verify_bytes_sha256(b"tampered", &expected).is_err());
    }

    #[test]
    fn causal_zscore_never_peeks_ahead_and_preserves_gaps() {
        let mut series: Vec<Option<f64>> = (0..700).map(|k| Some((k % 7) as f64)).collect();
        series[650] = None;
        series[699] = Some(50.0); // large positive spike at the last index
        let z = causal_zscore_series(&series, 600, 576);
        assert!(z[500].is_none()); // below min_valid
        assert!(z[650].is_none()); // missing value stays None, never imputed
        assert!(z[698].unwrap().abs() < 2.0); // unaffected by spike at 699!
        assert!(z[699].unwrap() > 5.0);
    }

    #[test]
    fn metrics_parser_sorts_unordered_shards_and_drops_conflicting_duplicates() {
        let metrics_csv = b"create_time,symbol,sum_open_interest,sum_open_interest_value\n\
2026-11-30 22:55:00,SOLUSDT,7600000.0,540000000.0\n\
2026-11-30 00:10:00,SOLUSDT,7500000.0,535000000.0\n\
2026-11-30 00:15:00,SOLUSDT,7510000.0,536000000.0\n\
2026-11-30 00:15:00,SOLUSDT,7999999.0,580000000.0\n";
        let rows = parse_metrics_5m_csv(metrics_csv, "SOLUSDT").unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows[0].available_time_ms < rows[1].available_time_ms);
    }

    #[test]
    fn chronological_portfolio_enforces_concurrency_cap_entry_rank_and_locked_notional() {
        // 1. Four simultaneous trades at 20% weight and +10% return must yield +8.0000% (additive
        //    entry-locked notional), NOT (1.02)^4 - 1 = 8.2432% retroactive compounding.
        let simultaneous = (0..4)
            .map(|r| ChronologicalTrade {
                entry_avail_ms: 1_000,
                exit_avail_ms: 5_000,
                symbol_rank: r,
                split_bucket: SplitBucket::Dev,
                net_return_frac: 0.10,
                sl_distance_frac: 0.02,
            })
            .collect::<Vec<_>>();
        let sim_summary =
            simulate_chronological_portfolio("eq", "eq", &simultaneous, 4, 0.20, None);
        assert_eq!(sim_summary.dev_executed_trades, 4);
        assert!((sim_summary.dev_compounded_return_pct - 8.0).abs() < 1e-9);

        // 2. Same-bar tie-breaking must select lower `symbol_rank` (known pre-eval), NOT earlier `exit_avail_ms`.
        let tie_trades = vec![
            ChronologicalTrade {
                entry_avail_ms: 1_000,
                exit_avail_ms: 2_000, // exits earlier, but worse symbol_rank == 5
                symbol_rank: 5,
                split_bucket: SplitBucket::Dev,
                net_return_frac: 0.50,
                sl_distance_frac: 0.02,
            },
            ChronologicalTrade {
                entry_avail_ms: 1_000,
                exit_avail_ms: 9_000, // exits later, but higher priority symbol_rank == 0
                symbol_rank: 0,
                split_bucket: SplitBucket::Dev,
                net_return_frac: 0.02,
                sl_distance_frac: 0.05, // 0.005 / 0.05 = 10% weight -> +0.20%
            },
            ChronologicalTrade {
                entry_avail_ms: 9_000,
                exit_avail_ms: 12_000,
                symbol_rank: 1,
                split_bucket: SplitBucket::Oos,
                net_return_frac: -0.01,
                sl_distance_frac: 0.01, // 0.005 / 0.01 = 50% -> clamped to 25% -> -0.25%
            },
        ];
        let summary =
            simulate_chronological_portfolio("test", "test", &tie_trades, 1, 0.25, Some(0.005));
        assert_eq!(summary.dev_executed_trades, 1);
        assert_eq!(summary.dev_skipped_by_cap, 1);
        assert_eq!(summary.oos_executed_trades, 1);
        assert!((summary.dev_compounded_return_pct - 0.20).abs() < 1e-9);
        assert!((summary.oos_compounded_return_pct - (-0.25)).abs() < 1e-9);
    }

    #[test]
    fn gap_open_above_short_stop_uses_executable_open_price() {
        let slots = vec![
            AlignedSlot5m {
                available_time_ms: 300_000,
                perp: Some(Kline5m {
                    open_time_ms: 0,
                    open: 100.0,
                    high: 100.5,
                    low: 99.5,
                    close: 100.0,
                    quote_volume: 1000.0,
                    taker_buy_quote_volume: 500.0,
                }),
                ..AlignedSlot5m::default()
            },
            AlignedSlot5m {
                available_time_ms: 600_000,
                perp: Some(Kline5m {
                    open_time_ms: 300_000,
                    open: 100.0, // entry_px = 100.0, stop = 102.0 (sl_mult=2.0, atr=0.01)
                    high: 101.0,
                    low: 99.0,
                    close: 100.5,
                    quote_volume: 1000.0,
                    taker_buy_quote_volume: 500.0,
                }),
                ..AlignedSlot5m::default()
            },
            AlignedSlot5m {
                available_time_ms: 900_000,
                perp: Some(Kline5m {
                    open_time_ms: 600_000,
                    open: 105.0, // Gaps above stop=102.0; never trades at 102.0 (low=104.0)!
                    high: 106.0,
                    low: 104.0,
                    close: 104.5,
                    quote_volume: 1000.0,
                    taker_buy_quote_volume: 500.0,
                }),
                ..AlignedSlot5m::default()
            },
        ];
        let (gross_bps, held) =
            simulate_short_cascade_trade(&slots, 0, 0.01, 2.0, None, 2).unwrap();
        assert_eq!(held, 2);
        // Must record -500 bps (exit at 105.0 open), NOT -200 bps (102.0 stop)!
        assert!((gross_bps - (-500.0)).abs() < 1e-9);
    }

    #[test]
    fn purged_split_and_split_date_validation_prevent_boundary_leakage() {
        assert_eq!(classify_purged_split(900, 1_000, 1_000), SplitBucket::Dev);
        assert_eq!(
            classify_purged_split(900, 1_001, 1_000),
            SplitBucket::PurgedBoundary
        );
        assert_eq!(classify_purged_split(1_000, 1_300, 1_000), SplitBucket::Oos);

        let s = NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();
        let e = NaiveDate::from_ymd_opt(2026, 12, 31).unwrap();
        let auto_split = resolve_and_validate_split_date(s, e, None).unwrap();
        assert_eq!(auto_split, NaiveDate::from_ymd_opt(2026, 12, 17).unwrap());
        assert!(resolve_and_validate_split_date(
            s,
            e,
            Some(NaiveDate::from_ymd_opt(2026, 11, 1).unwrap())
        )
        .is_err());
    }

    #[test]
    fn manifest_cache_binding_rejects_deleted_verified_archive_or_post_eval_anchor() {
        let dir = tempfile::tempdir().unwrap();
        let rel = "data/futures/um/daily/metrics/SOLUSDT/SOLUSDT-metrics-2026-09-30.zip";
        let zip_bytes = build_test_zip(
            "s.csv",
            b"create_time,symbol,sum_open_interest,sum_open_interest_value\n",
        );
        let sha = hex::encode(Sha256::digest(&zip_bytes));
        let raw_zip = dir.path().join("raw").join(rel);
        fs::create_dir_all(raw_zip.parent().unwrap()).unwrap();
        fs::write(&raw_zip, &zip_bytes).unwrap();
        fs::write(
            dir.path().join("raw").join(format!("{rel}.CHECKSUM")),
            format!("{sha}  SOLUSDT-metrics-2026-09-30.zip\n"),
        )
        .unwrap();

        let syms = vec![SymbolPairBinding {
            usdm_symbol: "SOLUSDT".to_owned(),
            spot_symbol: "SOLUSDT".to_owned(),
            anchor_date: "2026-09-30".to_owned(),
            anchor_usdm_quote_volume: 100_000_000.0,
        }];
        let recs = vec![ArchiveVerificationRecord {
            relative_path: rel.to_owned(),
            sha256: sha,
            bytes: zip_bytes.len() as u64,
        }];
        let missing: BTreeSet<String> = BTreeSet::new();
        fs::write(
            dir.path().join("verified_archives.json"),
            serde_json::to_vec(&recs).unwrap(),
        )
        .unwrap();
        fs::write(
            dir.path().join("missing_archives.json"),
            serde_json::to_vec(&missing).unwrap(),
        )
        .unwrap();

        let mut manifest = CollectionManifest {
            schema: "monday.binance_vision_oi_study_manifest.v1".to_owned(),
            source_origin: BINANCE_VISION_ORIGIN.to_owned(),
            anchor_date: "2026-09-30".to_owned(),
            warmup_start_date: "2026-09-23".to_owned(),
            eval_start_date: "2026-10-01".to_owned(),
            eval_end_date: "2026-10-10".to_owned(),
            min_listing_age_days: 14,
            min_anchor_quote_volume: 25_000_000.0,
            selected_symbols: syms,
            verified_archives_count: 1,
            missing_archives_count: 0,
            manifest_sha256: String::new(),
        };
        manifest.manifest_sha256 = compute_manifest_sha256(&manifest, &recs, &missing).unwrap();

        let idx = verify_cache_against_manifest(dir.path(), &manifest).unwrap();
        assert!(read_verified_cached_zip(dir.path(), &idx, rel)
            .unwrap()
            .is_some());

        // Mutating `warmup_start_date` without recomputing `manifest_sha256` must fail closed!
        let mut tampered_dates = manifest.clone();
        tampered_dates.warmup_start_date = "2026-09-27".to_owned();
        assert!(verify_cache_against_manifest(dir.path(), &tampered_dates).is_err());

        // Deleting a verified file from disk must fail closed rather than returning Ok(None)
        fs::remove_file(&raw_zip).unwrap();
        assert!(read_verified_cached_zip(dir.path(), &idx, rel).is_err());

        // Same-day anchor_date == eval_start_date must fail closed
        manifest.anchor_date = "2026-10-01".to_owned();
        manifest.manifest_sha256 = compute_manifest_sha256(&manifest, &recs, &missing).unwrap();
        assert!(verify_cache_against_manifest(dir.path(), &manifest).is_err());
    }

    #[test]
    fn simultaneous_offsetting_exits_produce_zero_phantom_drawdown_and_metrics_value_conflict_drops(
    ) {
        // Two simultaneous 20% positions exiting at t=5000 with +10% and -10% net returns:
        // net timestamp PnL is 0.0, so MaxDD must be 0.0% regardless of symbol_rank ordering!
        for swap in [false, true] {
            let (r1, r2) = if swap { (1, 0) } else { (0, 1) };
            let trades = vec![
                ChronologicalTrade {
                    entry_avail_ms: 1_000,
                    exit_avail_ms: 5_000,
                    symbol_rank: r1,
                    split_bucket: SplitBucket::Dev,
                    net_return_frac: 0.10,
                    sl_distance_frac: 0.02,
                },
                ChronologicalTrade {
                    entry_avail_ms: 1_000,
                    exit_avail_ms: 5_000,
                    symbol_rank: r2,
                    split_bucket: SplitBucket::Dev,
                    net_return_frac: -0.10,
                    sl_distance_frac: 0.02,
                },
            ];
            let res = simulate_chronological_portfolio("sim", "sim", &trades, 4, 0.20, None);
            assert!(res.dev_compounded_return_pct.abs() < 1e-12);
            assert!(res.dev_max_drawdown_pct.abs() < 1e-12);
        }

        // Duplicate metrics timestamp with identical coin OI but conflicting USD OI value must drop!
        let metrics_csv = b"create_time,symbol,sum_open_interest,sum_open_interest_value\n\
2026-11-30 00:10:00,SOLUSDT,7500000.0,100500.0\n\
2026-11-30 00:10:00,SOLUSDT,7500000.0,102000.0\n";
        let rows = parse_metrics_5m_csv(metrics_csv, "SOLUSDT").unwrap();
        assert!(rows.is_empty());
    }
}
