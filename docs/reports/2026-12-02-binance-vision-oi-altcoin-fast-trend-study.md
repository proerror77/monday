# Binance Vision 5m Altcoin Multi-Horizon OI, Spot CVD, and Basis Fast-Trend Study

Date: 2026-12-02 (Asia/Shanghai).

Status: Offline historical event-study and out-of-sample refinement report. This report records verified public-archive evidence from [`binance_vision_oi_study.rs`](../../rust_hft/tools/collector/src/binance_vision_oi_study.rs) and [`binance-vision-oi-study.rs`](../../rust_hft/tools/collector/src/bin/binance-vision-oi-study.rs). It is not a CEX Campaign winner, sealed holdout claim, or live deployment authorization.

## Summary of Results

We evaluated 40 liquid USDT-margined altcoin perpetuals paired with same-venue Binance Spot across 61 calendar days (`2026-10-01` through `2026-11-30`, **700,052** aligned 5-minute bars from **7,440** `.CHECKSUM`-verified archives; warmup `2026-09-23` through `2026-09-30`):

1. **Multi-horizon OI reliably screens future volatility**: Simultaneous `4h + 1h` coin-denominated OI buildup plus `10m/15m` OI ignition raises mean 1-hour price range from **147.4 bps** to **237.7 bps (+61.3%)** and P90 range from **261.3 bps** to **446.3 bps (+70.8%)**.
2. **Naive "price breakout + OI expansion" loses money after realistic costs**: Standard 15m breakout with `15m Z_OI >= 1.5` earns `+1.9 bps` gross at 1h, or **-18.1 bps** net after `20 bps` round-trip transaction costs.
3. **Sub-Direction A (`15m/30m` multi-horizon OI expansion with passive Maker limit entries) fails out-of-sample**: Although `4h/1h/15m/10m` OI cascade with close-limit entry (`5 bps` trade-through requirement, `10 bps` cost) showed `+7.6 bps` net EV in October (`A10`), **all 18 Maker/fast-exit variants turned negative in November (`-11.7 bps` to `-21.7 bps`)**. Deeper `0.25x ATR` pullback limits suffered severe adverse selection (`~60%` fill rate; winners ran away unfilled while reversals hit stops).
4. **Sub-Direction B (downside 1h breakdown + sharp 15m coin-OI contraction = long-liquidation cascade) passes strict blind out-of-sample verification**: Selecting parameters strictly on October (`2026-10-01..2026-10-31`) picked `B19` (`breakout_dn_1h` + `Z_OI_15m <= -2.0`, `SL = 2.0x ATR_15m`, `Hold = 2h`). Under full `20 bps` Taker round-trip cost, `B19` achieved **+32.9 bps** net EV (`PF = 1.56`, `49.7%` win rate, `N = 799`) in October and **+13.0 bps** net EV (`PF = 1.23`, `50.3%` win rate, `N = 700`) out-of-sample in November (`+3.0 bps` net even at `30 bps` cost). Across all 20 pre-declared cascade variants, **18/20 remained positive in both months**.
5. **Unlevered chronological portfolio sizing confirms executable capacity without correlation blow-up**: Enforcing at most **4 concurrent positions** across the 40-altcoin universe (`<= 0.80x..1.00x` total gross exposure, zero leverage, `20 bps` cost per trade), `B19` compounded **+5.39% in October** (`5.49%` MaxDD) and **+2.29% in November OOS** (`7.20%` MaxDD) at `20%` fixed notional per slot (`+7.81%` two-month total), or **+1.96%..+2.39% in November OOS** under `35..50 bps` inverse-ATR equity-risk sizing (`8.69%..10.24%` full-period MaxDD).

---

## 1. Data Contract and Bias Controls

