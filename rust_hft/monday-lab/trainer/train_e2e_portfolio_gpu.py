#!/usr/bin/env python3
"""
Monday Lite v4.0 End-to-End Differentiable DL Cross-Asset Portfolio Allocator Trainer.

Architecture (PyTorch GPU -> Pure-Rust `monday_lab::portfolio::CrossAssetAllocator` + Hard Safety Shell):
  1. Per-asset state vector (D=8):
       [0] mu_hat          (signed: expected vol-normalized return from MS-ConvGRU)
       [1] tb_edge         (signed: p_long - p_short from 300s Triple-Barrier head)
       [2] flow_imbalance  (signed: cross-venue short-horizon flow / lead signal)
       [3] sigma_hat       (unsigned: forward downside risk / predicted tail volatility)
       [4] vol_1m_z        (unsigned: realized 1m volatility z-score)
       [5] spread_z        (unsigned: L1 bid-ask spread / regime ratio)
       [6] current_weight  (signed: existing portfolio weight w_{i, t-1})
       [7] upnl_z          (unsigned: normalized unrealized drawdown / hold fatigue)
  2. Siamese Sign-Equivariant Cross-Asset Self-Attention Head:
       - Competes scarce margin across all N symbols simultaneously (natural long/short pair hedging!).
       - Guaranteed exact equivariance: `alloc(-signed, unsigned) == -alloc(+signed, unsigned)`.
  3. Differentiable Smooth Gross/Net Projection + End-to-End Portfolio Loss:
       L = -NetSharpe(w * r - c * |dw|) + lambda_cvar * CVaR_95(net_pnl) + lambda_turn * E[|dw|]
     Trained end-to-end by backpropagation (low variance, no unstable RL policy gradients!).
  4. At inference in Rust (`monday_lab::portfolio`), raw weights pass through `project_weights_hard_shell`
     so black-box neural weights can NEVER violate single-symbol, spread, concurrent, net, gross, or Tier 1-3 caps.
"""

import argparse
import json
import math
import os
import sys

import numpy as np
import torch
import torch.nn as nn
import torch.nn.functional as F

ASSET_STATE_DIM = 8
UNSIGNED_STATE_COLS = (3, 4, 5, 7)


class CrossAssetPortfolioHead(nn.Module):
    """Exact PyTorch twin of Pure-Rust `monday_lab::portfolio::CrossAssetAllocator`."""

    def __init__(self, state_dim: int = ASSET_STATE_DIM, hidden_dim: int = 16, unsigned_cols=UNSIGNED_STATE_COLS):
        super().__init__()
        self.state_dim = state_dim
        self.hidden_dim = hidden_dim
        self.unsigned_cols = tuple(sorted(set(int(c) for c in unsigned_cols)))
        self.enc = nn.Linear(state_dim, hidden_dim)
        self.q_proj = nn.Linear(hidden_dim, hidden_dim, bias=False)
        self.k_proj = nn.Linear(hidden_dim, hidden_dim, bias=False)
        self.v_proj = nn.Linear(hidden_dim, hidden_dim, bias=False)
        self.out_head = nn.Linear(2 * hidden_dim, 1)

        sign = torch.full((1, 1, state_dim), -1.0, dtype=torch.float32)
        for c in self.unsigned_cols:
            sign[0, 0, c] = 1.0
        self.register_buffer("sign_mask", sign)

    def _branch(self, x: torch.Tensor) -> torch.Tensor:
        # x: [B, N, state_dim]
        h = torch.tanh(self.enc(x))
        q = self.q_proj(h)
        k = self.k_proj(h)
        v = self.v_proj(h)
        attn_scores = torch.matmul(q, k.transpose(-2, -1)) / math.sqrt(self.hidden_dim)
        attn_w = torch.softmax(attn_scores, dim=-1)
        ctx = torch.matmul(attn_w, v)
        cat = torch.cat([h, ctx], dim=-1)
        return torch.tanh(self.out_head(cat)).squeeze(-1)  # [B, N] in (-1, 1)

    def forward(self, x: torch.Tensor) -> torch.Tensor:
        pos = self._branch(x)
        neg = self._branch(x * self.sign_mask)
        return 0.5 * (pos - neg)

    def export_weights(self) -> dict:
        return {
            "enc.weight": self.enc.weight.detach().cpu().float().tolist(),
            "enc.bias": self.enc.bias.detach().cpu().float().tolist(),
            "q_proj.weight": self.q_proj.weight.detach().cpu().float().tolist(),
            "k_proj.weight": self.k_proj.weight.detach().cpu().float().tolist(),
            "v_proj.weight": self.v_proj.weight.detach().cpu().float().tolist(),
            "out_head.weight": self.out_head.weight.detach().cpu().float().tolist(),
            "out_head.bias": self.out_head.bias.detach().cpu().float().tolist(),
        }


