use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

use hft_model_runtime::valid_sha256;
use serde::{Deserialize, Serialize};

use crate::rolling_quantile::ROLLING_WINDOW;
use crate::GbdtWickError;

pub const STATE_SCHEMA_VERSION_V1: &str = "monday.strategy_b_v2_state.v1";
const MS_PER_DAY: i64 = 86_400_000;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StrategyBV2PersistedState {
    pub schema_version: String,
    pub model_sha256: String,
    pub rolling_q50: Vec<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rolling_q50_120: Option<Vec<f64>>,
    pub cb_blocked_until_ms: i64,
    pub emergency_max_dd_halted: bool,
    pub daily_kill_halted: bool,
    pub day_utc: String,
    pub day_start_usd: f64,
    pub peak_usd: f64,
    #[serde(default)]
    pub equity_usd: Option<f64>,
}

impl StrategyBV2PersistedState {
    pub fn initial(
        model_sha256: impl Into<String>,
        seed_scores: &[f64],
        now_ms: i64,
        initial_equity_usd: f64,
    ) -> Result<Self, GbdtWickError> {
        Self::initial_with_secondary(model_sha256, seed_scores, None, now_ms, initial_equity_usd)
    }

    pub fn initial_with_secondary(
        model_sha256: impl Into<String>,
        seed_scores: &[f64],
        seed_scores_120: Option<&[f64]>,
        now_ms: i64,
        initial_equity_usd: f64,
    ) -> Result<Self, GbdtWickError> {
        let start = seed_scores.len().saturating_sub(ROLLING_WINDOW);
        let rolling_q50_120 = seed_scores_120.map(|scores| {
            let s120 = scores.len().saturating_sub(ROLLING_WINDOW);
            scores[s120..].to_vec()
        });
        let state = Self {
            schema_version: STATE_SCHEMA_VERSION_V1.to_string(),
            model_sha256: model_sha256.into(),
            rolling_q50: seed_scores[start..].to_vec(),
            rolling_q50_120,
            cb_blocked_until_ms: 0,
            emergency_max_dd_halted: false,
            daily_kill_halted: false,
            day_utc: utc_day_string(now_ms),
            day_start_usd: initial_equity_usd,
            peak_usd: initial_equity_usd,
            equity_usd: Some(initial_equity_usd),
        };
        state.validate()?;
        Ok(state)
    }

    pub fn validate(&self) -> Result<(), GbdtWickError> {
        if self.schema_version != STATE_SCHEMA_VERSION_V1 {
            return Err(GbdtWickError::InvalidState(format!(
                "unsupported schema_version '{}', expected '{STATE_SCHEMA_VERSION_V1}'",
                self.schema_version
            )));
        }
        if !valid_sha256(&self.model_sha256) {
            return Err(GbdtWickError::InvalidState(format!(
                "invalid model_sha256 '{}'",
                self.model_sha256
            )));
        }
        if self.rolling_q50.len() > ROLLING_WINDOW {
            return Err(GbdtWickError::InvalidState(format!(
                "rolling_q50 length {} exceeds {ROLLING_WINDOW}",
                self.rolling_q50.len()
            )));
        }
        for (idx, &val) in self.rolling_q50.iter().enumerate() {
            if !val.is_finite() || !(0.0..=1.0).contains(&val) {
                return Err(GbdtWickError::InvalidState(format!(
                    "rolling_q50[{idx}]={val} must be finite within [0.0, 1.0]"
                )));
            }
        }
        if let Some(q120) = &self.rolling_q50_120 {
            if q120.len() > ROLLING_WINDOW {
                return Err(GbdtWickError::InvalidState(format!(
                    "rolling_q50_120 length {} exceeds {ROLLING_WINDOW}",
                    q120.len()
                )));
            }
            for (idx, &val) in q120.iter().enumerate() {
                if !val.is_finite() || !(0.0..=1.0).contains(&val) {
                    return Err(GbdtWickError::InvalidState(format!(
                        "rolling_q50_120[{idx}]={val} must be finite within [0.0, 1.0]"
                    )));
                }
            }
        }
        if !is_valid_day_utc(&self.day_utc) {
            return Err(GbdtWickError::InvalidState(format!(
                "invalid day_utc '{}', expected YYYY-MM-DD",
                self.day_utc
            )));
        }
        if !self.day_start_usd.is_finite() || self.day_start_usd <= 0.0 {
            return Err(GbdtWickError::InvalidState(format!(
                "day_start_usd={} must be finite and > 0",
                self.day_start_usd
            )));
        }
        if !self.peak_usd.is_finite() || self.peak_usd <= 0.0 {
            return Err(GbdtWickError::InvalidState(format!(
                "peak_usd={} must be finite and > 0",
                self.peak_usd
            )));
        }
        if let Some(equity_usd) = self.equity_usd {
            if !equity_usd.is_finite() || equity_usd <= 0.0 {
                return Err(GbdtWickError::InvalidState(format!(
                    "equity_usd={equity_usd} must be finite and > 0"
                )));
            }
        }
        Ok(())
    }

