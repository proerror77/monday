# Bidirectional OI × Volatility Sequence ML Study (`Ridge`, `GLU-TCN`, `Gated Transformer`)

Date: 2026-12-02 (Asia/Shanghai).

Status: Verified 4-month (`2026-08-01` through `2026-11-30`) point-in-time sequence study executed across GCP Tokyo Compute Engine (`monday-gcp-lab`), Google Cloud Storage (`gs://monday-oi-research-2026/oi-vol-study-pit-v2/`), and Google Colab NVIDIA L4 GPU, with pure-Rust float parity verification (`max_abs_diff = 4.33e-5`) and untouched November Sealed Holdout replay. Implementers: [`oi_vol_sequence_study.rs`](../../rust_hft/tools/collector/src/oi_vol_sequence_study.rs) and [`binance_vision_oi_study.rs`](../../rust_hft/tools/collector/src/binance_vision_oi_study.rs). This is a retained negative/diagnostic research record, not a Campaign promotion or live deployment authorization.

## Summary of Results

We evaluated 40 paired USD-M + Spot USDT altcoins selected strictly on pre-evaluation day `2026-07-31` across 4 calendar months (`2026-08-01` through `2026-11-30`; warmup `2026-07-23..2026-07-31`; **1,404,772** aligned 5m Parquet rows from **10,280** `.CHECKSUM`-verified archives):

1. **Critical Upstream Timestamp Audit (`metrics.create_time` is Bucket Open, Not Bucket Close)**: Inspecting learned linear weights uncovered that Binance Vision `futures/um/daily/metrics` (`00:00:00 .. 23:55:00`) labels each 5-minute snapshot by its **bucket start (`open_time_ms`)**, with `sum_open_interest_value / sum_open_interest` matching `kline[create_time].close` (`0.59–1.43 bps` mean absolute difference vs `19.8–22.9 bps` against `kline[create_time - 5m].close`). Treating `create_time` as instant availability leaks 1 bar (`5m`) of future OI and mark price, creating an illusory `+54.5..+84.4 bps/trade` (`+24.8%..+28.8%/month`) backtest edge. [`parse_metrics_5m_csv`](../../rust_hft/tools/collector/src/binance_vision_oi_study.rs) now enforces `available_time_ms = bucket_open_ms + 300_000`.
2. **Zero-Fit Label-Mass Diagnosis After Enforcing `create_time + 5m` Causality**: Across **29,533** Development (`Aug–Oct`) Volatility × OI candidate sequences (`17,005` Long, `12,528` Short), unconditional post-cost (`20 bps` Taker round-trip, gap-aware `2.0x ATR_15m` stop) mean net returns are **-21.36 bps** (`Long 2h`, `36.2%` win rate) and **-24.40 bps** (`Short 2h`, `36.3%` win rate). Most forced-liquidation price displacement occurs *inside* the `[T, T + 5m)` bar before the 5-minute public `metrics` snapshot closes.
3. **Purged Walk-Forward (`Sep + Oct` OOS) vs. Untouched Sealed Holdout (`Nov 2026`)**:
   - In 2-fold Expanding Purged Walk-Forward (`Aug -> Sep`, `Aug+Sep -> Oct`, `4h` embargo, 3-seed `[7, 11, 19]` ensembles), **`CausalGatedTransformer` (`Long 2h`)** was the only architecture to achieve positive Walk-Forward OOS EV (**+20.2 bps**, `PF = 1.41`, `N = 104`; Sniper **+23.2 bps**, `PF = 1.43`, `N = 79`), while `Ridge` (`-18.8..-57.4 bps`) and `CausalGluTcn` (`-52.3..-91.6 bps`) stayed negative.
   - On the untouched November Sealed Holdout (`9,312` sequences, never uploaded to Colab), `gated_transformer_long` failed to hold positive single-trade EV (`-43.7 bps`, `N = 242`), and all hand-crafted rule baselines were negative (`R1_CoiledBreakoutLong` `-38.7 bps`, `R2_BasisSqueezeLong` `-37.4 bps`, `R3_B19_ShortCascade` `-9.3 bps`).
   - Under chronological 4-slot inverse-volatility portfolio accounting (`<= 1.0x` gross exposure, `20 bps` cost), **`P_glu_tcn_Bidirectional_Sniper_Risk50bp_Cap4`** finished slightly positive (**+1.52%**, `MaxDD = 3.15%`, `48.3%` win rate, `89` trades: `25 Long + 64 Short`) and **`P_gated_transformer_Bidirectional_Selected_Risk35bp_Cap4`** finished near flat (**-0.68%**, `MaxDD = 4.21%`), outperforming the fixed `B19` rule (**-8.00%**, `MaxDD = 8.00%`), but did not clear promotion-grade standalone Taker profitability.

