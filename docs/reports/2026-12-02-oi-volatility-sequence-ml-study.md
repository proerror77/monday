# Bidirectional OI × Volatility Sequence ML Study (`Ridge`, `GLU-TCN`, `Gated Transformer`)

Date: 2026-12-02 (Asia/Shanghai).

Correction (2026-12-03): November 2026 was not an untouched holdout, and this study scored it
twice. Read "Untouched Sealed Holdout" below as "November, withheld from training". The text and
figures below are unchanged.

| Time (UTC) | Look at November 2026 | Evidence |
| --- | --- | --- |
| 2026-12-02 00:28 | #1450 publishes November as out of sample. It merges at 02:01 as `aa9e73b51` | PR commit `d72d44f23`; [merged report](2026-12-02-binance-vision-oi-altcoin-fast-trend-study.md) |
| 2026-12-02 08:12 | This study publishes its first November scores | PR commit `2260a4b88`; model bundle `79cfda71af5b…`; verification report `3241f63b9992…` |
| 2026-12-02 14:43 | This study publishes its second November scores | PR commit `9650c4a76`; model bundle `e8d5de6546a5…`; verification report `5d7c0f6e0031…` |

Between the two scores, review findings changed the `mae_bps` labels and the portfolio accounting. The
model bundle changed, and the walk-forward result of `gated_transformer_long` (selected) changed from
+20.2 bps to -9.0 bps. This report contains only the second scores. The record does not show that a
November result selected a model, and it cannot exclude that. Do not use these results as evidence
from an untouched or single-use holdout.

Status: Retained negative/diagnostic research record from a one-off, user-directed ad-hoc out-of-boundary run (`2026-08-01` through `2026-11-30`). **Boundary violation & governance notice**: running data preparation on GCP, training on Google Colab, and storing artifacts in GCS deviated from repository `AGENTS.md` and [`deployment/aliyun/research/README.md`](../../deployment/aliyun/research/README.md), which require CEX research preparation, training, verification, settlement, and artifacts to remain inside the ACK/OSS boundary. This document preserves the historical diagnostic observations only; it does **not** establish GCP/Colab/GCS as a verified or admitted Monday research seam, and governed CEX research execution reverts to the canonical ACK/OSS `campaign-freeze -> campaign-finalize -> dispatch submit -> campaign-execute` path unless a separate architecture contract changes that boundary. Implementers of the offline CLI helpers: [`oi_vol_sequence_study.rs`](../../rust_hft/tools/collector/src/oi_vol_sequence_study.rs) and [`binance_vision_oi_study.rs`](../../rust_hft/tools/collector/src/binance_vision_oi_study.rs).

## Summary of Results

We evaluated 40 paired USD-M + Spot USDT altcoins selected strictly on pre-evaluation day `2026-07-31` across 4 calendar months (`2026-08-01` through `2026-11-30`; warmup `2026-07-23..2026-07-31`; **1,404,772** aligned 5m Parquet rows from **10,280** `.CHECKSUM`-verified archives):

