use hft_model_runtime::gbdt::{EnsembleScoreV1, LightGbmEnsembleV1, PreparedLightGbmEnsemble};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::sync::Arc;
use strategy_gbdt_wick::config::{
    DualDepthRoutingPolicy, RegimeSizingPolicy, ESTABLISHED_ALL_36, EXPECTED_SYMBOL_COUNT,
    FEATURE_COUNT, FROZEN_DEPTH_BPS, FROZEN_GRACE_WINDOW_MS, SECONDARY_DEPTH_BPS_120,
};
use strategy_gbdt_wick::features::{
    compute_features_breaker_and_regime, update_compacted_features_for_depth,
    CircuitBreakerSnapshot, MarketRegimeSnapshot as WickRegimeSnapshot,
    MarketSyncRegime as WickSyncRegime, FEATURE_NAMES,
};
use strategy_gbdt_wick::ring_buffer::{MultiSymbolBarRing, OhlcvBar, MINUTE_MS};
use strategy_gbdt_wick::rolling_quantile::RollingQuantileGate;

use crate::spec::DeepWickSpec;
use crate::storage::safe_read_text;
use crate::strategy::{Bar1m, MarketRegimeSnapshot, MarketSyncRegime, MAX_BAR_CLOSE_AGE_MS};
use crate::{round_n, DeepWickError, DwResult};

const ALL_36_INDICES: [usize; EXPECTED_SYMBOL_COUNT] = [
    0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25,
    26, 27, 28, 29, 30, 31, 32, 33, 34, 35,
];

pub fn load_verified_strategy_b_v2_model(
    path: &Path,
    expected_sha256: &str,
) -> DwResult<Arc<PreparedLightGbmEnsemble>> {
    let raw = safe_read_text(path)?;
    let ensemble =
        LightGbmEnsembleV1::from_strategy_b_model_json_dual_depth(&raw).map_err(|err| {
            DeepWickError::Envelope(format!("parse Strategy B v2 model failed: {err}"))
        })?;
    if ensemble.model_sha256 != expected_sha256 {
        return Err(DeepWickError::Envelope(format!(
            "GBDT model SHA-256 mismatch: got {}, expected {expected_sha256}",
            ensemble.model_sha256
        )));
    }
    let expected_names: Vec<String> = FEATURE_NAMES.iter().map(|s| (*s).to_string()).collect();
    if ensemble.feature_names != expected_names {
        return Err(DeepWickError::Envelope(format!(
            "GBDT model feature_names mismatch (got {} features, expected {FEATURE_COUNT})",
            ensemble.feature_names.len()
        )));
    }
    let prepared = ensemble.prepare().map_err(|err| {
        DeepWickError::Envelope(format!("prepare Strategy B v2 model failed: {err}"))
    })?;
    Ok(Arc::new(prepared))
}

#[inline]
fn map_wick_regime(r: WickSyncRegime) -> MarketSyncRegime {
    match r {
        WickSyncRegime::Isolated => MarketSyncRegime::Isolated,
        WickSyncRegime::PartialSync => MarketSyncRegime::PartialSync,
        WickSyncRegime::BroadSync => MarketSyncRegime::BroadSync,
    }
}

