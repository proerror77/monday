//! Frozen cross-sectional multi-asset return calibration and cost-aware portfolio allocation.
//!
//! Mirrors `research-pipeline/lib/weak_signal_optimizer.py` in `monday-foundry-solution` so
//! offline research evaluation and signed Rust Paper/Shadow execution share identical math:
//!   - Return target (`y_cs`) is already net of funding; `funding_already_deducted_in_target`
//!     must be `true` fail-closed so funding is never double-subtracted.
//!   - Target gross leverage scales dynamically in `[0.0, max_gross_leverage]` rather than
//!     forcing 100% gross on weak signals.
//!   - Compares `{NoTrade, HoldCurrent, FullExit, ReduceExposure, PartialRebalance, RebalanceToTarget}`
//!     under `w^T mu - 0.5 * lambda * w^T Sigma w - C_eff * ||w - w0||_1 - gamma_u * u^T |w|`.

use crate::valid_sha256;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use thiserror::Error;

pub const XS_ALLOCATOR_POLICY_SCHEMA_V1: &str = "monday.xs_allocator_policy.v1";

#[derive(Debug, Error, PartialEq, Eq)]
pub enum XsPolicyError {
    #[error("invalid xs allocator policy schema_version")]
    InvalidSchemaVersion,
    #[error("invalid xs allocator policy identity or sha256")]
    InvalidIdentity,
    #[error("invalid xs allocator feature or horizon specification")]
    InvalidFeatureOrHorizonSpec,
    #[error("unsupported xs runtime feature name")]
    UnsupportedRuntimeFeature,
    #[error("xs return calibrator must confirm funding_already_deducted_in_target=true")]
    FundingDeductionContractMissing,
    #[error("invalid xs return calibrator parameters")]
    InvalidCalibrator,
    #[error("invalid xs cost-aware optimizer parameters")]
    InvalidOptimizerConfig,
    #[error("runtime symbol/feature slice dimension mismatch")]
    DimensionMismatch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum XsRuntimeFeature {
    CsRet1h,
    CsRet4h,
    CsRet12h,
    CsRet24h,
    CsRet72h,
    TsRet1h,
    TsRet4h,
    TsRet12h,
    TsRet24h,
    TsRet72h,
    Rv72hBps,
    SpreadBps,
}

impl XsRuntimeFeature {
    pub fn parse(name: &str) -> Result<Self, XsPolicyError> {
        match name {
            "cs_ret_1h" => Ok(Self::CsRet1h),
            "cs_ret_4h" => Ok(Self::CsRet4h),
            "cs_ret_12h" => Ok(Self::CsRet12h),
            "cs_ret_24h" => Ok(Self::CsRet24h),
            "cs_ret_72h" => Ok(Self::CsRet72h),
            "ts_ret_1h" => Ok(Self::TsRet1h),
            "ts_ret_4h" => Ok(Self::TsRet4h),
            "ts_ret_12h" => Ok(Self::TsRet12h),
            "ts_ret_24h" => Ok(Self::TsRet24h),
            "ts_ret_72h" => Ok(Self::TsRet72h),
            "rv_72h_bps" | "rv_bps" => Ok(Self::Rv72hBps),
            "spread_bps" => Ok(Self::SpreadBps),
            _ => Err(XsPolicyError::UnsupportedRuntimeFeature),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct XsReturnCalibratorV1 {
    pub effective_slope_step_bps: f64,
    pub residual_mad_bps: f64,
    pub max_abs_mu_bps: f64,
    pub funding_already_deducted_in_target: bool,
}

impl XsReturnCalibratorV1 {
    pub fn validate(&self) -> Result<(), XsPolicyError> {
        if !self.funding_already_deducted_in_target {
            return Err(XsPolicyError::FundingDeductionContractMissing);
        }
        let valid = self.effective_slope_step_bps.is_finite()
            && self.effective_slope_step_bps >= 0.0
            && self.effective_slope_step_bps <= 10_000.0
            && self.residual_mad_bps.is_finite()
            && self.residual_mad_bps > 0.0
            && self.residual_mad_bps <= 10_000.0
            && self.max_abs_mu_bps.is_finite()
            && self.max_abs_mu_bps > 0.0
            && self.max_abs_mu_bps <= 10_000.0;
        if !valid {
            return Err(XsPolicyError::InvalidCalibrator);
        }
        Ok(())
    }

    pub fn apply(&self, raw_scores: &[f64], rv_bps: &[f64]) -> (Vec<f64>, Vec<f64>) {
        let n = raw_scores.len();
        if n == 0 {
            return (Vec::new(), Vec::new());
        }
        let clean_scores: Vec<f64> = raw_scores
            .iter()
            .map(|x| if x.is_finite() { *x } else { 0.0 })
            .collect();
        let mean_s = clean_scores.iter().sum::<f64>() / (n as f64);
        let slope = self.effective_slope_step_bps.max(0.0);
        let cap = self.max_abs_mu_bps.max(1.0);

        let mut mu_hat: Vec<f64> = clean_scores
            .iter()
            .map(|s| (slope * (*s - mean_s)).clamp(-cap, cap))
            .collect();
        let mean_mu = mu_hat.iter().sum::<f64>() / (n as f64);
        for val in &mut mu_hat {
            *val -= mean_mu;
        }

        let resid_mad = self.residual_mad_bps.max(1.0);
        let u_hat: Vec<f64> = rv_bps
            .iter()
            .map(|rv| {
                let clean_rv = if rv.is_finite() { *rv } else { 50.0 }.max(10.0);
                0.05 * clean_rv + 0.02 * resid_mad
            })
            .collect();
        (mu_hat, u_hat)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct XsCostAwareOptimizerConfigV1 {
    pub rebalance_interval_millis: u64,
    pub one_way_cost_bps: f64,
    pub risk_aversion: f64,
    pub uncertainty_aversion: f64,
    pub turnover_amortization: f64,
    pub max_symbol_weight: f64,
    pub max_gross_leverage: f64,
    pub no_trade_deadband: f64,
}

impl XsCostAwareOptimizerConfigV1 {
    pub fn validate(&self) -> Result<(), XsPolicyError> {
        let valid = (60_000..=604_800_000).contains(&self.rebalance_interval_millis)
            && self.one_way_cost_bps.is_finite()
            && (0.0..=1_000.0).contains(&self.one_way_cost_bps)
            && self.risk_aversion.is_finite()
            && self.risk_aversion > 0.0
            && self.risk_aversion <= 10.0
            && self.uncertainty_aversion.is_finite()
            && (0.0..=100.0).contains(&self.uncertainty_aversion)
            && self.turnover_amortization.is_finite()
            && (0.1..=2.0).contains(&self.turnover_amortization)
            && self.max_symbol_weight.is_finite()
            && self.max_symbol_weight > 0.0
            && self.max_symbol_weight <= 0.5
            && self.max_gross_leverage.is_finite()
            && self.max_gross_leverage > 0.0
            && self.max_gross_leverage <= 1.0
            && self.no_trade_deadband.is_finite()
            && (0.0..=0.5).contains(&self.no_trade_deadband);
        if !valid {
            return Err(XsPolicyError::InvalidOptimizerConfig);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum XsRebalanceAction {
    NoTrade,
    HoldCurrent,
    FullExit,
    ReduceExposure,
    PartialRebalance,
    RebalanceToTarget,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct XsRuntimeExposureCaps<'a> {
    pub max_symbol_weight_cap: f64,
    pub max_order_weight_delta_cap: f64,
    pub max_gross_leverage_cap: f64,
    pub per_symbol_order_weight_delta_caps: Option<&'a [f64]>,
    pub per_symbol_weight_bounds: Option<&'a [(f64, f64)]>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct XsAllocationDecision {
    pub weights: Vec<f64>,
    pub action: XsRebalanceAction,
    pub objective_bps: f64,
    pub gross_leverage: f64,
    pub turnover: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FrozenXsAllocatorPolicyV1 {
    pub schema_version: String,
    pub policy_id: String,
    pub policy_sha256: String,
    pub feature_names: Vec<String>,
    pub horizons_hours: Vec<u32>,
    pub horizon_blend_weights: Vec<f64>,
    pub linear_weights: Vec<Vec<f64>>,
    pub calibrator: XsReturnCalibratorV1,
    pub optimizer: XsCostAwareOptimizerConfigV1,
}

impl FrozenXsAllocatorPolicyV1 {
    pub fn validate(&self) -> Result<(), XsPolicyError> {
        if self.schema_version != XS_ALLOCATOR_POLICY_SCHEMA_V1 {
            return Err(XsPolicyError::InvalidSchemaVersion);
        }
        if self.policy_id.trim().is_empty() || !valid_sha256(&self.policy_sha256) {
            return Err(XsPolicyError::InvalidIdentity);
        }
        let n_feats = self.feature_names.len();
        let n_horizons = self.horizons_hours.len();
        if !(1..=256).contains(&n_feats) || !(1..=8).contains(&n_horizons) {
            return Err(XsPolicyError::InvalidFeatureOrHorizonSpec);
        }
        let mut feat_set = BTreeSet::new();
        for name in &self.feature_names {
            if name.trim().is_empty() || !feat_set.insert(name.as_str()) {
                return Err(XsPolicyError::InvalidFeatureOrHorizonSpec);
            }
            XsRuntimeFeature::parse(name)?;
        }
        let mut prev_h = 0_u32;
        for &h in &self.horizons_hours {
            if h == 0 || h > 720 || h <= prev_h {
                return Err(XsPolicyError::InvalidFeatureOrHorizonSpec);
            }
            prev_h = h;
        }
        if self.horizon_blend_weights.len() != n_horizons {
            return Err(XsPolicyError::InvalidFeatureOrHorizonSpec);
        }
        let mut w_sum = 0.0;
        for &bw in &self.horizon_blend_weights {
            if !bw.is_finite() || bw < 0.0 {
                return Err(XsPolicyError::InvalidFeatureOrHorizonSpec);
            }
            w_sum += bw;
        }
        if (w_sum - 1.0).abs() > 1e-5 {
            return Err(XsPolicyError::InvalidFeatureOrHorizonSpec);
        }
        if self.linear_weights.len() != n_feats {
            return Err(XsPolicyError::InvalidFeatureOrHorizonSpec);
        }
        for row in &self.linear_weights {
            if row.len() != n_horizons || !row.iter().all(|v| v.is_finite()) {
                return Err(XsPolicyError::InvalidFeatureOrHorizonSpec);
            }
        }
        self.calibrator.validate()?;
        self.optimizer.validate()?;
        Ok(())
    }

    pub fn parsed_features(&self) -> Result<Vec<XsRuntimeFeature>, XsPolicyError> {
        self.feature_names
            .iter()
            .map(|n| XsRuntimeFeature::parse(n))
            .collect()
    }

    pub fn predict_blended_scores(
        &self,
        features_by_symbol: &[Vec<f64>],
    ) -> Result<Vec<f64>, XsPolicyError> {
        let n_syms = features_by_symbol.len();
        let n_feats = self.feature_names.len();
        let n_horizons = self.horizons_hours.len();
        if n_syms < 2 {
            return Err(XsPolicyError::DimensionMismatch);
        }
        let mut per_horizon = vec![vec![0.0_f64; n_syms]; n_horizons];
        for (si, row) in features_by_symbol.iter().enumerate() {
            if row.len() != n_feats {
                return Err(XsPolicyError::DimensionMismatch);
            }
            for (fi, &val) in row.iter().enumerate() {
                let x = if val.is_finite() { val } else { 0.0 };
                for (hi, slot) in per_horizon.iter_mut().enumerate() {
                    slot[si] += x * self.linear_weights[fi][hi];
                }
            }
        }
        for h_vec in &mut per_horizon {
            let mean = h_vec.iter().sum::<f64>() / (n_syms as f64);
            for v in h_vec {
                *v -= mean;
            }
        }
        let mut blended = vec![0.0_f64; n_syms];
        for (hi, &bw) in self.horizon_blend_weights.iter().enumerate() {
            for (si, out) in blended.iter_mut().enumerate() {
                *out += bw * per_horizon[hi][si];
            }
        }
        Ok(blended)
    }

    pub fn optimize_target_weights(
        &self,
        raw_scores: &[f64],
        rv_bps: &[f64],
        current_weights: &[f64],
    ) -> Result<XsAllocationDecision, XsPolicyError> {
        self.optimize_target_weights_with_caps(raw_scores, rv_bps, current_weights, None)
    }

    pub fn optimize_target_weights_with_caps(
        &self,
        raw_scores: &[f64],
        rv_bps: &[f64],
        current_weights: &[f64],
        runtime_caps: Option<XsRuntimeExposureCaps<'_>>,
    ) -> Result<XsAllocationDecision, XsPolicyError> {
        let n = raw_scores.len();
        if n < 2 || rv_bps.len() != n || current_weights.len() != n {
            return Err(XsPolicyError::DimensionMismatch);
        }
        let (mu_bps, u_bps) = self.calibrator.apply(raw_scores, rv_bps);
        let rebal_hours = (self.optimizer.rebalance_interval_millis as f64 / 3_600_000.0).max(1.0);
        let diag_var: Vec<f64> = rv_bps
            .iter()
            .map(|rv| {
                let clean_rv = if rv.is_finite() { *rv } else { 50.0 }.max(12.0);
                clean_rv * clean_rv * rebal_hours
            })
            .collect();

        let w0_raw: Vec<f64> = current_weights
            .iter()
            .map(|w| if w.is_finite() { *w } else { 0.0 })
            .collect();
        let max_w = match runtime_caps {
            Some(caps) if caps.max_symbol_weight_cap.is_finite() => self
                .optimizer
                .max_symbol_weight
                .min(caps.max_symbol_weight_cap.max(0.0)),
            _ => self.optimizer.max_symbol_weight,
        };
        let max_g = match runtime_caps {
            Some(caps) if caps.max_gross_leverage_cap.is_finite() => self
                .optimizer
                .max_gross_leverage
                .min(caps.max_gross_leverage_cap.max(0.0)),
            _ => self.optimizer.max_gross_leverage,
        };
        let (lb, ub) = build_per_asset_weight_bounds(&w0_raw, max_w, runtime_caps);
        let w_hold = project_dollar_neutral_general_box(&w0_raw, &lb, &ub, max_g);

        let lam_risk = self.optimizer.risk_aversion.max(1e-8);
        let gamma_u = self.optimizer.uncertainty_aversion.max(0.0);
        let eff_cost = self.optimizer.one_way_cost_bps.max(0.0)
            * self.optimizer.turnover_amortization.clamp(0.1, 2.0);

        let q_diag: Vec<f64> = diag_var
            .iter()
            .map(|&dv| (lam_risk * dv).max(1e-12))
            .collect();
        let unc_pen: Vec<f64> = u_bps.iter().map(|&u| gamma_u * u.max(0.0)).collect();
        let qp = JointL1QpProblem {
            mu_bps: &mu_bps,
            q_diag: &q_diag,
            w0: &w0_raw,
            eff_cost,
            unc_pen: &unc_pen,
            lb: &lb,
            ub: &ub,
            max_g,
        };
        let all_free = vec![true; n];
        let w_raw_opt = qp.solve(&all_free, &w_hold);
        let deadband = self.optimizer.no_trade_deadband.max(0.0);
        let w = enforce_deadband_with_solver(&w_raw_opt, &w_hold, deadband, |mask| {
            qp.solve(mask, &w_hold)
        });

        let w_exit_raw = project_dollar_neutral_general_box(&vec![0.0_f64; n], &lb, &ub, max_g);
        let w_exit =
            enforce_deadband_neutral_projection(&w_exit_raw, &w_hold, deadband, &lb, &ub, max_g);
        let w_reduce_seed: Vec<f64> = w_hold.iter().map(|x| 0.5 * *x).collect();
        let w_reduce_raw = project_dollar_neutral_general_box(&w_reduce_seed, &lb, &ub, max_g);
        let w_reduce =
            enforce_deadband_neutral_projection(&w_reduce_raw, &w_hold, deadband, &lb, &ub, max_g);
        let w_partial_seed: Vec<f64> = w_hold
            .iter()
            .zip(w.iter())
            .map(|(a, b)| 0.5 * (*a + *b))
            .collect();
        let w_partial_raw = project_dollar_neutral_general_box(&w_partial_seed, &lb, &ub, max_g);
        let w_partial =
            enforce_deadband_neutral_projection(&w_partial_raw, &w_hold, deadband, &lb, &ub, max_g);

        let candidates = [
            (XsRebalanceAction::HoldCurrent, w_hold),
            (XsRebalanceAction::FullExit, w_exit),
            (XsRebalanceAction::ReduceExposure, w_reduce),
            (XsRebalanceAction::PartialRebalance, w_partial),
            (XsRebalanceAction::RebalanceToTarget, w),
        ];

        let eval_ctx = ObjectiveEvalContext {
            w0: &w0_raw,
            mu_bps: &mu_bps,
            diag_var: &diag_var,
            u_bps: &u_bps,
            eff_cost,
            lam_risk,
            gamma_u,
        };

        let mut best_action = candidates[0].0;
        let mut best_w = candidates[0].1.clone();
        let mut best_obj = eval_ctx.evaluate(&best_w);
        let mut best_turn = l1_distance(&best_w, &w0_raw);

        for (act, cand_w) in candidates.into_iter().skip(1) {
            let obj = eval_ctx.evaluate(&cand_w);
            let turn = l1_distance(&cand_w, &w0_raw);
            if obj > best_obj + 1e-6 || ((obj - best_obj).abs() <= 1e-6 && turn < best_turn - 1e-9)
            {
                best_action = act;
                best_w = cand_w;
                best_obj = obj;
                best_turn = turn;
            }
        }

        let gross: f64 = best_w.iter().map(|x| x.abs()).sum();
        let w0_gross: f64 = w0_raw.iter().map(|x| x.abs()).sum();
        if gross <= 1e-9 && w0_gross <= 1e-9 {
            best_action = XsRebalanceAction::NoTrade;
        }

        Ok(XsAllocationDecision {
            weights: best_w,
            action: best_action,
            objective_bps: best_obj,
            gross_leverage: gross,
            turnover: best_turn,
        })
    }
}

struct ObjectiveEvalContext<'a> {
    w0: &'a [f64],
    mu_bps: &'a [f64],
    diag_var: &'a [f64],
    u_bps: &'a [f64],
    eff_cost: f64,
    lam_risk: f64,
    gamma_u: f64,
}

impl ObjectiveEvalContext<'_> {
    fn evaluate(&self, w: &[f64]) -> f64 {
        let mut edge = 0.0_f64;
        let mut risk = 0.0_f64;
        let mut turn = 0.0_f64;
        let mut unc = 0.0_f64;
        for (i, &wi) in w.iter().enumerate() {
            edge += wi * self.mu_bps[i];
            risk += self.diag_var[i] * wi * wi;
            turn += (wi - self.w0[i]).abs();
            unc += self.u_bps[i] * wi.abs();
        }
        edge - 0.5 * self.lam_risk * risk - self.eff_cost * turn - self.gamma_u * unc
    }
}

fn l1_distance(a: &[f64], b: &[f64]) -> f64 {
    a.iter().zip(b.iter()).map(|(x, y)| (*x - *y).abs()).sum()
}

fn prox_two_point_l1_scalar(v: f64, w0: f64, tau_turn: f64, tau_unc: f64) -> f64 {
    let cands = [
        0.0,
        w0,
        v - tau_turn - tau_unc,
        v + tau_turn + tau_unc,
        v - tau_turn + tau_unc,
        v + tau_turn - tau_unc,
    ];
    let mut best_x = 0.0;
    let mut best_val = f64::INFINITY;
    for &x in &cands {
        let val = 0.5 * (x - v) * (x - v) + tau_turn * (x - w0).abs() + tau_unc * x.abs();
        if val < best_val {
            best_val = val;
            best_x = x;
        }
    }
    best_x
}

fn build_per_asset_weight_bounds(
    w0: &[f64],
    max_w: f64,
    runtime_caps: Option<XsRuntimeExposureCaps<'_>>,
) -> (Vec<f64>, Vec<f64>) {
    let cap_w = max_w.max(0.0);
    let Some(caps) = runtime_caps.filter(|c| c.max_order_weight_delta_cap.is_finite()) else {
        return (vec![-cap_w; w0.len()], vec![cap_w; w0.len()]);
    };
    let base_ord_cap = caps.max_order_weight_delta_cap.max(0.0);
    let mut lb = Vec::with_capacity(w0.len());
    let mut ub = Vec::with_capacity(w0.len());
    for (idx, &w0_i) in w0.iter().enumerate() {
        let (sym_min_w, sym_max_w) = caps
            .per_symbol_weight_bounds
            .and_then(|slice| slice.get(idx))
            .copied()
            .filter(|(lo, hi)| lo.is_finite() && hi.is_finite() && lo <= hi)
            .map_or((-cap_w, cap_w), |(lo, hi)| (lo.max(-cap_w), hi.min(cap_w)));
        let sym_qty_cap = caps
            .per_symbol_order_weight_delta_caps
            .and_then(|slice| slice.get(idx))
            .copied()
            .filter(|v| v.is_finite())
            .map_or(base_ord_cap, |v| base_ord_cap.min(v.max(0.0)));
        let raw_l = sym_min_w.max(w0_i - sym_qty_cap);
        let raw_u = sym_max_w.min(w0_i + sym_qty_cap);
        if raw_l <= raw_u {
            lb.push(raw_l);
            ub.push(raw_u);
        } else if w0_i > sym_max_w {
            lb.push(w0_i - sym_qty_cap);
            ub.push(w0_i);
        } else {
            lb.push(w0_i);
            ub.push(w0_i + sym_qty_cap);
        }
    }
    (lb, ub)
}

fn enforce_deadband_with_solver<F>(
    initial: &[f64],
    w_hold: &[f64],
    deadband: f64,
    mut solve_with_mask: F,
) -> Vec<f64>
where
    F: FnMut(&[bool]) -> Vec<f64>,
{
    if deadband <= 0.0 {
        return initial.to_vec();
    }
    let n = initial.len();
    let mut free_mask = vec![true; n];
    let mut current = initial.to_vec();
    for _ in 0..=n {
        let mut newly_pinned = false;
        for i in 0..n {
            if free_mask[i] && (current[i] - w_hold[i]).abs() + 1e-12 < deadband {
                free_mask[i] = false;
                newly_pinned = true;
            }
        }
        if !newly_pinned {
            return current;
        }
        if !free_mask.iter().any(|&f| f) {
            return w_hold.to_vec();
        }
        current = solve_with_mask(&free_mask);
    }
    current
}

fn enforce_deadband_neutral_projection(
    cand: &[f64],
    w_hold: &[f64],
    deadband: f64,
    lb: &[f64],
    ub: &[f64],
    max_g: f64,
) -> Vec<f64> {
    if deadband <= 0.0 {
        return cand.to_vec();
    }
    let n = cand.len();
    let unit_q = vec![1.0_f64; n];
    let zero_unc = vec![0.0_f64; n];
    enforce_deadband_with_solver(cand, w_hold, deadband, |free_mask| {
        let qp = JointL1QpProblem {
            mu_bps: cand,
            q_diag: &unit_q,
            w0: cand,
            eff_cost: 0.0,
            unc_pen: &zero_unc,
            lb,
            ub,
            max_g,
        };
        qp.solve(free_mask, w_hold)
    })
}

fn project_dollar_neutral_general_box(
    w_raw: &[f64],
    lb: &[f64],
    ub: &[f64],
    max_g: f64,
) -> Vec<f64> {
    let n = w_raw.len();
    if n < 2 || max_g <= 0.0 {
        return vec![0.0; n];
    }
    let z: Vec<f64> = w_raw
        .iter()
        .map(|x| if x.is_finite() { *x } else { 0.0 })
        .collect();
    let unit_q = vec![1.0_f64; n];
    let zero_unc = vec![0.0_f64; n];
    let all_free = vec![true; n];
    let qp = JointL1QpProblem {
        mu_bps: &z,
        q_diag: &unit_q,
        w0: &z,
        eff_cost: 0.0,
        unc_pen: &zero_unc,
        lb,
        ub,
        max_g,
    };
    qp.solve(&all_free, &z)
}

/// Jointly maximizes `w^T mu - 0.5 * w^T diag(q) w - eff_cost * ||w - w0||_1 - unc_pen^T |w|`
/// subject to `sum(w) == 0`, `||w||_1 <= max_g`, `lb[i] <= w_i <= ub[i]`, and `w_i == pinned[i]`
/// on `!free_mask[i]` via exact 2D KKT dual bisection on `(nu, tau >= 0)`.
struct JointL1QpProblem<'a> {
    mu_bps: &'a [f64],
    q_diag: &'a [f64],
    w0: &'a [f64],
    eff_cost: f64,
    unc_pen: &'a [f64],
    lb: &'a [f64],
    ub: &'a [f64],
    max_g: f64,
}

impl JointL1QpProblem<'_> {
    fn asset_best_response(&self, idx: usize, nu: f64, tau: f64) -> f64 {
        let q_i = self.q_diag[idx];
        let v = (self.mu_bps[idx] - nu) / q_i;
        let alpha = self.eff_cost / q_i;
        let beta = (self.unc_pen[idx] + tau) / q_i;
        prox_two_point_l1_scalar(v, self.w0[idx], alpha, beta).clamp(self.lb[idx], self.ub[idx])
    }

    fn eval_at_tau(
        &self,
        free_mask: &[bool],
        pinned: &[f64],
        target_free_sum: f64,
        tau: f64,
    ) -> (Vec<f64>, f64) {
        let mut lo = f64::INFINITY;
        let mut hi = f64::NEG_INFINITY;
        let mut sum_lb = 0.0_f64;
        let mut sum_ub = 0.0_f64;
        for (i, &is_free) in free_mask.iter().enumerate() {
            if !is_free {
                continue;
            }
            sum_lb += self.lb[i];
            sum_ub += self.ub[i];
            let bound_mag = self.lb[i].abs().max(self.ub[i].abs());
            let span = self.eff_cost + self.unc_pen[i] + tau + self.q_diag[i] * bound_mag + 1.0;
            lo = lo.min(self.mu_bps[i] - span);
            hi = hi.max(self.mu_bps[i] + span);
        }

        let mut out = pinned.to_vec();
        if !lo.is_finite() || !hi.is_finite() {
            return (out, 0.0);
        }
        if target_free_sum <= sum_lb + 1e-13 {
            let mut free_l1 = 0.0_f64;
            for (i, &is_free) in free_mask.iter().enumerate() {
                if is_free {
                    out[i] = self.lb[i];
                    free_l1 += self.lb[i].abs();
                }
            }
            return (out, free_l1);
        }
        if target_free_sum >= sum_ub - 1e-13 {
            let mut free_l1 = 0.0_f64;
            for (i, &is_free) in free_mask.iter().enumerate() {
                if is_free {
                    out[i] = self.ub[i];
                    free_l1 += self.ub[i].abs();
                }
            }
            return (out, free_l1);
        }

        for _ in 0..96 {
            let mid = 0.5 * (lo + hi);
            if mid == lo || mid == hi {
                break;
            }
            let mut free_sum = 0.0_f64;
            for (i, &is_free) in free_mask.iter().enumerate() {
                if is_free {
                    free_sum += self.asset_best_response(i, mid, tau);
                }
            }
            if free_sum > target_free_sum {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        let nu = 0.5 * (lo + hi);
        let mut free_l1 = 0.0_f64;
        for (i, &is_free) in free_mask.iter().enumerate() {
            if is_free {
                let wi = self.asset_best_response(i, nu, tau);
                out[i] = wi;
                free_l1 += wi.abs();
            }
        }
        (out, free_l1)
    }

    fn solve(&self, free_mask: &[bool], pinned: &[f64]) -> Vec<f64> {
        let n = self.mu_bps.len();
        if n < 2 || self.max_g <= 0.0 {
            return vec![0.0; n];
        }
        let mut free_count = 0_usize;
        let mut pinned_sum = 0.0_f64;
        let mut pinned_l1 = 0.0_f64;
        for (i, &is_free) in free_mask.iter().enumerate() {
            if is_free {
                free_count += 1;
            } else {
                pinned_sum += pinned[i];
                pinned_l1 += pinned[i].abs();
            }
        }
        if free_count == 0 {
            return pinned.to_vec();
        }
        let target_free_sum = -pinned_sum;
        let rem_gross = (self.max_g - pinned_l1).max(0.0);

        // 1. Check complementary slackness tau = 0 (gross leverage cap inactive)
        let (w_tau0, free_l1_0) = self.eval_at_tau(free_mask, pinned, target_free_sum, 0.0);
        if free_l1_0 <= rem_gross + 1e-12 {
            if (pinned_l1 + free_l1_0) <= 1e-12 {
                return vec![0.0; n];
            }
            return w_tau0;
        }

        // 2. Active gross-leverage constraint: bisect tau > 0 until sum_{free} |w_i(tau)| == rem_gross
        let max_abs_mu = self.mu_bps.iter().map(|m| m.abs()).fold(0.0_f64, f64::max);
        let max_q_cap = self
            .q_diag
            .iter()
            .enumerate()
            .map(|(i, q)| *q * self.lb[i].abs().max(self.ub[i].abs()))
            .fold(0.0_f64, f64::max);
        let mut tau_lo = 0.0_f64;
        let mut tau_hi = 2.0 * (max_abs_mu + self.eff_cost + max_q_cap) + 1.0;
        while self
            .eval_at_tau(free_mask, pinned, target_free_sum, tau_hi)
            .1
            > rem_gross + 1e-12
        {
            tau_hi *= 2.0;
            if tau_hi > 1e18 {
                break;
            }
        }
        for _ in 0..96 {
            let tau_mid = 0.5 * (tau_lo + tau_hi);
            if tau_mid == tau_lo || tau_mid == tau_hi {
                break;
            }
            let (_, free_l1) = self.eval_at_tau(free_mask, pinned, target_free_sum, tau_mid);
            if free_l1 > rem_gross {
                tau_lo = tau_mid;
            } else {
                tau_hi = tau_mid;
            }
        }
        let (w_star, free_l1_star) =
            self.eval_at_tau(free_mask, pinned, target_free_sum, 0.5 * (tau_lo + tau_hi));
        if (pinned_l1 + free_l1_star) <= 1e-11 {
            return vec![0.0; n];
        }
        w_star
    }
}

fn clip_soft_threshold(u: f64, tau: f64, cap: f64) -> f64 {
    let shrunk = if u > tau {
        u - tau
    } else if u < -tau {
        u + tau
    } else {
        0.0
    };
    shrunk.clamp(-cap, cap)
}

fn solve_zero_sum_shift(z: &[f64], tau: f64, cap: f64) -> f64 {
    let mut min_z = f64::INFINITY;
    let mut max_z = f64::NEG_INFINITY;
    for &v in z {
        min_z = min_z.min(v);
        max_z = max_z.max(v);
    }
    let mut lo = min_z - tau - cap - 1.0;
    let mut hi = max_z + tau + cap + 1.0;
    for _ in 0..64 {
        let mid = 0.5 * (lo + hi);
        let sum: f64 = z
            .iter()
            .map(|&zi| clip_soft_threshold(zi - mid, tau, cap))
            .sum();
        if sum > 0.0 {
            lo = mid;
        } else {
            hi = mid;
        }
        if (hi - lo) <= 1e-14 {
            break;
        }
    }
    0.5 * (lo + hi)
}

pub fn project_dollar_neutral_capped_box(
    w_raw: &[f64],
    max_weight: f64,
    max_gross_leverage: f64,
) -> Vec<f64> {
    let n = w_raw.len();
    if n < 2 || max_weight <= 0.0 || max_gross_leverage <= 0.0 {
        return vec![0.0; n];
    }
    let z: Vec<f64> = w_raw
        .iter()
        .map(|x| if x.is_finite() { *x } else { 0.0 })
        .collect();
    if z.iter().all(|v| v.abs() <= 1e-13) {
        return vec![0.0; n];
    }

    // 1. Test tau = 0 (exact Euclidean projection onto {sum(w)=0, |w_i| <= max_weight})
    let nu0 = solve_zero_sum_shift(&z, 0.0, max_weight);
    let mut w: Vec<f64> = z
        .iter()
        .map(|&zi| clip_soft_threshold(zi - nu0, 0.0, max_weight))
        .collect();
    let l1_0: f64 = w.iter().map(|v| v.abs()).sum();
    if l1_0 <= 1e-12 {
        return vec![0.0; n];
    }
    if l1_0 <= max_gross_leverage + 1e-12 {
        let residual_mean = w.iter().sum::<f64>() / (n as f64);
        if residual_mean.abs() > 1e-14 {
            for val in &mut w {
                *val = (*val - residual_mean).clamp(-max_weight, max_weight);
            }
        }
        return w;
    }

    // 2. Exact KKT dual bisection on L1 soft-threshold multiplier tau > 0 such that sum(|w_i|) == max_gross_leverage
    let max_abs_z = z.iter().map(|v| v.abs()).fold(0.0_f64, f64::max);
    let mut tau_lo = 0.0_f64;
    let mut tau_hi = 2.0 * max_abs_z + max_weight + 1.0;
    for _ in 0..60 {
        let tau_mid = 0.5 * (tau_lo + tau_hi);
        let nu = solve_zero_sum_shift(&z, tau_mid, max_weight);
        let l1: f64 = z
            .iter()
            .map(|&zi| clip_soft_threshold(zi - nu, tau_mid, max_weight).abs())
            .sum();
        if l1 > max_gross_leverage {
            tau_lo = tau_mid;
        } else {
            tau_hi = tau_mid;
        }
        if (tau_hi - tau_lo) <= 1e-14 {
            break;
        }
    }
    let tau_star = 0.5 * (tau_lo + tau_hi);
    let nu_star = solve_zero_sum_shift(&z, tau_star, max_weight);
    w = z
        .iter()
        .map(|&zi| clip_soft_threshold(zi - nu_star, tau_star, max_weight))
        .collect();
    if w.iter().map(|v| v.abs()).sum::<f64>() <= 1e-11 {
        return vec![0.0; n];
    }
    w
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_policy() -> FrozenXsAllocatorPolicyV1 {
        FrozenXsAllocatorPolicyV1 {
            schema_version: XS_ALLOCATOR_POLICY_SCHEMA_V1.to_string(),
            policy_id: "r28-xs-ridge-cv-v1".to_string(),
            policy_sha256: "a".repeat(64),
            feature_names: vec!["cs_ret_24h".to_string(), "spread_bps".to_string()],
            horizons_hours: vec![4, 12, 24],
            horizon_blend_weights: vec![0.0, 0.4, 0.6],
            linear_weights: vec![vec![0.5, 1.0, 1.5], vec![-0.2, -0.5, -0.8]],
            calibrator: XsReturnCalibratorV1 {
                effective_slope_step_bps: 1.0,
                residual_mad_bps: 15.0,
                max_abs_mu_bps: 200.0,
                funding_already_deducted_in_target: true,
            },
            optimizer: XsCostAwareOptimizerConfigV1 {
                rebalance_interval_millis: 8 * 3_600_000,
                one_way_cost_bps: 3.0,
                risk_aversion: 0.0025,
                uncertainty_aversion: 0.20,
                turnover_amortization: 0.50,
                max_symbol_weight: 0.25,
                max_gross_leverage: 1.0,
                no_trade_deadband: 0.002,
            },
        }
    }

    #[test]
    fn scale_sensitive_optimizer_stays_flat_on_sub_cost_scores_and_scales_up_on_strong_edge() {
        let policy = sample_policy();
        policy.validate().expect("valid policy");
        let n = 8;
        let rv = vec![25.0; n];
        let w0 = vec![0.0; n];

        let zero_scores = vec![0.0; n];
        let d_zero = policy
            .optimize_target_weights(&zero_scores, &rv, &w0)
            .unwrap();
        assert_eq!(d_zero.action, XsRebalanceAction::NoTrade);
        assert_eq!(d_zero.gross_leverage, 0.0);

        let weak_scores: Vec<f64> = (0..n).map(|i| if i < 4 { 0.01 } else { -0.01 }).collect();
        let d_weak = policy
            .optimize_target_weights(&weak_scores, &rv, &w0)
            .unwrap();
        assert_eq!(d_weak.action, XsRebalanceAction::NoTrade);
        assert_eq!(d_weak.gross_leverage, 0.0);

        let strong_scores: Vec<f64> = (0..n).map(|i| if i < 4 { 45.0 } else { -45.0 }).collect();
        let d_strong = policy
            .optimize_target_weights(&strong_scores, &rv, &w0)
            .unwrap();
        assert_eq!(d_strong.action, XsRebalanceAction::RebalanceToTarget);
        assert!(d_strong.gross_leverage > 0.20 && d_strong.gross_leverage <= 1.0 + 1e-9);
        let net_sum: f64 = d_strong.weights.iter().sum();
        assert!(net_sum.abs() < 1e-9);
    }

    #[test]
    fn calibrator_rejects_missing_funding_deduction_contract_and_unsupported_features() {
        let mut policy = sample_policy();
        policy.calibrator.funding_already_deducted_in_target = false;
        assert_eq!(
            policy.validate(),
            Err(XsPolicyError::FundingDeductionContractMissing)
        );

        let mut bad_feat = sample_policy();
        bad_feat.feature_names[1] = "cs_funding_z_unwired".to_string();
        assert_eq!(
            bad_feat.validate(),
            Err(XsPolicyError::UnsupportedRuntimeFeature)
        );
    }

    #[test]
    fn exact_euclidean_projection_reaches_boundary_optimum_on_three_asset_cap_case() {
        let mut policy = sample_policy();
        policy.calibrator.effective_slope_step_bps = 1.0;
        policy.optimizer.rebalance_interval_millis = 3_600_000;
        policy.optimizer.one_way_cost_bps = 0.0;
        policy.optimizer.risk_aversion = 0.0025;
        policy.optimizer.uncertainty_aversion = 0.0;
        policy.optimizer.max_symbol_weight = 0.5;
        policy.optimizer.max_gross_leverage = 1.0;
        policy.optimizer.no_trade_deadband = 0.0;

        let decision = policy
            .optimize_target_weights(&[2.0, 0.1, -2.1], &[20.0, 20.0, 20.0], &[0.0, 0.0, 0.0])
            .unwrap();
        assert!((decision.weights[0] - 0.5).abs() < 1e-6, "{decision:?}");
        assert!(decision.weights[1].abs() < 1e-6, "{decision:?}");
        assert!((decision.weights[2] + 0.5).abs() < 1e-6, "{decision:?}");
        assert!((decision.objective_bps - 1.8).abs() < 1e-5, "{decision:?}");
    }

    #[test]
    fn joint_l1_and_dollar_neutral_solver_reaches_exact_optimum_under_nonzero_turnover_cost() {
        let mut policy = sample_policy();
        policy.calibrator.effective_slope_step_bps = 1.0;
        policy.optimizer.rebalance_interval_millis = 3_600_000;
        policy.optimizer.one_way_cost_bps = 0.4;
        policy.optimizer.turnover_amortization = 0.5; // eff_cost = 0.2
        policy.optimizer.risk_aversion = 0.0025;
        policy.optimizer.uncertainty_aversion = 0.0;
        policy.optimizer.max_symbol_weight = 0.5;
        policy.optimizer.max_gross_leverage = 1.0;
        policy.optimizer.no_trade_deadband = 0.0;

        let decision = policy
            .optimize_target_weights(&[0.4, 0.1, -0.5], &[20.0, 20.0, 20.0], &[0.0, 0.0, 0.0])
            .unwrap();
        assert!((decision.weights[0] - 0.25).abs() < 1e-6, "{decision:?}");
        assert!(decision.weights[1].abs() < 1e-6, "{decision:?}");
        assert!((decision.weights[2] + 0.25).abs() < 1e-6, "{decision:?}");
        assert!(
            (decision.objective_bps - 0.0625).abs() < 1e-6,
            "{decision:?}"
        );
    }

    #[test]
    fn runtime_exposure_caps_preserve_exact_dollar_neutrality_on_asymmetric_three_asset_weights() {
        let mut policy = sample_policy();
        policy.calibrator.effective_slope_step_bps = 1.0;
        policy.optimizer.rebalance_interval_millis = 3_600_000;
        policy.optimizer.one_way_cost_bps = 0.0;
        policy.optimizer.risk_aversion = 0.0025;
        policy.optimizer.uncertainty_aversion = 0.0;
        policy.optimizer.max_symbol_weight = 0.50;
        policy.optimizer.max_gross_leverage = 1.0;
        policy.optimizer.no_trade_deadband = 0.0;

        // Uncapped weights are [0.4, -0.3, -0.1]; applying $200 / $1000 = 0.20 single-symbol cap
        // jointly inside the solver must preserve sum(w) == 0 (never [0.2, -0.2, -0.1]).
        let uncapped = policy
            .optimize_target_weights(&[0.4, -0.3, -0.1], &[20.0, 20.0, 20.0], &[0.0, 0.0, 0.0])
            .unwrap();
        assert!((uncapped.weights[0] - 0.4).abs() < 1e-6);
        assert!((uncapped.weights[1] + 0.3).abs() < 1e-6);
        assert!((uncapped.weights[2] + 0.1).abs() < 1e-6);

        let capped = policy
            .optimize_target_weights_with_caps(
                &[0.4, -0.3, -0.1],
                &[20.0, 20.0, 20.0],
                &[0.0, 0.0, 0.0],
                Some(XsRuntimeExposureCaps {
                    max_symbol_weight_cap: 0.20,
                    max_order_weight_delta_cap: 0.20,
                    max_gross_leverage_cap: 1.0,
                    per_symbol_order_weight_delta_caps: None,
                    per_symbol_weight_bounds: None,
                }),
            )
            .unwrap();
        let net_sum: f64 = capped.weights.iter().sum();
        assert!(net_sum.abs() < 1e-12, "lost dollar neutrality: {capped:?}");
        assert!(
            capped.weights.iter().all(|w| w.abs() <= 0.20 + 1e-12),
            "exceeded runtime exposure cap: {capped:?}"
        );

        // Portfolio notional cap ($100 / $1000 = 0.10 gross leverage) jointly scales down two
        // ±0.10 legs to ±0.05 so total gross notional never exceeds $100 across both legs.
        let gross_capped = policy
            .optimize_target_weights_with_caps(
                &[45.0, -45.0],
                &[20.0, 20.0],
                &[0.0, 0.0],
                Some(XsRuntimeExposureCaps {
                    max_symbol_weight_cap: 0.10,
                    max_order_weight_delta_cap: 0.10,
                    max_gross_leverage_cap: 0.10,
                    per_symbol_order_weight_delta_caps: None,
                    per_symbol_weight_bounds: None,
                }),
            )
            .unwrap();
        assert!(
            (gross_capped.weights[0] - 0.05).abs() < 1e-9,
            "{gross_capped:?}"
        );
        assert!(
            (gross_capped.weights[1] + 0.05).abs() < 1e-9,
            "{gross_capped:?}"
        );
        assert!(
            gross_capped.gross_leverage <= 0.10 + 1e-12,
            "{gross_capped:?}"
        );

        // Per-symbol order quantity cap: BTC ($50k, 0.01 -> $500 => 0.50w) vs ETH ($2k, 0.01 -> $20 => 0.02w)
        // jointly constrains both legs to [+0.02, -0.02] instead of rejecting only ETH.
        let qty_caps = [0.50_f64, 0.02_f64];
        let qty_capped = policy
            .optimize_target_weights_with_caps(
                &[45.0, -45.0],
                &[20.0, 20.0],
                &[0.0, 0.0],
                Some(XsRuntimeExposureCaps {
                    max_symbol_weight_cap: 0.10,
                    max_order_weight_delta_cap: 0.10,
                    max_gross_leverage_cap: 1.0,
                    per_symbol_order_weight_delta_caps: Some(&qty_caps),
                    per_symbol_weight_bounds: None,
                }),
            )
            .unwrap();
        assert!(
            (qty_capped.weights[0] - 0.02).abs() < 1e-9,
            "{qty_capped:?}"
        );
        assert!(
            (qty_capped.weights[1] + 0.02).abs() < 1e-9,
            "{qty_capped:?}"
        );

        // Unified no_trade_deadband across all candidate actions: when optimal delta (0.03) and
        // ReduceExposure delta (0.04) are both below deadband (0.05), ReduceExposure must NOT
        // bypass deadband and generate sub-deadband churn.
        policy.optimizer.no_trade_deadband = 0.05;
        let deadband_hold = policy
            .optimize_target_weights(&[0.05, -0.05], &[20.0, 20.0], &[0.08, -0.08])
            .unwrap();
        assert_eq!(deadband_hold.action, XsRebalanceAction::HoldCurrent);
        assert!((deadband_hold.weights[0] - 0.08).abs() < 1e-12);
        assert!((deadband_hold.weights[1] + 0.08).abs() < 1e-12);
        assert!(deadband_hold.turnover < 1e-12);
    }
}