def smooth_risk_project(
    w_raw: torch.Tensor,
    vol_1m_bps: torch.Tensor,
    spread_ok: torch.Tensor,
    max_symbol_weight: float = 0.80,
    target_risk_frac: float = 0.004,
    max_net_exposure: float = 1.8,
    max_gross_leverage: float = 3.5,
) -> torch.Tensor:
    """
    Differentiable training-time mirror of `project_weights_hard_shell`.
    Preserves clean gradients while enforcing inverse-vol, spread, net directional, and gross caps.
    """
    hard_sl_frac = torch.clamp(2.8 * torch.clamp(vol_1m_bps, 4.0, 60.0), 24.0, 65.0) * 1e-4
    vol_cap = torch.minimum(
        target_risk_frac / hard_sl_frac,
        torch.full_like(hard_sl_frac, max_symbol_weight),
    )
    # 1. Per-symbol inverse-vol scaling & spread mask
    w = w_raw * vol_cap * spread_ok

    # 2. Net directional exposure damping (dominant side only, preserving opposite-side hedges!)
    net = w.sum(dim=-1, keepdim=True)
    dom_sign = torch.sign(net)
    is_dom = (w * dom_sign) > 0.0
    dom_sum = torch.where(is_dom, w.abs(), torch.zeros_like(w)).sum(dim=-1, keepdim=True)
    opp_sum = torch.where(~is_dom, w.abs(), torch.zeros_like(w)).sum(dim=-1, keepdim=True)
    target_dom = torch.clamp(max_net_exposure + opp_sum, min=0.0)
    net_scale = torch.clamp(target_dom / (dom_sum + 1e-6), max=1.0)
    w = torch.where(is_dom & (net.abs() > max_net_exposure), w * net_scale, w)

    # 3. Gross leverage scaling
    gross = w.abs().sum(dim=-1, keepdim=True)
    gross_scale = torch.clamp(max_gross_leverage / (gross + 1e-6), max=1.0)
    return w * gross_scale