---

## 1. Architecture and Cloud Execution Seam

- **Data & Parquet Layer (`monday-gcp-lab`, `asia-northeast1-b` -> `gs://monday-oi-research-2026`)**: Rust materializes `[T = 64, C = 22]` gap-free 5-minute causal tensors (`5h20m` lookback) plus Zstd-compressed Apache Parquet tables (`aligned_5m_panel.parquet`, `dev_sequences_meta.parquet`, `sealed_sequences_meta.parquet`) queryable directly via DuckDB without a resident database server.
- **Model Families (Colab NVIDIA L4 GPU, Fixed 3-Seed `[7, 11, 19]` Ensembles)**:
  - `M1 Ridge`: Standardized 94-feature multi-horizon summary + 6 explicit OI × Volatility interaction terms.
  - `M2 CausalGluTcn`: 5 causal `kernel=3` dilated layers (`d = 1, 2, 4, 8, 16`, 63-bar receptive field) with Volatility × OI GLU gating and 3 volatility-normalized heads (`edge_r`, `mae_atr`, `p_win`).
  - `M3 CausalGatedTransformer`: Causal `Conv1d` stem + 2 multi-head causal self-attention blocks (`4` heads, `d_model = 32`) + Volatility × OI GLU feed-forward blocks.
- **Pure-Rust Float Parity & Holdout Isolation**: `sealed_holdout.seqbin` (`2026-11-01T04:00Z .. 2026-11-30`) remained exclusively on the verification host. Before scoring holdout rows, [`verify_frozen_bundle_on_sealed_holdout`](../../rust_hft/tools/collector/src/oi_vol_sequence_study.rs) verified all 12 embedded float32 parity vectors (`max_abs_diff = 0.0000433 < 1e-4`).

---

## 2. Empirical Tables (Strict `create_time + 5m` PIT Alignment)

### 2.1 Development Expanding Purged Walk-Forward (`Sep + Oct 2026` OOS, Net of `20 bps`)

| Model | Side | Hold | Selected `N` | Selected Win% | Selected PF | Selected EV @20bp | Sniper `N` | Sniper EV @20bp |
| --- | :---: | :---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `ridge_long` | LONG | 2h | 1,090 | 39.4% | 0.75 | -21.9 bps | 835 | -18.8 bps |
| `ridge_short` | SHORT | 2h | 208 | 34.1% | 0.46 | -57.4 bps | 154 | -55.4 bps |
| `glu_tcn_long` | LONG | 4h | 51 | 31.4% | 0.57 | -53.6 bps | 36 | -52.3 bps |
| `glu_tcn_short` | SHORT | 2h | 55 | 38.2% | 0.55 | -63.1 bps | 46 | -91.6 bps |
| `gated_transformer_long` | LONG | 2h | 104 | **51.9%** | **1.41** | **+20.2 bps** | 79 | **+23.2 bps** |
| `gated_transformer_short` | SHORT | 2h | 14 | 50.0% | 0.35 | -100.9 bps | 9 | -146.3 bps |

### 2.2 Untouched Sealed Holdout (`2026-11-01 .. 2026-11-30`, Net of `20 bps` & `30 bps`)

