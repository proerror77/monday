//! End-to-End Differentiable DL Cross-Asset Portfolio Allocator & Deterministic Hard-Risk Projection Shell.
//!
//! Architecture:
//!   1. `CrossAssetAllocator` (Pure-Rust inference matching PyTorch `CrossAssetPortfolioHead` < 1e-5):
//!      - Consumes per-asset microstructure embeddings / signals `(mu_hat, p_long, p_short, sigma_hat,
//!        vol_1m_z, spread_z, current_weight, upnl_z)` across N symbols simultaneously.
//!      - Applies Siamese sign-equivariant Cross-Asset Self-Attention so symbols compete for scarce
//!        capital and naturally pair-hedge strong longs against weak shorts.
//!      - Emits raw continuous target weights `w_raw[0..N]` in `[-1.0, +1.0]`.
//!   2. `project_weights_hard_shell` (Deterministic, mathematically provable hard safety shell):
//!      - No black-box neural network weight can EVER violate live risk boundaries:
//!        * Spread hygiene filter (`spread_bps <= max_spread_bps`)
//!        * Per-symbol daily loss throttle (`Normal` / `HalfThrottle` / `Halted`)
//!        * Volatility-normalized single-symbol cap (`risk_per_trade / hard_sl` & `max_symbol_weight`)
//!        * Top-K concurrent position cap (`max_concurrent`)
//!        * Portfolio gross leverage cap (`sum(|w_i|) <= max_gross_leverage`)
//!        * Portfolio net directional exposure cap (`|sum(w_i)| <= max_net_exposure`)
//!        * Account drawdown tier scaling (`Tier1 0.5x`, `Tier2 ReduceOnly`, `Tier3 HardKill -> 0`)

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

fn parse_vec(v: &Value) -> Vec<f32> {
    v.as_array()
        .map(|a| a.iter().map(|x| x.as_f64().unwrap_or(0.0) as f32).collect())
        .unwrap_or_default()
}

fn parse_mat(v: &Value) -> Vec<Vec<f32>> {
    v.as_array()
        .map(|rows| rows.iter().map(parse_vec).collect())
        .unwrap_or_default()
}