1. **Critical Upstream Timestamp Audit (`metrics.create_time` is Bucket Open, Not Bucket Close)**: Inspecting learned linear weights uncovered that Binance Vision `futures/um/daily/metrics` (`00:00:00 .. 23:55:00`) labels each 5-minute snapshot by its **bucket start (`open_time_ms`)**, with `sum_open_interest_value / sum_open_interest` matching `kline[create_time].close` (`0.59–1.43 bps` mean absolute difference vs `19.8–22.9 bps` against `kline[create_time - 5m].close`). Treating `create_time` as instant availability leaks 1 bar (`5m`) of future OI and mark price, creating an illusory `+54.5..+84.4 bps/trade` (`+24.8%..+28.8%/month`) backtest edge. [`parse_metrics_5m_csv`](../../rust_hft/tools/collector/src/binance_vision_oi_study.rs) now enforces `available_time_ms = bucket_open_ms + 300_000`.
2. **Zero-Fit Label-Mass Diagnosis After Enforcing `create_time + 5m` Causality**: Across **29,533** Development (`Aug–Oct`) Volatility × OI candidate sequences (`17,005` Long, `12,528` Short) with stop-truncated `mae_bps`, unconditional post-cost (`20 bps` Taker round-trip, gap-aware `2.0x ATR_15m` stop) mean net returns are **-21.36 bps** (`Long 2h`, `36.2%` win rate) and **-24.40 bps** (`Short 2h`, `36.3%` win rate). Most forced-liquidation price displacement occurs *inside* the `[T, T + 5m)` bar before the 5-minute public `metrics` snapshot closes.
3. **Purged Walk-Forward (`Sep + Oct` OOS) vs. Untouched Sealed Holdout (`Nov 2026`)**:
   - In 2-fold Expanding Purged Walk-Forward (`Aug -> Sep`, `Aug+Sep -> Oct`, `4h` embargo, 3-seed `[7, 11, 19]` ensembles), **`CausalGatedTransformer` (`Long 2h` Sniper)** was the only neural tier to achieve positive Walk-Forward OOS EV (**+18.1 bps**, `PF = 1.37`, `N = 61`, `54.1%` win rate), while `Ridge` (`-19.6..-57.4 bps`) and `CausalGluTcn` (`-32.3..-53.1 bps`) stayed negative.
   - On the untouched November Sealed Holdout (`9,312` sequences, withheld from training), `gated_transformer_long` failed to hold positive single-trade EV (`-46.8 bps` Selected, `N = 211`), and all hand-crafted rule baselines were negative (`R1_CoiledBreakoutLong` `-38.7 bps`, `R2_BasisSqueezeLong` `-37.4 bps`, `R3_B19_ShortCascade` `-9.3 bps`).
   - Under chronological 4-slot inverse-volatility portfolio accounting (`open_notional <= current_equity`, `20 bps` cost, closed-trade realized equity drawdown), **`P_glu_tcn_Bidirectional_Sniper_Risk50bp_Cap4`** finished positive (**+3.08%**, `Realized MaxDD = 0.87%`, `64.7%` win rate, `34` trades) and **`P_gated_transformer_Bidirectional_Selected_Risk35bp_Cap4`** finished near flat (**-0.21%**, `Realized MaxDD = 3.55%`, `98` trades), outperforming the fixed `B19` rule (**-8.00%**, `Realized MaxDD = 8.00%`). Because unfiltered single-trade EV remained negative and `P_glu_tcn` executed only `34` non-overlapping trades, this does not clear promotion-grade standalone Taker profitability.

---

## 1. Diagnostic Setup (Out-of-Boundary Ad-Hoc Execution; Canonical Seam Remains ACK/OSS)

> **Governance note**: The GCP/Colab/GCS execution recorded below violated the ACK-only CEX boundary in `AGENTS.md` (`deployment/aliyun/research/README.md`) and is retained strictly as historical negative/diagnostic evidence. Subsequent governed CEX Campaign runs must execute within the prescribed ACK/OSS boundary.

- **Offline Sequence & Parquet Materialization**: [`oi_vol_sequence_study.rs`](../../rust_hft/tools/collector/src/oi_vol_sequence_study.rs) materializes `[T = 64, C = 22]` gap-free 5-minute causal tensors (`5h20m` lookback, truncating bar `mae_bps` at the executable stop fill price whenever a stop triggers) plus Zstd-compressed Apache Parquet tables (`aligned_5m_panel.parquet`, `dev_sequences_meta.parquet`, `sealed_sequences_meta.parquet`).
- **Model Families (Fixed 3-Seed `[7, 11, 19]` Ensembles)**:
  - `M1 Ridge`: Standardized 94-feature multi-horizon summary + 6 explicit OI × Volatility interaction terms.
  - `M2 CausalGluTcn`: 5 causal `kernel=3` dilated layers (`d = 1, 2, 4, 8, 16`, 63-bar receptive field) with Volatility × OI GLU gating and 3 volatility-normalized heads (`edge_r`, `mae_atr`, `p_win`).
  - `M3 CausalGatedTransformer`: Causal `Conv1d` stem + 2 multi-head causal self-attention blocks (`4` heads, `d_model = 32`) + Volatility × OI GLU feed-forward blocks.