| Policy | Side | Hold | Trades | Win% @20bp | PF @20bp | Net EV @20bp | Net EV @30bp |
| --- | :---: | :---: | ---: | ---: | ---: | ---: | ---: |
| `R0_Stage1_AllLong_2h` | LONG | 2h | 5,232 | 34.2% | 0.56 | -28.6 bps | -38.6 bps |
| `R0_Stage1_AllShort_2h` | SHORT | 2h | 4,080 | 41.0% | 0.77 | -14.2 bps | -24.2 bps |
| `R1_Rule_CoiledBreakoutLong_2h` | LONG | 2h | 263 | 28.1% | 0.42 | -38.7 bps | -48.7 bps |
| `R2_Rule_BasisSqueezeLong_2h` | LONG | 2h | 53 | 39.6% | 0.58 | -37.4 bps | -47.4 bps |
| `R3_Rule_B19_ShortCascade_2h` | SHORT | 2h | 264 | 38.3% | 0.87 | -9.3 bps | -19.3 bps |
| `ridge_short::selected` | SHORT | 2h | 30 | 53.3% | 1.30 | +14.7 bps | +4.7 bps |
| `glu_tcn_long::sniper` | LONG | 4h | 61 | 36.1% | 0.54 | -42.0 bps | -52.0 bps |
| `glu_tcn_short::selected` | SHORT | 2h | 138 | 41.3% | 0.68 | -31.1 bps | -41.1 bps |
| `gated_transformer_long::selected` | LONG | 2h | 242 | 40.5% | 0.47 | -43.7 bps | -53.7 bps |

### 2.3 Chronological 4-Slot Unlevered Portfolio Comparison (`2026-11` Sealed Holdout)

| Portfolio | Exec | Long | Short | Win% | Net Return | MaxDD | Ret / MaxDD | Avg Weight |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `P0_Rule_B19_ShortOnly_InvATR35bp_Cap4` | 206 | 0 | 206 | 37.9% | -8.00% | 8.00% | -1.00 | 21.9% |
| `P_ridge_Bidirectional_Selected_Risk35bp_Cap4` | 151 | 126 | 25 | 40.4% | -3.71% | 5.55% | -0.67 | 15.1% |
| `P_glu_tcn_Bidirectional_Selected_Risk35bp_Cap4` | 112 | 30 | 82 | 44.6% | -1.17% | **3.01%** | -0.39 | 19.6% |
| `P_glu_tcn_Bidirectional_Sniper_Risk50bp_Cap4` | 89 | 25 | 64 | **48.3%** | **+1.52%** | 3.15% | **+0.48** | 22.4% |
| `P_gated_transformer_Bidirectional_Selected_Risk35bp_Cap4` | 88 | 88 | 0 | 45.5% | -0.68% | 4.21% | -0.16 | 19.6% |

---

## 3. Next Hypothesis Decision & Evidence Digests

- **Next Outer-Loop Hypothesis**: 5-minute public `metrics` snapshots arrive after intra-bar forced liquidations have already repriced the candle close. Advancing OI + Volatility trend capture requires **sub-minute real-time acquisition (`1s–5s` WebSocket `@forceOrder` liquidation tape + L2 book imbalance + high-cadence open-interest polling)** rather than adding deeper neural architectures on 5-minute bar closes.
- **Evidence Digests (`gs://monday-oi-research-2026/oi-vol-study-pit-v2/`)**:
  - `manifest_sha256`: `bbf9d05635f72f973abcda1dad6aa0e8e55f8c1053d731dcf358ffb075f921a1`
  - `collection_manifest.json`: `d18b733b66add3b7eaf35447a60c0a6e51f618ca306346be8784859b082358e4`
  - `seq_export_manifest.json`: `e0814746500ac542c96bd59e0aa6e5b8310cf87ab1e03a7a4a9d51ab7b620623`
  - `aligned_5m_panel.parquet`: `c0762f446adcd4733b95a60ac79edc9d322f91a2d13828812ba4d3bc1c8301a3`
  - `dev_pre_holdout.seqbin`: `61d57a9975c17dae41abf33af62f32e43b080d6602d2b5d5a36add0a6b95ef76`
  - `sealed_holdout.seqbin`: `0189759c64ca1746489b531e0b0dd32caf8e349ea2c1470785fd0683cba81bbb`
  - `frozen_seq_bundle_v1.json.gz`: `79cfda71af5b56e7985fb82f83051cc297cf97683c04c7bdfd05452bf7aa9c4e`
  - `sealed_verification_report.json`: `3241f63b9992502500cdb0ee00a5ac50d595de99cb09a0fe2577bf3c98277869`