    pub fn reconcile_on_load(
        &mut self,
        expected_model_sha256: &str,
        seed_scores: &[f64],
        now_ms: i64,
        current_equity_usd: f64,
    ) -> Result<(), GbdtWickError> {
        self.reconcile_on_load_with_secondary(
            expected_model_sha256,
            seed_scores,
            None,
            now_ms,
            current_equity_usd,
        )
    }

    pub fn reconcile_on_load_with_secondary(
        &mut self,
        expected_model_sha256: &str,
        seed_scores: &[f64],
        seed_scores_120: Option<&[f64]>,
        now_ms: i64,
        current_equity_usd: f64,
    ) -> Result<(), GbdtWickError> {
        if !valid_sha256(expected_model_sha256) {
            return Err(GbdtWickError::InvalidState(format!(
                "invalid expected_model_sha256 '{expected_model_sha256}'"
            )));
        }
        if !current_equity_usd.is_finite() || current_equity_usd <= 0.0 {
            return Err(GbdtWickError::InvalidState(format!(
                "current_equity_usd={current_equity_usd} must be finite and > 0"
            )));
        }

        let seed_tail_120 = |scores: &[f64]| {
            let start = scores.len().saturating_sub(ROLLING_WINDOW);
            scores[start..].to_vec()
        };

        if self.model_sha256 != expected_model_sha256 {
            let start = seed_scores.len().saturating_sub(ROLLING_WINDOW);
            self.model_sha256 = expected_model_sha256.to_string();
            self.rolling_q50 = seed_scores[start..].to_vec();
            self.rolling_q50_120 = seed_scores_120.map(seed_tail_120);
        } else {
            match seed_scores_120 {
                Some(seeds) => {
                    if self.rolling_q50_120.is_none() {
                        // Legacy single-depth v1 state upgraded to dual-depth: seed 120bp cleanly
                        // without disturbing persisted 200bp scores or risk latches.
                        self.rolling_q50_120 = Some(seed_tail_120(seeds));
                    }
                }
                None => {
                    self.rolling_q50_120 = None;
                }
            }
        }

        let cur_day = utc_day_string(now_ms);
        if cur_day > self.day_utc {
            self.day_utc = cur_day;
            self.day_start_usd = current_equity_usd;
            self.daily_kill_halted = false;
        }
        self.equity_usd = Some(current_equity_usd);
        self.peak_usd = self.peak_usd.max(current_equity_usd);
        // emergency_max_dd_halted is intentionally sticky and NEVER auto-cleared.
        self.validate()
    }

    pub fn load_from_path(path: &Path) -> Result<Option<Self>, GbdtWickError> {
        let raw = match fs::read_to_string(path) {
            Ok(raw) => raw,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => {
                return Err(GbdtWickError::StateIo(format!(
                    "failed to read state file {}: {err}",
                    path.display()
                )));
            }
        };
        let state: Self = serde_json::from_str(&raw).map_err(|err| {
            GbdtWickError::InvalidState(format!(
                "failed to parse state file {}: {err}",
                path.display()
            ))
        })?;
        state.validate()?;
        Ok(Some(state))
    }

    pub fn save_atomic(&self, path: &Path) -> Result<(), GbdtWickError> {
        Self::publish(path, &self.checkpoint_bytes()?, true)
    }

    pub(crate) fn checkpoint_bytes(&self) -> Result<Vec<u8>, GbdtWickError> {
        self.validate()?;
        let mut bytes = serde_json::to_vec_pretty(self)
            .map_err(|err| GbdtWickError::InvalidState(format!("serialize state: {err}")))?;
        bytes.push(b'\n');
        Ok(bytes)
    }