- **Source & Integrity**: Official `https://data.binance.vision` archives (`futures/um/daily/metrics`, `futures/um/*/klines/*/5m`, `spot/*/klines/*/5m`, `futures/um/*/premiumIndexKlines/*/5m`). Every `.zip` archive was verified against its `.CHECKSUM` SHA-256 sidecar (`manifest_sha256 = 3ed3886436abe2aeb6d2074f13709b7dad4bffe8eef3fd873a1efbb7761f0d97`).
- **Point-in-Time Universe Selection (Zero Survivorship Bias)**: From 474 paired USD-M + Spot USDT altcoins (excluding `BTC`, `ETH`, and stable/index pairs; supporting `1000*` Spot base mapping), eligibility required active trading on `2026-09-17` (`>= 14` days prior to evaluation) and ranked symbols strictly by `2026-10-01` 24h USD-M quote volume (top 40 selected, `$56.4M` to `$1,989.7M`). Monthly archive `404`s automatically fell back to daily archives so delisted or incomplete November series remained intact.
- **Clock Normalization & Shard Sorting**: Post-2025 Spot microsecond timestamps normalize to milliseconds. Unordered multi-shard rows in Binance `metrics` daily CSVs sort by `available_time_ms` (`open_time_ms + 300_000`), dropping conflicting duplicate timestamps and never interpolating across gaps.
- **Causal Rolling Normalization & De-clustering**: Multi-horizon coin-OI changes (`10m`, `15m`, `1h`, `4h`) use trailing 7-day (`2,016` bars, minimum `576` valid) causal Z-scores. Market entries execute at `open[t + 1]` with a 2-hour (`24` bars) per-symbol cooldown in Phase 1 and horizon-matched cooldowns in Phase 2.

---

## 2. Measurement Pitfall Telemetry

Across **699,760** valid 15m OI observations:

| Check | Result | Interpretation |
| --- | --- | --- |
| Fake USD-OI expansion rate | **19.92%** (`5,379 / 27,009`) | Nearly 1 in 5 bars with `15m USD OI >= +1%` had zero or negative coin-denominated contract growth. |
| Fixed `3%` 1h OI threshold | Top-10 liquid **0.88%** vs Bottom-10 **1.46%** | Fixed percentage cutoffs over-select noisy lower-liquidity altcoins by **+66%**. |
| Causal `|Z_OI_1h| >= 2.0` | Top-10 liquid **4.55%** vs Bottom-10 **4.57%** | Rolling 7-day Z-score equalizes cross-sectional trigger rates. |

---

## 3. Phase 1: Volatility Screening & Baseline 7-Arm Event Study

### 3.1 Realized Range Expansion (1h Non-Overlapping Stride)

| Regime | Events | Mean 1h Range | P90 1h Range | Mean 4h Range | P90 4h Range | Mean 1h `|r|` |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `V0_Unconditional` | 58,400 | 147.4 bps | 261.3 bps | 302.4 bps | 546.4 bps | 69.9 bps |
| `V1_4h_1h_OI_Build` (`Z >= 1.5`) | 1,771 | 231.6 bps | 447.1 bps | 411.2 bps | 751.3 bps | 110.0 bps |
| `V2_Compressed_OI_Build` (`|r_4h| <= 1.5x ATR`) | 1,736 | 225.8 bps | 433.1 bps | 406.3 bps | 748.1 bps | 109.9 bps |
| `V3_MultiHorizon_Cascade` (`+ 10m/15m Z >= 2.0`) | 1,683 | **237.7 bps** | **446.3 bps** | **418.6 bps** | **751.3 bps** | **113.2 bps** |

### 3.2 Directional Fast-Trend Arms (2h Per-Symbol Cooldown)