def e2e_net_sharpe_cvar_loss(
    w_seq: torch.Tensor,
    fwd_ret_frac: torch.Tensor,
    fee_bps: float = 2.0,
    slip_bps: float = 0.5,
    lambda_cvar: float = 1.5,
    lambda_turn: float = 0.25,
    cvar_alpha: float = 0.05,
):
    """
    End-to-end differentiable portfolio objective over trajectory [B, T, N]:
      - w_seq: target portfolio weights [B, T, N]
      - fwd_ret_frac: realized step forward returns [B, T, N] (fractional, e.g. 0.001 = 10 bps)
    """
    w_prev = torch.cat([torch.zeros_like(w_seq[:, :1, :]), w_seq[:, :-1, :]], dim=1)
    dw = (w_seq - w_prev).abs()
    cost_rate = (fee_bps + slip_bps) * 1e-4

    gross_pnl = (w_seq * fwd_ret_frac).sum(dim=-1)  # [B, T]
    tx_cost = (dw * cost_rate).sum(dim=-1)          # [B, T]
    net_pnl = gross_pnl - tx_cost                   # [B, T]

    flat_pnl = net_pnl.reshape(-1)
    mean_pnl = flat_pnl.mean()
    std_pnl = torch.sqrt(flat_pnl.var(unbiased=False) + 1e-9)
    sharpe = mean_pnl / std_pnl

    # Differentiable CVaR at worst alpha quantile (e.g., worst 5% steps)
    k = max(1, int(flat_pnl.numel() * cvar_alpha))
    worst_k, _ = torch.topk(-flat_pnl, k=k, largest=True)
    cvar_loss = F.relu(worst_k.mean()) * 100.0  # scaled to bps-comparable magnitude

    turn_pen = dw.sum(dim=-1).mean()
    total_loss = -sharpe + lambda_cvar * cvar_loss + lambda_turn * turn_pen
    stats = {
        "sharpe": float(sharpe.detach().cpu().item()),
        "mean_net_bps": float((mean_pnl * 10_000.0).detach().cpu().item()),
        "cvar_95_bps": float((worst_k.mean() * 10_000.0).detach().cpu().item()),
        "mean_turnover": float(turn_pen.detach().cpu().item()),
        "mean_gross": float(w_seq.abs().sum(dim=-1).mean().detach().cpu().item()),
        "mean_abs_net": float(w_seq.sum(dim=-1).abs().mean().detach().cpu().item()),
    }
    return total_loss, stats