    // Only the checkpoint store may omit the second file sync. Its checksummed
    // recovery file is already durable and survives until the canonical sync.
    pub(crate) fn publish(path: &Path, bytes: &[u8], sync_file: bool) -> Result<(), GbdtWickError> {
        let parent = path.parent().ok_or_else(|| {
            GbdtWickError::StateIo(format!("state path {} has no parent dir", path.display()))
        })?;
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|err| {
                GbdtWickError::StateIo(format!(
                    "failed to create state dir {}: {err}",
                    parent.display()
                ))
            })?;
        }

        let file_name = path.file_name().and_then(|s| s.to_str()).ok_or_else(|| {
            GbdtWickError::StateIo(format!("invalid state file name {}", path.display()))
        })?;
        let tmp_path = parent.join(format!(".{file_name}.tmp.{}", std::process::id()));

        let mut opts = OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }

        let mut file = opts.open(&tmp_path).map_err(|err| {
            GbdtWickError::StateIo(format!(
                "failed to create temp state file {}: {err}",
                tmp_path.display()
            ))
        })?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))
                .map_err(|err| {
                    GbdtWickError::StateIo(format!(
                        "failed to set 0600 permissions on {}: {err}",
                        tmp_path.display()
                    ))
                })?;
        }

        file.write_all(bytes)
            .and_then(|()| if sync_file { file.sync_all() } else { Ok(()) })
            .map_err(|err| {
                GbdtWickError::StateIo(format!(
                    "failed to write/fsync temp state file {}: {err}",
                    tmp_path.display()
                ))
            })?;
        drop(file);

        fs::rename(&tmp_path, path).map_err(|err| {
            let _ = fs::remove_file(&tmp_path);
            GbdtWickError::StateIo(format!(
                "failed to atomically rename {} -> {}: {err}",
                tmp_path.display(),
                path.display()
            ))
        })?;
        Ok(())
    }
}

#[inline]
pub fn utc_day_index(timestamp_ms: i64) -> i64 {
    timestamp_ms.div_euclid(MS_PER_DAY)
}

pub fn utc_day_index_from_str(day_utc: &str) -> Option<i64> {
    if !is_valid_day_utc(day_utc) {
        return None;
    }
    let y: i64 = day_utc[0..4].parse().ok()?;
    let m: i64 = day_utc[5..7].parse().ok()?;
    let d: i64 = day_utc[8..10].parse().ok()?;
    // Inverse Howard Hinnant civil-from-days algorithm (exact inverse of utc_day_string).
    let y_adj = if m <= 2 { y - 1 } else { y };
    let era = y_adj.div_euclid(400);
    let yoe = (y_adj - era * 400) as u64;
    let mp = if m > 2 { m - 3 } else { m + 9 } as u64;
    let doy = (153 * mp + 2) / 5 + (d as u64) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + (doe as i64) - 719_468)
}

pub fn utc_day_string(timestamp_ms: i64) -> String {
    let days = utc_day_index(timestamp_ms);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let mut y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    if m <= 2 {
        y += 1;
    }
    format!("{y:04}-{m:02}-{d:02}")
}