| Arm | Events | 15m Gross | 1h Gross | 2h Gross | 1h MFE / MAE | 1h Net EV @20bp | Long 1h @20bp | Short 1h @20bp | Oct 1h @20bp | Nov 1h @20bp |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `C0_Plain_Breakout` | 17,994 | -0.9 | +1.2 | +1.0 | 1.12 | -18.8 bps | -24.8 bps | -12.8 bps | -18.6 bps | -18.9 bps |
| `C1_Naive_Price_OI_Quad` | 2,261 | +5.2 | +1.9 | -2.7 | 1.23 | -18.1 bps | -26.5 bps | -7.5 bps | -9.5 bps | -25.2 bps |
| `C2_MultiHorizon_OI_Only` | 665 | **+18.9** | +4.3 | +0.3 | 1.35 | -15.7 bps | -30.6 bps | **+4.2 bps** | +4.7 bps | -32.1 bps |
| `C3_Spot_Perp_Resonance` | 707 | +6.2 | -3.0 | -10.7 | 1.22 | -23.0 bps | -28.2 bps | -13.7 bps | -10.7 bps | -35.0 bps |
| `C4_Basis_Squeeze` | 322 | **+16.5** | -26.4 | -35.1 | 1.02 | -46.4 bps | -43.5 bps | -114.0 bps | -51.3 bps | -41.3 bps |
| `C5_Anti_PerpChase_SpotOppose` | 351 | +5.4 | -5.7 | -26.3 | 1.14 | -25.7 bps | -32.6 bps | -17.3 bps | -16.9 bps | -31.7 bps |
| `C6_Anti_Breakout_OIDrop` (`Z_15m <= -1.5`) | 3,058 | +10.2 | **+22.9** | **+25.6** | **1.56** | **+2.9 bps** | -12.9 bps | **+9.9 bps** | **+3.2 bps** | **+2.5 bps** |

---

## 4. Phase 2: Strict Oct-Dev -> Nov-OOS Refinement & Position Sizing

Development selection used **only October (`2026-10-01..2026-10-31`)**. Frozen winners were then evaluated on **November (`2026-11-01..2026-11-30`)**.

### 4.1 Sub-Direction A: 15m/30m Maker Limit on Multi-Horizon OI Cascade (Falsified OOS)

Passive limits required a strict `5 bps` trade-through within 2 bars (`10m`) and counted same-bar stop breaches as immediate stop-outs:

| Config | Cost | Oct Fills (Fill%) | Oct Net EV | Nov OOS Fills | Nov Win% | Nov OOS Net EV |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `A04_Both_Limit_Close_TT5bp_30m_SL1.2_TP2.2` | 10 bp | 312 (89.7%) | +5.0 bps | 345 | 37.4% | -12.5 bps |
| `A06_Both_Limit_Pull0.25ATR_TT5bp_30m_SL1.2_TP2.2` | 10 bp | 226 (59.8%) | -16.4 bps | 256 | 38.3% | -17.4 bps |
| `*A10_ShortOnly_Limit_Close_TT5bp_30m_SL1.2_TP2.2` *(Oct Winner)* | 10 bp | 104 (89.7%) | **+7.6 bps** | 172 | 38.4% | **-11.7 bps** |

**Diagnosis**: Multi-horizon OI expansion breakouts do not sustain positive post-cost OOS expectancy in November, and `0.25x ATR` pullback limits suffer strong adverse selection (`~40%` missed winners vs `100%` filled reversals). Do not promote Sub-Direction A.

### 4.2 Sub-Direction B: Downside Breakdown + Sharp OI Contraction Short Cascade (Verified OOS)

All 20 configs charge full **`20 bps` Taker round-trip cost** (`open[t + 1]` market entry):

| Config | Oct N | Oct PF | Oct Win% | Oct EV @20bp | Nov OOS N | Nov OOS PF | Nov OOS Win% | Nov OOS EV @20bp | Mean SL |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `B02_S0_Z15_le_-1.5_SL1.5_Hold1h` | 1,190 | 1.10 | 42.2% | +5.4 bps | 1,087 | 1.08 | 45.5% | +3.5 bps | 122 bps |
| `B04_S0_Z15_le_-1.5_SL2.0_Hold2h` | 1,115 | 1.36 | 48.3% | +21.8 bps | 1,039 | 1.12 | 47.4% | +6.8 bps | 162 bps |
| `B09_S1_Z15_le_-1.5_SpotDump_SL2.0_Hold2h` | 940 | 1.41 | 49.1% | +24.8 bps | 855 | 1.14 | 47.6% | +7.7 bps | 163 bps |
| `B14_S2_Z15_le_-1.5_PriorCrowd_SL2.0_Hold2h` | 759 | 1.35 | 48.7% | +22.2 bps | 730 | 1.13 | 47.1% | +7.6 bps | 167 bps |
| `B18_S3_Z15_le_-2.0_DeepFlush_SL1.5_Hold2h` | 799 | 1.45 | 47.7% | +27.6 bps | 700 | 1.18 | 47.0% | +10.2 bps | 126 bps |
| `*B19_S3_Z15_le_-2.0_DeepFlush_SL2.0_Hold2h` *(Oct Winner)* | 799 | **1.56** | **49.7%** | **+32.9 bps** | 700 | **1.23** | **50.3%** | **+13.0 bps** | 167 bps |
| `B20_S3_Z15_le_-2.0_DeepFlush_SL1.5_Trail2.0_2h` | 799 | 1.48 | 46.3% | +26.5 bps | 700 | 1.12 | 42.6% | +6.0 bps | 126 bps |