def run_self_test(export_parity_json: str | None = None):
    """Proves Siamese equivariance, clean gradient flow, NetSharpe/CVaR convergence, and optional Rust parity dump."""
    torch.manual_seed(42)
    np.random.seed(42)
    device = torch.device("cuda" if torch.cuda.is_available() else "cpu")

    model = CrossAssetPortfolioHead(state_dim=ASSET_STATE_DIM, hidden_dim=16).to(device)

    # 1. Exact Siamese sign equivariance check
    x_test = torch.randn(4, 12, ASSET_STATE_DIM, device=device)
    x_flip = x_test * model.sign_mask
    with torch.no_grad():
        w_pos = model(x_test)
        w_neg = model(x_flip)
        eq_err = float((w_pos + w_neg).abs().max().item())
    assert eq_err < 1e-6, f"Siamese sign equivariance violated: {eq_err}"

    # 2. Synthetic multi-asset regime with 4 bps round-trip fee, correlated crash, and high-vol junk outlier
    B, T, N = 16, 48, 12
    true_alpha = torch.randn(B, T, N, device=device) * 0.0012  # ~12 bps true signal
    mkt_factor = torch.randn(B, T, 1, device=device) * 0.0020  # correlated BTC market shock
    vol_1m = torch.linspace(6.0, 28.0, N, device=device).view(1, 1, N).expand(B, T, N)
    spread_ok = torch.ones(B, T, N, device=device)
    spread_ok[:, :, -2:] = 0.0  # last 2 assets represent wide-spread illiquid coins

    # Realized return: true alpha + correlated market shock + noise proportional to vol
    fwd_ret = true_alpha + 0.8 * mkt_factor + torch.randn(B, T, N, device=device) * (vol_1m * 1e-4)
    # Construct observable per-asset features (noisy mu_hat, tb_edge, flow, vol, spread)
    mu_obs = (true_alpha / (vol_1m * 1e-4)) + 0.35 * torch.randn(B, T, N, device=device)
    tb_obs = torch.tanh(0.8 * mu_obs)
    flow_obs = 0.6 * mu_obs + 0.4 * torch.randn(B, T, N, device=device)
    sigma_obs = (vol_1m / 15.0)
    vol_z = (vol_1m - 14.0) / 8.0
    sp_z = torch.where(spread_ok > 0.5, torch.full_like(vol_z, -0.5), torch.full_like(vol_z, 3.0))

    opt = torch.optim.AdamW(model.parameters(), lr=3e-3, weight_decay=1e-2)
    init_stats = None
    final_stats = None
    for step in range(1, 36):
        opt.zero_grad()
        w_cur = torch.zeros(B, N, device=device)
        w_list = []
        for t in range(T):
            st = torch.stack(
                [
                    mu_obs[:, t, :],
                    tb_obs[:, t, :],
                    flow_obs[:, t, :],
                    sigma_obs[:, t, :],
                    vol_z[:, t, :],
                    sp_z[:, t, :],
                    w_cur.detach(),  # detached inventory context for stable truncated BPTT
                    torch.zeros_like(w_cur),
                ],
                dim=-1,
            )
            w_raw = model(st)
            w_t = smooth_risk_project(w_raw, vol_1m[:, t, :], spread_ok[:, t, :])
            w_list.append(w_t)
            w_cur = w_t
        w_seq = torch.stack(w_list, dim=1)
        loss, stats = e2e_net_sharpe_cvar_loss(w_seq, fwd_ret, fee_bps=2.0, slip_bps=0.5)
        loss.backward()
        grad_norm = float(torch.nn.utils.clip_grad_norm_(model.parameters(), 2.0).item())
        assert math.isfinite(grad_norm) and grad_norm > 0.0, f"Bad grad norm: {grad_norm}"
        opt.step()
        if step == 1:
            init_stats = stats
        final_stats = stats

    print(
        f"[E2E SELF-TEST PASS] eq_err={eq_err:.2e} | "
        f"step1_sharpe={init_stats['sharpe']:+.3f} ({init_stats['mean_net_bps']:+.2f}bp) -> "
        f"step35_sharpe={final_stats['sharpe']:+.3f} ({final_stats['mean_net_bps']:+.2f}bp) | "
        f"gross={final_stats['mean_gross']:.2f} | abs_net={final_stats['mean_abs_net']:.2f}"
    )
    assert final_stats["sharpe"] > init_stats["sharpe"] + 0.10, "E2E allocator failed to improve Net Sharpe!"

    if export_parity_json:
        model.eval()
        sample_in = torch.randn(1, 6, ASSET_STATE_DIM, device=device)
        with torch.no_grad():
            sample_out = model(sample_in)[0].cpu().tolist()
        payload = {
            "bundle": {
                "name": "parity_test_cross_asset_v4",
                "state_dim": ASSET_STATE_DIM,
                "hidden_dim": model.hidden_dim,
                "unsigned_state_cols": list(model.unsigned_cols),
                "risk_caps": {
                    "max_symbol_weight": 0.80,
                    "target_risk_per_trade_frac": 0.004,
                    "max_gross_leverage": 3.5,
                    "max_net_exposure": 1.8,
                    "max_concurrent": 5,
                    "min_active_weight": 0.15,
                    "max_spread_bps": 3.0,
                    "symbol_daily_shrink_usd": 2.0,
                    "symbol_daily_halt_usd": 4.0,
                },
                "weights": model.export_weights(),
            },
            "sample_states": sample_in[0].cpu().tolist(),
            "expected_raw_weights": sample_out,
        }
        with open(export_parity_json, "w", encoding="utf-8") as f:
            json.dump(payload, f)
        print(f"[PARITY DUMPED] {export_parity_json}")


def main():
    ap = argparse.ArgumentParser(description="Monday Lite v4.0 E2E Differentiable Cross-Asset Portfolio Trainer")
    ap.add_argument("--self-test", action="store_true", help="Run equivariance, gradient-flow, and convergence self-test")
    ap.add_argument("--export-parity-json", type=str, default=None, help="Dump PyTorch weights + sample output for Rust parity check")
    args = ap.parse_args()
    if args.self_test:
        run_self_test(args.export_parity_json)
    else:
        print("Use --self-test for local contract verification, or supply aligned multi-asset v3.5/v4.0 dual-L2 panel on Colab GPU.")


if __name__ == "__main__":
    main()