fn is_valid_day_utc(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 10
        && b[4] == b'-'
        && b[7] == b'-'
        && b[0..4].iter().all(u8::is_ascii_digit)
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[8..10].iter().all(u8::is_ascii_digit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utc_day_string_exact_dates() {
        assert_eq!(utc_day_string(0), "1970-01-01");
        // 2000-02-29T00:00:00Z = 11016 days * 86400_000
        assert_eq!(utc_day_string(11_016 * MS_PER_DAY), "2000-02-29");
        // 2025-12-08T00:00:00Z = 1765152000000
        assert_eq!(utc_day_string(1_765_152_000_000), "2025-12-08");
        assert_eq!(
            utc_day_string(1_765_152_000_000 + MS_PER_DAY - 1),
            "2025-12-08"
        );
        assert_eq!(utc_day_string(1_765_152_000_000 + MS_PER_DAY), "2025-12-09");
        for days in [0_i64, 1, 365, 11_016, 11_017, 20_430, 20_431, 40_000] {
            let s = utc_day_string(days * MS_PER_DAY);
            assert_eq!(utc_day_index_from_str(&s), Some(days), "roundtrip {s}");
        }
    }

    #[test]
    fn reconcile_preserves_emergency_halt_resets_q50_only_on_sha_change_and_clears_daily_kill_on_rollover(
    ) {
        let sha_a = "a".repeat(64);
        let sha_b = "b".repeat(64);
        let day1_ms = 1_765_152_000_000;
        let day2_ms = day1_ms + MS_PER_DAY;

        let mut st = StrategyBV2PersistedState::initial(&sha_a, &[0.5, 0.6], day1_ms, 1000.0)
            .expect("initial");
        st.rolling_q50 = vec![0.71, 0.72, 0.73];
        st.cb_blocked_until_ms = day1_ms + 3_600_000;
        st.daily_kill_halted = true;
        st.emergency_max_dd_halted = true;

        // Same model, same UTC day: everything preserved.
        st.reconcile_on_load(&sha_a, &[0.4], day1_ms + 10_000, 950.0)
            .expect("reconcile same day");
        assert_eq!(st.rolling_q50, vec![0.71, 0.72, 0.73]);
        assert!(st.daily_kill_halted);
        assert!(st.emergency_max_dd_halted);
        assert_eq!(st.cb_blocked_until_ms, day1_ms + 3_600_000);

        // Next UTC day, same model: daily_kill clears, emergency_max_dd stays sticky, q50 kept.
        st.reconcile_on_load(&sha_a, &[0.4], day2_ms + 1_000, 950.0)
            .expect("reconcile next day");
        assert_eq!(st.rolling_q50, vec![0.71, 0.72, 0.73]);
        assert!(!st.daily_kill_halted);
        assert!(st.emergency_max_dd_halted);
        assert_eq!(st.day_utc, "2025-12-09");
        assert!((st.day_start_usd - 950.0).abs() < 1e-12);

        // Different model SHA: rolling_q50 resets to seed, emergency_max_dd still sticky.
        st.reconcile_on_load(&sha_b, &[0.41, 0.42], day2_ms + 2_000, 950.0)
            .expect("reconcile new model");
        assert_eq!(st.model_sha256, sha_b);
        assert_eq!(st.rolling_q50, vec![0.41, 0.42]);
        assert!(st.emergency_max_dd_halted);
    }

    #[test]
    fn atomic_save_and_load_roundtrip_with_0600_permissions() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("strategy_b_v2_state.json");

        let st = StrategyBV2PersistedState::initial(
            "c".repeat(64),
            &[0.55, 0.65],
            1_765_152_000_000,
            1000.0,
        )
        .expect("initial");
        st.save_atomic(&path).expect("save_atomic");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).expect("meta").permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let loaded = StrategyBV2PersistedState::load_from_path(&path)
            .expect("load")
            .expect("some");
        assert_eq!(loaded, st);
    }

    #[test]
    fn forward_only_utc_rollover_never_clears_daily_kill_on_backward_timestamp() {
        let sha_a = "a".repeat(64);
        let day1_ms = 1_765_152_000_000; // 2025-12-08
        let prev_day_ms = day1_ms - MS_PER_DAY; // 2025-12-07
        let next_day_ms = day1_ms + MS_PER_DAY; // 2025-12-09

        let mut st = StrategyBV2PersistedState::initial(&sha_a, &[0.5, 0.6], day1_ms, 1000.0)
            .expect("initial");
        st.daily_kill_halted = true;
        st.emergency_max_dd_halted = true;
        st.day_start_usd = 1000.0;
        st.equity_usd = Some(940.0);

        // Epoch 0 (1970-01-01) must NEVER clear daily_kill_halted or overwrite day_utc.
        st.reconcile_on_load(&sha_a, &[0.5], 0, 940.0)
            .expect("reconcile epoch 0");
        assert_eq!(st.day_utc, "2025-12-08");
        assert!(st.daily_kill_halted);
        assert!(st.emergency_max_dd_halted);
        assert!((st.day_start_usd - 1000.0).abs() < 1e-12);

        // Yesterday (2025-12-07) must NEVER clear daily_kill_halted or overwrite day_utc.
        st.reconcile_on_load(&sha_a, &[0.5], prev_day_ms, 940.0)
            .expect("reconcile yesterday");
        assert_eq!(st.day_utc, "2025-12-08");
        assert!(st.daily_kill_halted);
        assert!(st.emergency_max_dd_halted);
        assert!((st.day_start_usd - 1000.0).abs() < 1e-12);

        // Next UTC day (2025-12-09) DOES clear daily_kill_halted while keeping emergency_max_dd sticky.
        st.reconcile_on_load(&sha_a, &[0.5], next_day_ms, 940.0)
            .expect("reconcile next day");
        assert_eq!(st.day_utc, "2025-12-09");
        assert!(!st.daily_kill_halted);
        assert!(st.emergency_max_dd_halted);
        assert!((st.day_start_usd - 940.0).abs() < 1e-12);
    }

    #[test]
    fn legacy_state_json_without_equity_usd_deserializes_with_none() {
        let sha_a = "e".repeat(64);
        let raw = format!(
            r#"{{
                "schema_version": "{STATE_SCHEMA_VERSION_V1}",
                "model_sha256": "{sha_a}",
                "rolling_q50": [0.55, 0.65],
                "cb_blocked_until_ms": 0,
                "emergency_max_dd_halted": false,
                "daily_kill_halted": false,
                "day_utc": "2025-12-08",
                "day_start_usd": 1000.0,
                "peak_usd": 1050.0
            }}"#
        );
        let parsed: StrategyBV2PersistedState = serde_json::from_str(&raw).expect("parse legacy");
        assert_eq!(parsed.equity_usd, None);
        assert!(parsed.validate().is_ok());
    }
}