**Why `SL = 2.0x ATR_15m` + `Hold = 2h` dominates**: Altcoin liquidation cascades exhibit sharp `1.2..1.5x ATR` reflex short-covering wicks before secondary spot/margin capitulation unfolds over 60–120 minutes. Wider `2.0x ATR_15m` initial stops (`~167 bps` mean distance) prevent premature stop-outs (`OOS win rate 50.3%` vs `42.7%` at `1.2x ATR`), while avoiding tight trailing stops preserves right-tail cascade continuation.

### 4.3 Chronological Portfolio & Position-Sizing Verification on Frozen Winner `B19`

Enforcing **`max_concurrent_positions = 4`** across all 40 symbols (`<= 1.0x` gross exposure, zero portfolio leverage, `20 bps` round-trip cost):

| Sizing Rule | Oct Exec (Skip) | Nov Exec (Skip) | Oct Return | Oct MaxDD | Nov OOS Return | Nov OOS MaxDD | Full 2M Return | Full MaxDD | Avg Weight | Worst Streak |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `EqualNotional_20pct_Cap4` | 394 (405) | 367 (333) | **+5.39%** | 5.49% | +2.29% | 7.20% | **+7.81%** | 10.20% | 20.0% | 12 |
| `InvATR_Risk35bps_Cap4` (`0.35%` risk/trade) | 394 (405) | 367 (333) | +2.53% | **5.43%** | +1.96% | **6.91%** | +4.53% | **8.69%** | 21.0% | 12 |
| `InvATR_Risk50bps_Cap4` (`0.50%` risk/trade) | 394 (405) | 367 (333) | +3.68% | 6.38% | **+2.39%** | 8.71% | +6.16% | 10.24% | 23.3% | 12 |

---

## 5. Limitations and Reproducibility

- **Limitations**: Public `data.binance.vision` `metrics` archives have a 5-minute floor and do not separate forced liquidations (`@forceOrder`) from voluntary closes or sub-minute L2 book depth impact. Results span two calendar months (`Oct–Nov 2026`); multi-quarter validation across aggressive bull-market squeezes is required before considering governed CEX Campaign integration.
- **Evidence Digests**:
  - `collection_manifest.json`: `b0e69702fb79e7b9b1acdaa37d6a355df11d3de9bdfae01e2db08d6a029ce6a6`
  - `evaluation_report.json`: `5e35e65a631d24cf84593dd858f5dacfbccdd4aa37025d4df0520d56dccc77a2`
  - `refinement_report.json`: `82d596fda22facf842372d44710ab4099db7a9f2e876a8f33829d98db57ab980`
- **Commands**:
  ```bash
  cargo run --manifest-path rust_hft/data-pipelines/Cargo.toml --locked \
    -p hft-collector --bin binance-vision-oi-study -- collect \
    --cache-dir .cache/binance-vision-oi-study
  cargo run --manifest-path rust_hft/data-pipelines/Cargo.toml --locked \
    -p hft-collector --bin binance-vision-oi-study -- evaluate \
    --cache-dir .cache/binance-vision-oi-study \
    --report-out .cache/binance-vision-oi-study/evaluation_report.json
  cargo run --manifest-path rust_hft/data-pipelines/Cargo.toml --locked \
    -p hft-collector --bin binance-vision-oi-study -- refine \
    --cache-dir .cache/binance-vision-oi-study \
    --report-out .cache/binance-vision-oi-study/refinement_report.json
  ```