- **Per-Model Pure-Rust Float Parity & Holdout Isolation**: `sealed_holdout.seqbin` (`2026-11-01T04:00Z .. 2026-11-30`) was withheld from training. Before scoring holdout rows, [`verify_frozen_bundle_on_sealed_holdout`](../../rust_hft/tools/collector/src/oi_vol_sequence_study.rs) requires every model in the bundle to pass at least one float32 reference parity check (`12` vectors across all `6` models, `max_abs_diff = 2.38e-7 < 1e-4`).

---

## 2. Empirical Tables (Strict `create_time + 5m` PIT Alignment & Stop-Truncated `mae_bps`)

### 2.1 Development Expanding Purged Walk-Forward (`Sep + Oct 2026` OOS, Net of `20 bps`)

| Model | Side | Hold | Selected `N` | Selected Win% | Selected PF | Selected EV @20bp | Sniper `N` | Sniper EV @20bp |
| --- | :---: | :---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `ridge_long` | LONG | 2h | 1,090 | 39.4% | 0.75 | -21.9 bps | 837 | -19.6 bps |
| `ridge_short` | SHORT | 2h | 208 | 34.1% | 0.46 | -57.4 bps | 154 | -55.4 bps |
| `glu_tcn_long` | LONG | 4h | 53 | 32.1% | 0.63 | -39.2 bps | 39 | -32.3 bps |
| `glu_tcn_short` | SHORT | 2h | 112 | 39.3% | 0.56 | -53.1 bps | 89 | -48.7 bps |
| `gated_transformer_long` | LONG | 2h | 102 | 43.1% | 0.84 | -9.0 bps | 61 | **+18.1 bps** |
| `gated_transformer_short` | SHORT | 2h | 226 | 41.2% | 0.57 | -41.4 bps | 162 | -37.1 bps |

### 2.2 Untouched Sealed Holdout (`2026-11-01 .. 2026-11-30`, Net of `20 bps` & `30 bps`)

| Policy | Side | Hold | Trades | Win% @20bp | PF @20bp | Net EV @20bp | Net EV @30bp |
| --- | :---: | :---: | ---: | ---: | ---: | ---: | ---: |
| `R0_Stage1_AllLong_2h` | LONG | 2h | 5,232 | 34.2% | 0.56 | -28.6 bps | -38.6 bps |
| `R0_Stage1_AllShort_2h` | SHORT | 2h | 4,080 | 41.0% | 0.77 | -14.2 bps | -24.2 bps |
| `R1_Rule_CoiledBreakoutLong_2h` | LONG | 2h | 263 | 28.1% | 0.42 | -38.7 bps | -48.7 bps |
| `R2_Rule_BasisSqueezeLong_2h` | LONG | 2h | 53 | 39.6% | 0.58 | -37.4 bps | -47.4 bps |
| `R3_Rule_B19_ShortCascade_2h` | SHORT | 2h | 264 | 38.3% | 0.87 | -9.3 bps | -19.3 bps |
| `ridge_short::selected` | SHORT | 2h | 30 | 53.3% | 1.30 | +14.7 bps | +4.7 bps |
| `glu_tcn_long::sniper` | LONG | 4h | 82 | 36.6% | 0.50 | -43.7 bps | -53.7 bps |
| `glu_tcn_short::selected` | SHORT | 2h | 2 | 0.0% | 0.00 | -16.6 bps | -26.6 bps |
| `gated_transformer_long::selected` | LONG | 2h | 211 | 38.9% | 0.45 | -46.8 bps | -56.8 bps |
| `gated_transformer_short::sniper` | SHORT | 2h | 16 | 68.8% | 0.85 | -18.6 bps | -28.6 bps |