pub const ASSET_STATE_DIM: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AccountDrawdownTier {
    Normal,
    Tier1Shrink,
    Tier2ReduceOnly,
    Tier3HardKill,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PortfolioRiskCaps {
    /// Max absolute weight (fraction of equity) for any single symbol (e.g. 0.80 = $160 on $200).
    pub max_symbol_weight: f64,
    /// Per-trade Hard-SL risk budget as fraction of equity (e.g. 0.004 = 0.4%).
    pub target_risk_per_trade_frac: f64,
    /// Max gross leverage `sum(|w_i|)` (e.g. 3.5x equity).
    pub max_gross_leverage: f64,
    /// Max net directional exposure `|sum(w_i)|` (e.g. 1.8x equity).
    pub max_net_exposure: f64,
    /// Max number of non-zero concurrent positions.
    pub max_concurrent: usize,
    /// Minimum meaningful weight below which target rounds cleanly to 0 (deadband to prevent dust churn).
    pub min_active_weight: f64,
    /// Max allowed L1 spread in bps to open/increase exposure.
    pub max_spread_bps: f64,
    /// Per-symbol UTC daily realized loss (USD) to cut max weight in half.
    pub symbol_daily_shrink_usd: f64,
    /// Per-symbol UTC daily realized loss (USD) to halt new exposure.
    pub symbol_daily_halt_usd: f64,
}

impl Default for PortfolioRiskCaps {
    fn default() -> Self {
        Self {
            max_symbol_weight: 0.80,
            target_risk_per_trade_frac: 0.004,
            max_gross_leverage: 3.5,
            max_net_exposure: 1.8,
            max_concurrent: 5,
            min_active_weight: 0.15,
            max_spread_bps: 3.0,
            symbol_daily_shrink_usd: 2.0,
            symbol_daily_halt_usd: 4.0,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct AssetRiskContext {
    pub vol_1m_bps: f64,
    pub spread_bps: f64,
    pub current_weight: f64,
    pub daily_realized_pnl_usd: f64,
}

/// Deterministic hard-risk projection shell.
/// Guarantees every hard portfolio constraint holds for ANY arbitrary `w_raw` (even adversarial `+/-1e6`).
pub fn project_weights_hard_shell(
    w_raw: &[f64],
    ctx: &[AssetRiskContext],
    caps: &PortfolioRiskCaps,
    tier: AccountDrawdownTier,
) -> Vec<f64> {
    let n = w_raw.len().min(ctx.len());
    let mut w = vec![0.0f64; n];
    if n == 0 || tier == AccountDrawdownTier::Tier3HardKill {
        return w;
    }
    let tier_scale = match tier {
        AccountDrawdownTier::Normal => 1.0,
        AccountDrawdownTier::Tier1Shrink => 0.5,
        AccountDrawdownTier::Tier2ReduceOnly => 1.0,
        AccountDrawdownTier::Tier3HardKill => 0.0,
    };

    // 1. Per-symbol hard bounds: spread guard, daily loss throttle, inverse-vol cap, ReduceOnly
    for i in 0..n {
        let mut wi = if w_raw[i].is_finite() {
            w_raw[i].clamp(-1.0, 1.0)
        } else {
            0.0
        };
        let c = ctx[i];
        let cur = c.current_weight;

        // Tier2 ReduceOnly: can only shrink existing exposure toward 0, never open or flip
        if tier == AccountDrawdownTier::Tier2ReduceOnly {
            if cur.abs() < 1e-9 || wi * cur <= 0.0 {
                wi = 0.0;
            } else {
                wi = wi.signum() * wi.abs().min(cur.abs());
            }
            w[i] = wi;
            continue;
        }

        let sym_scale = if caps.symbol_daily_halt_usd > 0.0
            && c.daily_realized_pnl_usd <= -caps.symbol_daily_halt_usd
        {
            0.0
        } else if caps.symbol_daily_shrink_usd > 0.0
            && c.daily_realized_pnl_usd <= -caps.symbol_daily_shrink_usd
        {
            0.5
        } else {
            1.0
        };

        // Block opening/increasing when spread exceeds hygiene threshold
        let increasing_risk = wi.abs() > cur.abs() + 1e-9 || (wi * cur < 0.0 && wi.abs() > 1e-9);
        if increasing_risk && caps.max_spread_bps > 0.0 && c.spread_bps > caps.max_spread_bps {
            wi = if wi * cur > 0.0 { cur } else { 0.0 };
        }

        // Inverse-vol single-symbol ceiling: risk_budget / hard_sl_bps
        let vn = c.vol_1m_bps.clamp(4.0, 60.0);
        let hard_sl_frac = (2.8 * vn).clamp(24.0, 65.0) * 1e-4;
        let vol_cap = if caps.target_risk_per_trade_frac > 0.0 {
            (caps.target_risk_per_trade_frac / hard_sl_frac).min(caps.max_symbol_weight)
        } else {
            caps.max_symbol_weight
        };
        let eff_sym_cap = (vol_cap * tier_scale * sym_scale).max(0.0);
        wi = wi.clamp(-eff_sym_cap, eff_sym_cap);
        if wi.abs() < caps.min_active_weight {
            wi = 0.0;
        }
        w[i] = wi;
    }

    // 2. Top-K concurrent position cap (keep largest |w_i| convictions)
    if caps.max_concurrent > 0 && caps.max_concurrent < n {
        let mut active: Vec<(usize, f64)> = w
            .iter()
            .enumerate()
            .filter(|(_, &v)| v.abs() > 1e-12)
            .map(|(i, &v)| (i, v.abs()))
            .collect();
        if active.len() > caps.max_concurrent {
            active.sort_by(|a, b| b.1.total_cmp(&a.1));
            for &(idx, _) in &active[caps.max_concurrent..] {
                w[idx] = 0.0;
            }
        }
    }

    // 3. Portfolio Net Directional Exposure Cap: |sum(w_i)| <= max_net_exposure
    // Scale down ONLY the dominant side (preserving opposite-side hedges intact!).
    let eff_net_cap = (caps.max_net_exposure * tier_scale).max(0.0);
    let net: f64 = w.iter().sum();
    if net.abs() > eff_net_cap + 1e-12 {
        let dom_sign = net.signum();
        let dom_sum: f64 = w.iter().filter(|&&v| v * dom_sign > 0.0).map(|v| v.abs()).sum();
        let opp_sum: f64 = w.iter().filter(|&&v| v * dom_sign < 0.0).map(|v| v.abs()).sum();
        if dom_sum > 1e-12 {
            let target_dom = (eff_net_cap + opp_sum).max(0.0);
            let scale = (target_dom / dom_sum).clamp(0.0, 1.0);
            for v in &mut w {
                if *v * dom_sign > 0.0 {
                    *v *= scale;
                }
            }
        }
    }

    // 4. Portfolio Gross Leverage Cap: sum(|w_i|) <= max_gross_leverage
    let eff_gross_cap = (caps.max_gross_leverage * tier_scale).max(0.0);
    let gross: f64 = w.iter().map(|v| v.abs()).sum();
    if gross > eff_gross_cap + 1e-12 {
        let scale = eff_gross_cap / gross;
        for v in &mut w {
            *v *= scale;
        }
    }

    w
}

/// Portable artifact exported by `trainer/train_e2e_portfolio_gpu.py`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PortfolioAllocatorBundle {
    pub name: String,
    pub state_dim: usize,
    pub hidden_dim: usize,
    pub unsigned_state_cols: Vec<usize>,
    pub risk_caps: PortfolioRiskCaps,
    pub weights: HashMap<String, Value>,
}

/// Pure-Rust Siamese Sign-Equivariant Cross-Asset Attention Portfolio Head.
/// Bit-exact (< 1e-5) with PyTorch `CrossAssetPortfolioHead`.
pub struct CrossAssetAllocator {
    pub state_dim: usize,
    pub hidden_dim: usize,
    pub unsigned_mask: Vec<bool>,
    pub risk_caps: PortfolioRiskCaps,
    enc_w: Vec<Vec<f32>>,
    enc_b: Vec<f32>,
    q_w: Vec<Vec<f32>>,
    k_w: Vec<Vec<f32>>,
    v_w: Vec<Vec<f32>>,
    out_w: Vec<Vec<f32>>,
    out_b: Vec<f32>,
}

impl CrossAssetAllocator {
    pub fn from_bundle(b: &PortfolioAllocatorBundle) -> Self {
        let mut unsigned_mask = vec![false; b.state_dim];
        for &c in &b.unsigned_state_cols {
            if c < b.state_dim {
                unsigned_mask[c] = true;
            }
        }
        Self {
            state_dim: b.state_dim,
            hidden_dim: b.hidden_dim,
            unsigned_mask,
            risk_caps: b.risk_caps.clone(),
            enc_w: parse_mat(&b.weights["enc.weight"]),
            enc_b: parse_vec(&b.weights["enc.bias"]),
            q_w: parse_mat(&b.weights["q_proj.weight"]),
            k_w: parse_mat(&b.weights["k_proj.weight"]),
            v_w: parse_mat(&b.weights["v_proj.weight"]),
            out_w: parse_mat(&b.weights["out_head.weight"]),
            out_b: parse_vec(&b.weights["out_head.bias"]),
        }
    }

    #[allow(clippy::needless_range_loop)]
    fn forward_branch(&self, states: &[Vec<f32>]) -> Vec<f64> {
        let n = states.len();
        let d = self.hidden_dim;
        if n == 0 {
            return Vec::new();
        }
        // 1. Per-asset encoder: h_i = tanh(enc_w * x_i + enc_b)
        let mut h = vec![vec![0.0f32; d]; n];
        for i in 0..n {
            for j in 0..d {
                let mut acc = self.enc_b[j];
                for c in 0..self.state_dim {
                    acc += self.enc_w[j][c] * states[i][c];
                }
                h[i][j] = acc.tanh();
            }
        }
        // 2. Single-head Cross-Asset Scaled Dot-Product Self-Attention (no bias for clean equivariance)
        let mut q = vec![vec![0.0f32; d]; n];
        let mut k = vec![vec![0.0f32; d]; n];
        let mut v = vec![vec![0.0f32; d]; n];
        for i in 0..n {
            for j in 0..d {
                let (mut sq, mut sk, mut sv) = (0.0f32, 0.0f32, 0.0f32);
                for c in 0..d {
                    let hc = h[i][c];
                    sq += self.q_w[j][c] * hc;
                    sk += self.k_w[j][c] * hc;
                    sv += self.v_w[j][c] * hc;
                }
                q[i][j] = sq;
                k[i][j] = sk;
                v[i][j] = sv;
            }
        }
        let inv_sqrt_d = 1.0f32 / (d as f32).sqrt();
        let mut ctx = vec![vec![0.0f32; d]; n];
        for i in 0..n {
            let mut scores = vec![0.0f32; n];
            let mut max_s = f32::NEG_INFINITY;
            for j in 0..n {
                let mut dot = 0.0f32;
                for c in 0..d {
                    dot += q[i][c] * k[j][c];
                }
                let s = dot * inv_sqrt_d;
                scores[j] = s;
                if s > max_s {
                    max_s = s;
                }
            }
            let mut sum_e = 0.0f32;
            for s in &mut scores {
                *s = (*s - max_s).exp();
                sum_e += *s;
            }
            for j in 0..n {
                let w_ij = scores[j] / sum_e.max(1e-12);
                for c in 0..d {
                    ctx[i][c] += w_ij * v[j][c];
                }
            }
        }
        // 3. Residual concat [h_i, ctx_i] -> tanh scalar raw weight in (-1, 1)
        let mut out = vec![0.0f64; n];
        for i in 0..n {
            let mut acc = self.out_b[0];
            for c in 0..d {
                acc += self.out_w[0][c] * h[i][c] + self.out_w[0][d + c] * ctx[i][c];
            }
            out[i] = acc.tanh() as f64;
        }
        out
    }

    /// Exact Siamese sign-equivariant raw target weights: `forward_raw(-signed) == -forward_raw(+signed)`.
    pub fn forward_raw(&self, states: &[Vec<f32>]) -> Vec<f64> {
        let pos = self.forward_branch(states);
        let flipped: Vec<Vec<f32>> = states
            .iter()
            .map(|row| {
                row.iter()
                    .enumerate()
                    .map(|(c, &v)| if self.unsigned_mask[c] { v } else { -v })
                    .collect()
            })
            .collect();
        let neg = self.forward_branch(&flipped);
        pos.iter()
            .zip(neg.iter())
            .map(|(&p, &n)| 0.5 * (p - n))
            .collect()
    }

    /// Full production call: Siamese DL cross-asset weights -> deterministic hard-risk projection shell.
    pub fn allocate_safe(
        &self,
        states: &[Vec<f32>],
        ctx: &[AssetRiskContext],
        tier: AccountDrawdownTier,
    ) -> Vec<f64> {
        let raw = self.forward_raw(states);
        project_weights_hard_shell(&raw, ctx, &self.risk_caps, tier)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hard_shell_enforces_every_risk_invariant_even_under_adversarial_dl_output() {
        let caps = PortfolioRiskCaps {
            max_symbol_weight: 0.80,
            target_risk_per_trade_frac: 0.004,
            max_gross_leverage: 2.4,
            max_net_exposure: 1.2,
            max_concurrent: 4,
            min_active_weight: 0.10,
            max_spread_bps: 2.5,
            symbol_daily_shrink_usd: 2.0,
            symbol_daily_halt_usd: 4.0,
        };
        // Adversarial DL tries to go +100x long on all 8 assets!
        let w_raw = vec![100.0; 8];
        let ctx = vec![
            AssetRiskContext { vol_1m_bps: 7.0, spread_bps: 1.0, current_weight: 0.0, daily_realized_pnl_usd: 0.0 },
            AssetRiskContext { vol_1m_bps: 10.0, spread_bps: 1.2, current_weight: 0.0, daily_realized_pnl_usd: 0.0 },
            AssetRiskContext { vol_1m_bps: 20.0, spread_bps: 1.5, current_weight: 0.0, daily_realized_pnl_usd: 0.0 },
            AssetRiskContext { vol_1m_bps: 9.0, spread_bps: 5.0, current_weight: 0.0, daily_realized_pnl_usd: 0.0 }, // wide spread -> blocked!
            AssetRiskContext { vol_1m_bps: 8.0, spread_bps: 1.0, current_weight: 0.0, daily_realized_pnl_usd: -4.5 }, // halted!
            AssetRiskContext { vol_1m_bps: 8.0, spread_bps: 1.0, current_weight: 0.0, daily_realized_pnl_usd: -2.5 }, // half throttle
            AssetRiskContext { vol_1m_bps: 12.0, spread_bps: 1.0, current_weight: 0.0, daily_realized_pnl_usd: 0.0 },
            AssetRiskContext { vol_1m_bps: 15.0, spread_bps: 1.0, current_weight: 0.0, daily_realized_pnl_usd: 0.0 },
        ];

        let w = project_weights_hard_shell(&w_raw, &ctx, &caps, AccountDrawdownTier::Normal);
        assert_eq!(w[3], 0.0, "Wide spread symbol must be blocked");
        assert_eq!(w[4], 0.0, "Halted symbol must be blocked");
        let n_active = w.iter().filter(|&&x| x.abs() > 1e-9).count();
        assert!(n_active <= caps.max_concurrent, "Exceeded max_concurrent: {n_active}");
        let gross: f64 = w.iter().map(|x| x.abs()).sum();
        let net: f64 = w.iter().sum();
        assert!(gross <= caps.max_gross_leverage + 1e-9, "Gross {gross} > cap");
        assert!(net.abs() <= caps.max_net_exposure + 1e-9, "Net {net} > cap");

        // Tier3 HardKill must zero EVERY weight unconditionally
        let w_kill = project_weights_hard_shell(&w_raw, &ctx, &caps, AccountDrawdownTier::Tier3HardKill);
        assert!(w_kill.iter().all(|&x| x == 0.0));
    }

    #[test]
    fn hard_shell_preserves_opposite_hedges_when_trimming_net_exposure() {
        let caps = PortfolioRiskCaps {
            max_symbol_weight: 1.0,
            target_risk_per_trade_frac: 0.0, // disable vol cap to isolate net/gross math
            max_gross_leverage: 3.5,
            max_net_exposure: 1.0,
            max_concurrent: 5,
            min_active_weight: 0.05,
            max_spread_bps: 5.0,
            symbol_daily_shrink_usd: 10.0,
            symbol_daily_halt_usd: 20.0,
        };
        // 3 longs (+0.9 each = +2.7) and 1 short (-0.7) -> net = +2.0 > 1.0
        let w_raw = vec![0.9, 0.9, 0.9, -0.7];
        let ctx = vec![AssetRiskContext { vol_1m_bps: 10.0, spread_bps: 1.0, current_weight: 0.0, daily_realized_pnl_usd: 0.0 }; 4];
        let w = project_weights_hard_shell(&w_raw, &ctx, &caps, AccountDrawdownTier::Normal);
        assert!((w[3] - (-0.7)).abs() < 1e-9, "Short hedge must stay intact: {}", w[3]);
        let net: f64 = w.iter().sum();
        assert!((net - 1.0).abs() < 1e-9, "Net must be trimmed to exact cap 1.0, got {net}");
    }

    #[test]
    fn cross_asset_allocator_exact_siamese_sign_equivariance() {
        let mk_mat = |rows: usize, cols: usize, seed: f32| -> Value {
            let m: Vec<Vec<f64>> = (0..rows)
                .map(|r| (0..cols).map(|c| (((r * 13 + c * 7) as f32 + seed).sin() * 0.25) as f64).collect())
                .collect();
            serde_json::json!(m)
        };
        let mk_vec = |len: usize, seed: f32| -> Value {
            let v: Vec<f64> = (0..len).map(|i| (((i * 11) as f32 + seed).cos() * 0.15) as f64).collect();
            serde_json::json!(v)
        };
        let (s_dim, h_dim) = (ASSET_STATE_DIM, 12);
        let mut weights = HashMap::new();
        weights.insert("enc.weight".into(), mk_mat(h_dim, s_dim, 1.0));
        weights.insert("enc.bias".into(), mk_vec(h_dim, 2.0));
        weights.insert("q_proj.weight".into(), mk_mat(h_dim, h_dim, 3.0));
        weights.insert("k_proj.weight".into(), mk_mat(h_dim, h_dim, 4.0));
        weights.insert("v_proj.weight".into(), mk_mat(h_dim, h_dim, 5.0));
        weights.insert("out_head.weight".into(), mk_mat(1, 2 * h_dim, 6.0));
        weights.insert("out_head.bias".into(), mk_vec(1, 7.0));

        // Unsigned columns: [3]=sigma_hat, [4]=vol_1m_z, [5]=spread_z, [7]=upnl_z
        let unsigned = vec![3, 4, 5, 7];
        let bundle = PortfolioAllocatorBundle {
            name: "test_cross_asset".into(),
            state_dim: s_dim,
            hidden_dim: h_dim,
            unsigned_state_cols: unsigned.clone(),
            risk_caps: PortfolioRiskCaps::default(),
            weights,
        };
        let alloc = CrossAssetAllocator::from_bundle(&bundle);
        let states: Vec<Vec<f32>> = (0..5)
            .map(|i| (0..s_dim).map(|c| (((i * 17 + c * 5) as f32) * 0.31).sin()).collect())
            .collect();
        let flipped: Vec<Vec<f32>> = states
            .iter()
            .map(|r| r.iter().enumerate().map(|(c, &v)| if unsigned.contains(&c) { v } else { -v }).collect())
            .collect();
        let w1 = alloc.forward_raw(&states);
        let w2 = alloc.forward_raw(&flipped);
        for i in 0..5 {
            assert!((w1[i] + w2[i]).abs() < 1e-6, "Equivariance fail at {i}: {} vs {}", w1[i], w2[i]);
        }
    }

    #[test]
    fn optional_pytorch_to_rust_bit_exact_parity() {
        let Ok(path) = std::env::var("MONDAY_PORTFOLIO_PARITY_JSON") else {
            return;
        };
        let raw = std::fs::read_to_string(&path).expect("read parity json");
        let v: Value = serde_json::from_str(&raw).expect("parse parity json");
        let bundle: PortfolioAllocatorBundle =
            serde_json::from_value(v["bundle"].clone()).expect("parse bundle");
        let states: Vec<Vec<f32>> =
            serde_json::from_value(v["sample_states"].clone()).expect("parse states");
        let expected: Vec<f64> =
            serde_json::from_value(v["expected_raw_weights"].clone()).expect("parse expected");
        let alloc = CrossAssetAllocator::from_bundle(&bundle);
        let got = alloc.forward_raw(&states);
        assert_eq!(got.len(), expected.len());
        for (i, (&g, &e)) in got.iter().zip(expected.iter()).enumerate() {
            assert!(
                (g - e).abs() < 1e-5,
                "PyTorch-Rust parity mismatch at {i}: got={g}, expected={e}"
            );
        }
    }
}