#[derive(Debug, Clone)]
struct GbdtMinuteCache {
    bar_close_ms: i64,
    scores_200: [f64; EXPECTED_SYMBOL_COUNT],
    scores_120: [f64; EXPECTED_SYMBOL_COUNT],
    cb: CircuitBreakerSnapshot,
    regime: WickRegimeSnapshot,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GbdtEntryDecision {
    pub depth_bps: f64,
    pub tp_bps: f64,
    pub score: f64,
    pub threshold: f64,
    pub regime: MarketSyncRegime,
    pub slot_mult: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GbdtRuntimeSnapshot {
    pub model_id: String,
    pub model_sha256: String,
    pub ring_ready: bool,
    pub ring_min_bars: usize,
    pub last_scored_bar_close_ms: Option<i64>,
    pub q50_threshold_200: f64,
    pub q50_threshold_120: f64,
    pub rolling_samples_200: usize,
    pub rolling_samples_120: usize,
    pub secondary_120_allowed_now: bool,
    pub cb_triggered: bool,
}

pub struct GbdtLiveRuntime {
    ensemble: Arc<PreparedLightGbmEnsemble>,
    ring: MultiSymbolBarRing,
    sym_to_idx: BTreeMap<String, usize>,
    gate_200: RollingQuantileGate,
    gate_120: RollingQuantileGate,
    dual_depth_policy: DualDepthRoutingPolicy,
    regime_sizing_policy: RegimeSizingPolicy,
    cache: Option<GbdtMinuteCache>,
}

impl GbdtLiveRuntime {
    pub fn new(
        spec: DeepWickSpec,
        ensemble: Arc<PreparedLightGbmEnsemble>,
        persisted_scores_200: &[f64],
        persisted_scores_120: &[f64],
    ) -> DwResult<Self> {
        let symbols: Vec<String> = ESTABLISHED_ALL_36
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        let sym_to_idx: BTreeMap<String, usize> = symbols
            .iter()
            .enumerate()
            .map(|(idx, s)| (s.clone(), idx))
            .collect();
        let ring = MultiSymbolBarRing::new(symbols, FROZEN_GRACE_WINDOW_MS).map_err(|err| {
            DeepWickError::Runtime(format!("init GBDT MultiSymbolBarRing failed: {err}"))
        })?;

        let seeds_200 = if persisted_scores_200.is_empty() {
            ensemble.rolling_seed_scores()
        } else {
            persisted_scores_200
        };
        let default_seeds_120 = ensemble.rolling_seed_scores_120().ok_or_else(|| {
            DeepWickError::Envelope(
                "Strategy B v2 model missing bps_120__long_only rolling_seed_scores".to_string(),
            )
        })?;
        let seeds_120 = if persisted_scores_120.is_empty() {
            default_seeds_120
        } else {
            persisted_scores_120
        };

        let gate_200 = RollingQuantileGate::new(seeds_200).map_err(|err| {
            DeepWickError::Runtime(format!("init 200bp RollingQuantileGate failed: {err}"))
        })?;
        let gate_120 = RollingQuantileGate::new(seeds_120).map_err(|err| {
            DeepWickError::Runtime(format!("init 120bp RollingQuantileGate failed: {err}"))
        })?;

        let allow_iso = spec.secondary_allow_isolated.unwrap_or(false);
        let allow_part = spec.secondary_allow_partial_sync.unwrap_or(false);
        let dual_depth_policy = DualDepthRoutingPolicy {
            secondary_depth_bps: spec.secondary_depth_bps.unwrap_or(SECONDARY_DEPTH_BPS_120),
            allow_secondary_in_isolated: allow_iso,
            allow_secondary_in_partial_sync: allow_part,
            allow_secondary_in_broad_sync: true,
        };
        dual_depth_policy.validate().map_err(|err| {
            DeepWickError::Envelope(format!("invalid dual_depth_routing policy: {err}"))
        })?;

        let regime_sizing_policy = RegimeSizingPolicy::p2_soft();
        regime_sizing_policy.validate().map_err(|err| {
            DeepWickError::Envelope(format!("invalid regime_sizing policy: {err}"))
        })?;

        Ok(Self {
            ensemble,
            ring,
            sym_to_idx,
            gate_200,
            gate_120,
            dual_depth_policy,
            regime_sizing_policy,
            cache: None,
        })
    }

    pub fn ensemble(&self) -> &PreparedLightGbmEnsemble {
        &self.ensemble
    }

    pub fn gate_200_scores(&self) -> Vec<f64> {
        self.gate_200.as_vec()
    }

    pub fn gate_120_scores(&self) -> Vec<f64> {
        self.gate_120.as_vec()
    }

    pub fn rebuild_from_bars(
        &mut self,
        bars_by_sym: &BTreeMap<String, VecDeque<Bar1m>>,
    ) -> DwResult<Option<i64>> {
        let symbols: Vec<String> = ESTABLISHED_ALL_36
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        let mut ring = MultiSymbolBarRing::new(symbols, FROZEN_GRACE_WINDOW_MS).map_err(|err| {
            DeepWickError::Runtime(format!("rebuild GBDT MultiSymbolBarRing failed: {err}"))
        })?;

        let mut latest_btc_open_ms: Option<i64> = None;
        for (sym, &sym_idx) in &self.sym_to_idx {
            let Some(deque) = bars_by_sym.get(sym) else {
                continue;
            };
            for bar in deque {
                if bar.ts_ms.rem_euclid(MINUTE_MS) != 0 {
                    continue;
                }
                if sym == "BTCUSDT" {
                    latest_btc_open_ms =
                        Some(latest_btc_open_ms.map_or(bar.ts_ms, |prev| prev.max(bar.ts_ms)));
                }
                let ohlcv = to_ohlcv(*bar);
                ring.buffer_warmup_bar(sym_idx, ohlcv).map_err(|err| {
                    DeepWickError::Runtime(format!("buffer warmup bar for {sym} failed: {err}"))
                })?;
            }
        }
        let Some(aligned_last_open_ms) = latest_btc_open_ms else {
            self.ring = ring;
            self.cache = None;
            return Ok(None);
        };
        ring.finalize_warmup(aligned_last_open_ms).map_err(|err| {
            DeepWickError::Runtime(format!("finalize GBDT ring warmup failed: {err}"))
        })?;
        self.ring = ring;
        let close_ms = aligned_last_open_ms + MINUTE_MS;
        if self.ring.is_ready() {
            self.recompute_cache(close_ms)?;
            Ok(Some(close_ms))
        } else {
            self.cache = None;
            Ok(None)
        }
    }

    pub fn on_live_bar(&mut self, sym: &str, bar: Bar1m) -> DwResult<Option<i64>> {
        let Some(&sym_idx) = self.sym_to_idx.get(sym) else {
            return Ok(None);
        };
        if bar.ts_ms.rem_euclid(MINUTE_MS) != 0 {
            return Ok(None);
        }
        let committed = self
            .ring
            .push_live_bar(sym_idx, to_ohlcv(bar))
            .map_err(|err| DeepWickError::Runtime(format!("push_live_bar({sym}) failed: {err}")))?;
        if let Some(close_ms) = committed {
            if self.ring.is_ready() {
                self.recompute_cache(close_ms)?;
            }
        }
        Ok(committed)
    }

    pub fn flush_grace(&mut self, now_ms: i64) -> DwResult<Option<i64>> {
        let flushed = self.ring.flush_if_grace_elapsed(now_ms);
        if let Some(close_ms) = flushed {
            if self.ring.is_ready() {
                self.recompute_cache(close_ms)?;
            }
        }
        Ok(flushed)
    }

    fn recompute_cache(&mut self, bar_close_ms: i64) -> DwResult<()> {
        let Some((mut feat_rows, cb, regime)) =
            compute_features_breaker_and_regime(&self.ring, FROZEN_DEPTH_BPS, bar_close_ms)
        else {
            self.cache = None;
            return Ok(());
        };
        let mut out_200 = [EnsembleScoreV1 {
            clf_std_prob: 0.0,
            clf_et_prob: 0.0,
            reg_huber_raw: 0.0,
            reg_huber_mapped: 0.0,
            ensemble_score: 0.0,
        }; EXPECTED_SYMBOL_COUNT];
        self.ensemble
            .predict_batch_sanitized_into(&feat_rows, &mut out_200)
            .map_err(|err| DeepWickError::Runtime(format!("GBDT 200bp batch inference: {err}")))?;

        update_compacted_features_for_depth(
            &mut feat_rows,
            &ALL_36_INDICES,
            &self.ring,
            SECONDARY_DEPTH_BPS_120,
        );
        let mut out_120 = [EnsembleScoreV1 {
            clf_std_prob: 0.0,
            clf_et_prob: 0.0,
            reg_huber_raw: 0.0,
            reg_huber_mapped: 0.0,
            ensemble_score: 0.0,
        }; EXPECTED_SYMBOL_COUNT];
        self.ensemble
            .predict_batch_sanitized_into(&feat_rows, &mut out_120)
            .map_err(|err| DeepWickError::Runtime(format!("GBDT 120bp batch inference: {err}")))?;

        let scores_200 = std::array::from_fn(|i| out_200[i].ensemble_score);
        let scores_120 = std::array::from_fn(|i| out_120[i].ensemble_score);
        self.cache = Some(GbdtMinuteCache {
            bar_close_ms,
            scores_200,
            scores_120,
            cb,
            regime,
        });
        Ok(())
    }

    pub fn is_ready_fresh(&self, now_ms: Option<i64>) -> bool {
        if !self.ring.is_ready() {
            return false;
        }
        let Some(cache) = &self.cache else {
            return false;
        };
        if let Some(now) = now_ms {
            if cache.bar_close_ms > now + 5_000 {
                return false;
            }
            if (now - cache.bar_close_ms) > MAX_BAR_CLOSE_AGE_MS {
                return false;
            }
        }
        true
    }

    pub fn cb_triggered(&self) -> bool {
        self.cache.as_ref().is_none_or(|c| c.cb.triggered)
    }

    pub fn market_regime_snapshot(&self) -> Option<MarketRegimeSnapshot> {
        let cache = self.cache.as_ref()?;
        let regime = map_wick_regime(cache.regime.regime);
        Some(MarketRegimeSnapshot {
            regime,
            slot_mult: self
                .regime_sizing_policy
                .multiplier_for(cache.regime.regime),
            btc_r60m_bps: round_n(cache.regime.btc_r60m, 2),
            cs_med_r60m_bps: round_n(cache.regime.cs_med_r60m, 2),
            cs_frac_down_60m_50bp: round_n(cache.regime.cs_frac_down_60m_50bp, 4),
            cs_n_down_60m_100bp: cache.regime.cs_n_down_60m_100bp,
            ready_symbols: EXPECTED_SYMBOL_COUNT,
        })
    }

    pub fn evaluate_signal(
        &self,
        sym: &str,
        drop_bps: f64,
        primary_trigger_bps: f64,
        secondary_trigger_bps: f64,
        now_ms: i64,
    ) -> Option<GbdtEntryDecision> {
        if !self.is_ready_fresh(Some(now_ms)) {
            return None;
        }
        let cache = self.cache.as_ref()?;
        // Hard systemic CB conditions (BTC flash-crash or cross-sectional waterfall) always block;
        // wick-count CB is enforced with multi-symbol breadth + per-symbol noise guard in DeepWickEngine.
        let hard_systemic_cb = !cache.cb.btc_r15m.is_finite()
            || cache.cb.btc_r15m <= -150.0
            || !cache.cb.btc_r60m.is_finite()
            || cache.cb.btc_r60m <= -250.0
            || (cache.cb.cs_frac_down_15m >= 0.90 && cache.cb.cs_med_r15m <= -80.0);
        if hard_systemic_cb {
            return None;
        }
        let &sym_idx = self.sym_to_idx.get(sym)?;
        let regime = map_wick_regime(cache.regime.regime);
        let slot_mult = self
            .regime_sizing_policy
            .multiplier_for(cache.regime.regime);

        // Priority 1: Primary 200bp sleeve (highest edge).
        let q50_200 = self.gate_200.threshold();
        let score_200 = cache.scores_200[sym_idx];
        let qualifies_200 = score_200 >= q50_200;
        if qualifies_200 && drop_bps >= primary_trigger_bps {
            return Some(GbdtEntryDecision {
                depth_bps: FROZEN_DEPTH_BPS,
                tp_bps: FROZEN_DEPTH_BPS,
                score: score_200,
                threshold: q50_200,
                regime,
                slot_mult,
            });
        }

        // Anti-starvation reserve: because price crosses -70bp before -105bp, do NOT let the
        // shallow 120bp sleeve steal the slot when the symbol already qualifies for 200bp in
        // BroadSync or when the GBDT ensemble explicitly scores 200bp >= 120bp.
        let q50_120 = self.gate_120.threshold();
        let score_120 = cache.scores_120[sym_idx];
        let reserve_for_primary_200 =
            qualifies_200 && (regime == MarketSyncRegime::BroadSync || score_200 >= score_120);

        // Priority 2: Secondary 120bp sleeve (governed by P2/P6 routing policy).
        if !reserve_for_primary_200
            && self.dual_depth_policy.allows_secondary(cache.regime.regime)
            && drop_bps >= secondary_trigger_bps
            && score_120 >= q50_120
        {
            return Some(GbdtEntryDecision {
                depth_bps: SECONDARY_DEPTH_BPS_120,
                tp_bps: SECONDARY_DEPTH_BPS_120,
                score: score_120,
                threshold: q50_120,
                regime,
                slot_mult,
            });
        }
        None
    }

    pub fn record_entry_fill(&mut self, depth_bps: f64, score: f64) -> DwResult<()> {
        if !(score.is_finite() && (0.0..=1.0).contains(&score)) {
            return Ok(());
        }
        if (depth_bps - SECONDARY_DEPTH_BPS_120).abs() <= 1.0 {
            self.gate_120.record_entry_fill(score).map_err(|err| {
                DeepWickError::Runtime(format!("record 120bp fill score failed: {err}"))
            })?;
        } else {
            self.gate_200.record_entry_fill(score).map_err(|err| {
                DeepWickError::Runtime(format!("record 200bp fill score failed: {err}"))
            })?;
        }
        Ok(())
    }

    pub fn status_snapshot(&self) -> GbdtRuntimeSnapshot {
        let secondary_allowed = self
            .cache
            .as_ref()
            .is_some_and(|c| self.dual_depth_policy.allows_secondary(c.regime.regime));
        GbdtRuntimeSnapshot {
            model_id: self.ensemble.model_id().to_string(),
            model_sha256: self.ensemble.model_sha256().to_string(),
            ring_ready: self.ring.is_ready(),
            ring_min_bars: self.ring.min_len(),
            last_scored_bar_close_ms: self.cache.as_ref().map(|c| c.bar_close_ms),
            q50_threshold_200: round_n(self.gate_200.threshold(), 6),
            q50_threshold_120: round_n(self.gate_120.threshold(), 6),
            rolling_samples_200: self.gate_200.len(),
            rolling_samples_120: self.gate_120.len(),
            secondary_120_allowed_now: secondary_allowed,
            cb_triggered: self.cb_triggered(),
        }
    }
}

#[inline]
fn to_ohlcv(bar: Bar1m) -> OhlcvBar {
    let turnover = if bar.turnover.is_finite() && bar.turnover >= 0.0 {
        bar.turnover
    } else {
        0.0
    };
    OhlcvBar {
        bar_open_ms: bar.ts_ms,
        open: bar.open,
        high: bar.high,
        low: bar.low,
        close: bar.close,
        turnover,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spec::{spec_for_profile, StrategyProfile};
    use hft_model_runtime::gbdt::LIGHTGBM_ENSEMBLE_SCHEMA_V1;
    use tempfile::tempdir;

    fn test_booster(
        objective: &str,
        split_feat: usize,
        threshold: f64,
        lo: f64,
        hi: f64,
    ) -> String {
        format!(
            "tree\nversion=v4\nnum_class=1\nnum_tree_per_iteration=1\nmax_feature_idx=50\nobjective={objective}\n\n\
             Tree=0\nnum_leaves=2\nnum_cat=0\nsplit_feature={split_feat}\nthreshold={threshold}\ndecision_type=2\n\
             left_child=-1\nright_child=-2\nleaf_value={lo} {hi}\nis_linear=0\nshrinkage=1\n\nend of trees\n"
        )
    }

    fn synthetic_dual_depth_ensemble_with_leaves(
        leaf_120_clf: f64,
        leaf_200_clf: f64,
        leaf_120_reg: f64,
        leaf_200_reg: f64,
    ) -> Arc<PreparedLightGbmEnsemble> {
        // Feature 50 is depth_bps: threshold=150 splits 120bp (left) vs 200bp (right).
        let ens = LightGbmEnsembleV1 {
            schema_version: LIGHTGBM_ENSEMBLE_SCHEMA_V1.to_string(),
            model_id: "synthetic_strategy_b_v2_test".to_string(),
            model_sha256: "b".repeat(64),
            feature_names: FEATURE_NAMES.iter().map(|s| (*s).to_string()).collect(),
            lgbm_clf_std_model: test_booster(
                "binary sigmoid:1",
                50,
                150.0,
                leaf_120_clf,
                leaf_200_clf,
            ),
            lgbm_clf_et_model: test_booster(
                "binary sigmoid:1",
                50,
                150.0,
                leaf_120_clf,
                leaf_200_clf,
            ),
            lgbm_reg_huber_model: test_booster("huber", 50, 150.0, leaf_120_reg, leaf_200_reg),
            rolling_seed_scores: vec![0.50; 25],
            rolling_seed_scores_120: Some(vec![0.50; 25]),
        };
        Arc::new(ens.prepare().expect("prepare synthetic ensemble"))
    }

    fn synthetic_dual_depth_ensemble() -> Arc<PreparedLightGbmEnsemble> {
        synthetic_dual_depth_ensemble_with_leaves(0.8, 1.2, 40.0, 80.0)
    }

    fn build_1450_bars(btc_end: f64, alt_end: f64) -> (BTreeMap<String, VecDeque<Bar1m>>, i64) {
        let base_ts = 1_766_000_040_000_i64;
        let n = 1_450_i64;
        let mut map = BTreeMap::new();
        for &sym in &ESTABLISHED_ALL_36 {
            let mut dq = VecDeque::with_capacity(n as usize);
            let is_btc = sym == "BTCUSDT";
            let start_px = if is_btc { 90_000.0 } else { 100.0 };
            let end_px = if is_btc { btc_end } else { alt_end };
            for i in 0..n {
                let frac = ((i - (n - 61)).clamp(0, 60) as f64) / 60.0;
                let px = start_px + (end_px - start_px) * frac;
                dq.push_back(Bar1m {
                    ts_ms: base_ts + i * MINUTE_MS,
                    open: px,
                    high: px * 1.0005,
                    low: px * 0.9995,
                    close: px,
                    volume: 100.0,
                    turnover: 10_000.0,
                });
            }
            map.insert(sym.to_string(), dq);
        }
        let now_ms = base_ts + n * MINUTE_MS + 5_000;
        (map, now_ms)
    }

    #[test]
    fn p2_vs_p6_dual_depth_routing_and_fill_only_rolling_quantile() {
        // Ensemble A: 200bp outscores 120bp -> 200bp MUST NOT be starved by 120bp at -80bp dip!
        let ens_200_fav = synthetic_dual_depth_ensemble();
        // Ensemble B: 120bp passes while 200bp fails q50 -> secondary 120bp activates per P2/P6 policy.
        let ens_120_only = synthetic_dual_depth_ensemble_with_leaves(1.2, -1.5, 80.0, -40.0);

        // Isolated regime: BTC +30bp, alts +20bp
        let (bars_iso, now_iso) = build_1450_bars(90_270.0, 100.20);
        let mut rt_p2_reserve = GbdtLiveRuntime::new(
            spec_for_profile(StrategyProfile::DeepWickGbdtV2P2100),
            ens_200_fav.clone(),
            &[],
            &[],
        )
        .unwrap();
        rt_p2_reserve.rebuild_from_bars(&bars_iso).unwrap();
        assert!(rt_p2_reserve.is_ready_fresh(Some(now_iso)));
        // When score_200 >= q50_200 and score_200 >= score_120, -80bp dip reserves slot for -200bp!
        assert!(rt_p2_reserve
            .evaluate_signal("SOLUSDT", 80.0, 105.0, 70.0, now_iso)
            .is_none());
        let d_p2_200 = rt_p2_reserve
            .evaluate_signal("SOLUSDT", 110.0, 105.0, 70.0, now_iso)
            .expect("200bp fires once drop reaches 105bp");
        assert!((d_p2_200.depth_bps - 200.0).abs() < 1e-9);

        // When only 120bp passes (or score_120 > score_200 outside BroadSync), P2 arms 120bp in Isolated (0.25x)
        let mut rt_p2 = GbdtLiveRuntime::new(
            spec_for_profile(StrategyProfile::DeepWickGbdtV2P2100),
            ens_120_only.clone(),
            &[],
            &[],
        )
        .unwrap();
        rt_p2.rebuild_from_bars(&bars_iso).unwrap();
        let d_p2 = rt_p2
            .evaluate_signal("SOLUSDT", 80.0, 105.0, 70.0, now_iso)
            .expect("P2 allows 120bp in Isolated when 200bp not reserved");
        assert!((d_p2.depth_bps - 120.0).abs() < 1e-9);
        assert_eq!(d_p2.regime, MarketSyncRegime::Isolated);
        assert!((d_p2.slot_mult - 0.25).abs() < 1e-9);

        // Under P6 in Isolated, -80bp dip (120bp sleeve) is BLOCKED, while -110bp dip (200bp sleeve) passes!
        let mut rt_p6 = GbdtLiveRuntime::new(
            spec_for_profile(StrategyProfile::DeepWickGbdtV2P6100),
            ens_200_fav.clone(),
            &[],
            &[],
        )
        .unwrap();
        rt_p6.rebuild_from_bars(&bars_iso).unwrap();
        assert!(rt_p6
            .evaluate_signal("SOLUSDT", 80.0, 105.0, 70.0, now_iso)
            .is_none());
        let d_p6_200 = rt_p6
            .evaluate_signal("SOLUSDT", 110.0, 105.0, 70.0, now_iso)
            .expect("P6 allows 200bp in Isolated");
        assert!((d_p6_200.depth_bps - 200.0).abs() < 1e-9);

        // In BroadSync (BTC -90bp, alts -85bp), P6 unlocks 120bp ONLY when 200bp does not qualify!
        let (bars_broad, now_broad) = build_1450_bars(89_190.0, 99.15);
        rt_p6.rebuild_from_bars(&bars_broad).unwrap();
        assert!(rt_p6
            .evaluate_signal("SOLUSDT", 80.0, 105.0, 70.0, now_broad)
            .is_none());
        let mut rt_p6_120 = GbdtLiveRuntime::new(
            spec_for_profile(StrategyProfile::DeepWickGbdtV2P6100),
            ens_120_only,
            &[],
            &[],
        )
        .unwrap();
        rt_p6_120.rebuild_from_bars(&bars_broad).unwrap();
        let d_p6_120 = rt_p6_120
            .evaluate_signal("SOLUSDT", 80.0, 105.0, 70.0, now_broad)
            .expect("P6 unlocks 120bp in BroadSync when 200bp fails");
        assert!((d_p6_120.depth_bps - 120.0).abs() < 1e-9);
        assert_eq!(d_p6_120.regime, MarketSyncRegime::BroadSync);
        assert!((d_p6_120.slot_mult - 1.00).abs() < 1e-9);

        // Rolling quantile updates ONLY the filled depth sleeve.
        let before_200 = rt_p6_120.status_snapshot().rolling_samples_200;
        let before_120 = rt_p6_120.status_snapshot().rolling_samples_120;
        rt_p6_120.record_entry_fill(120.0, 0.72).unwrap();
        assert_eq!(rt_p6_120.status_snapshot().rolling_samples_200, before_200);
        assert_eq!(
            rt_p6_120.status_snapshot().rolling_samples_120,
            before_120 + 1
        );
    }

    #[test]
    fn model_loader_rejects_mismatched_sha256_fail_closed() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("bad_model.json");
        std::fs::write(&path, r#"{"invalid":true}"#).unwrap();
        assert!(load_verified_strategy_b_v2_model(&path, &"0".repeat(64)).is_err());
    }
}