### 2.3 Chronological 4-Slot Unlevered Portfolio Comparison (`2026-11` Sealed Holdout, Realized-Equity Drawdown)

Remaining capacity at entry is bounded by `max(0, current_equity - open_locked_notional)` so total open locked notional never exceeds current realized equity; `Realized MaxDD` and `Ret / RealDD` measure closed-trade realized equity at settlement timestamps (not intra-bar unrealized mark-to-market):

| Portfolio | Exec | Long | Short | Win% | Net Return | Realized MaxDD | Ret / RealDD | Avg Weight |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `P0_Rule_B19_ShortOnly_InvATR35bp_Cap4` | 206 | 0 | 206 | 37.9% | -8.00% | 8.00% | -1.00 | 21.9% |
| `P_ridge_Bidirectional_Selected_Risk35bp_Cap4` | 151 | 126 | 25 | 40.4% | -4.08% | 5.82% | -0.70 | 15.8% |
| `P_glu_tcn_Bidirectional_Selected_Risk35bp_Cap4` | 38 | 38 | 0 | 57.9% | +1.17% | 1.42% | +0.83 | 19.0% |
| `P_glu_tcn_Bidirectional_Sniper_Risk50bp_Cap4` | 34 | 34 | 0 | **64.7%** | **+3.08%** | **0.87%** | **+3.54** | 22.9% |
| `P_gated_transformer_Bidirectional_Selected_Risk35bp_Cap4` | 98 | 82 | 16 | 50.0% | -0.21% | 3.55% | -0.06 | 18.1% |

---

## 3. Next Hypothesis Decision, Governance Restoration & Historical Digests

- **Next Outer-Loop Hypothesis**: 5-minute public `metrics` snapshots arrive after intra-bar forced liquidations have already repriced the candle close. Advancing OI + Volatility trend capture requires **sub-minute real-time acquisition (`1s–5s` WebSocket `@forceOrder` liquidation tape + L2 book imbalance + high-cadence open-interest polling)** rather than adding deeper neural architectures on 5-minute bar closes.
- **Governance Restoration**: All subsequent governed CEX research preparation, training, verification, settlement, and evidence storage must return to the canonical ACK/OSS boundary (`mission campaign-freeze -> campaign-finalize -> dispatch submit -> campaign-execute`) per `AGENTS.md` and [`deployment/aliyun/research/README.md`](../../deployment/aliyun/research/README.md).
- **Historical Ad-Hoc Run Digests (Retained Diagnostic Record Only; Non-Admitted Outside ACK/OSS, `gs://monday-oi-research-2026/oi-vol-study-pit-v2/`)**:
  - `manifest_sha256`: `bbf9d05635f72f973abcda1dad6aa0e8e55f8c1053d731dcf358ffb075f921a1`
  - `collection_manifest.json`: `d18b733b66add3b7eaf35447a60c0a6e51f618ca306346be8784859b082358e4`
  - `seq_export_manifest.json`: `ae97fcbb0fa497f683fe29f5db547eb06e531897469f6c0cbe6f00b8670df144`
  - `aligned_5m_panel.parquet`: `c0762f446adcd4733b95a60ac79edc9d322f91a2d13828812ba4d3bc1c8301a3`
  - `dev_pre_holdout.seqbin`: `fcef13aed638090dec7a76ff4ee593149209e72e8a29d944cd9053718ec5e654`
  - `sealed_holdout.seqbin`: `0888fb6727ed6184ee94f32f9b23c285d465b3a8df9953bf83ad5fbe568580d3`
  - `frozen_seq_bundle_v1.json.gz`: `e8d5de6546a50a9644e348b2f09ba03f0d1831553ed6766c11f9338ef53615e9`
  - `sealed_verification_report.json`: `5d7c0f6e003125a448af0ae4b621893785399f7e26d28b5e15dabcd6b8281ec5`
