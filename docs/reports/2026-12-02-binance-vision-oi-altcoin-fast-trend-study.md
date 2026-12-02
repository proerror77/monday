# Binance Vision 5m Altcoin Multi-Horizon OI, Spot CVD, and Basis Fast-Trend Study

Date: 2026-12-02 (Asia/Shanghai).

Status: Offline historical event-study and purged out-of-sample refinement report (superseded on `metrics` timestamp alignment by [`2026-12-02-oi-volatility-sequence-ml-study.md`](2026-12-02-oi-volatility-sequence-ml-study.md): subsequent ML weight auditing proved Binance `metrics.create_time` labels the 5m bucket open `[T, T+5m)`, requiring `available_time_ms = create_time + 5m` now enforced in [`binance_vision_oi_study.rs`](../../rust_hft/tools/collector/src/binance_vision_oi_study.rs)). It is not a CEX Campaign winner, sealed holdout claim, or live deployment authorization.

## Summary of Results

We evaluated 40 liquid USDT-margined altcoin perpetuals paired with same-venue Binance Spot across 61 calendar days (`2026-10-01` through `2026-11-30`, **700,053** aligned 5-minute bars from **7,440** `.CHECKSUM`-verified archives; warmup `2026-09-23` through `2026-09-30`, universe selected strictly on completed pre-eval day `2026-09-30`):

1. **Multi-horizon OI reliably screens future volatility**: Simultaneous `4h + 1h` coin-denominated OI buildup plus `10m/15m` OI ignition raises mean 1-hour price range from **147.3 bps** to **221.8 bps (+50.6%)** and P90 range from **258.1 bps** to **412.4 bps (+59.8%)**.
2. **Naive "price breakout + OI expansion" loses money after realistic costs**: Standard 15m breakout with `15m Z_OI >= 1.5` earns `+5.4 bps` gross at 1h, or **-14.6 bps** net after `20 bps` round-trip transaction costs.
3. **Sub-Direction A (`15m/30m` multi-horizon OI expansion with passive Maker limit entries) fails out-of-sample**: Although `4h/1h/15m/10m` OI cascade with close-limit entry (`5 bps` trade-through requirement, `10 bps` cost) showed `+12.5 bps` net EV in purged October (`A16`), **all 18 Maker/fast-exit variants turned negative in November (`-8.1 bps` to `-19.7 bps`)**. Deeper `0.25x ATR` pullback limits suffered severe adverse selection (`~58%..63%` fill rate; winners ran away unfilled while reversals hit stops).
4. **Sub-Direction B (downside 1h breakdown + sharp 15m coin-OI contraction = long-liquidation cascade) passes strict purged out-of-sample verification**: Selecting parameters strictly on purged October (`exit_avail_ms <= 2026-11-01T00:00:00Z`) picked `B19` (`breakout_dn_1h` + `Z_OI_15m <= -2.0`, gap-aware `SL = 2.0x ATR_15m`, `Hold = 2h`). Under full `20 bps` Taker round-trip cost, `B19` achieved **+31.8 bps** net EV (`PF = 1.53`, `49.0%` win rate, `N = 815`) in purged October and **+12.3 bps** net EV (`PF = 1.21`, `49.6%` win rate, `N = 722`) out-of-sample in November (`+2.3 bps` net even at `30 bps` cost).
5. **Inverse-ATR volatility sizing outperforms equal-notional sizing in chronological 4-slot portfolios**: Using entry-time `anchor_date` liquidity rank for same-bar tie-breaking, entry-locked dollar notional settlement, and at most **4 concurrent positions** (`<= 1.0x` gross exposure, zero leverage, `20 bps` cost/trade), naive `20%` equal-notional dipped `-1.19%` in November (`+3.08%` 2M, `11.39%` MaxDD), whereas **inverse-ATR risk budgeting (`0.35%..0.50%` equity risk per trade, `25%` single-coin cap) stayed positive in both October (`+3.72%..+5.32%`) and November OOS (`+0.77%..+0.40%`), earning `+4.52%..+5.75%` unlevered across the two months and nearly doubling `Return/MaxDD` (`0.50..0.51` vs `0.27`)**.

---

## 1. Data Contract and Bias Controls

- **Source & Ledger Binding**: Official `https://data.binance.vision` archives (`futures/um/daily/metrics`, `futures/um/*/klines/*/5m`, `spot/*/klines/*/5m`, `futures/um/*/premiumIndexKlines/*/5m`). Every `.zip` is verified against its `.CHECKSUM` SHA-256 sidecar (`manifest_sha256 = cc7213f64c9271e6d4a2a04882e61a65df30eea7368552bd653c86fa35d47598`). `evaluate` and `refine` cryptographically bind all manifest window/screening fields, `selected_symbols`, `verified_archives.json`, and `missing_archives.json` to `manifest_sha256` before reading a single bar; any deleted or altered cached file fails closed.
- **Pre-Evaluation Point-in-Time Universe Selection**: From 474 paired USD-M + Spot USDT altcoins (excluding `BTC`, `ETH`, and stable/index pairs; supporting `1000*` Spot base mapping), eligibility required active trading on `2026-09-16` (`>= 14` days before `anchor_date`) and ranked symbols strictly by **completed pre-evaluation day `2026-09-30`** 24h USD-M quote volume (top 40 selected, `$61.0M` `ICPUSDT` to `$2,541.6M` `SOLUSDT`).
- **Purged Dev/OOS Boundary & Gap-Aware Stops**: Development trades must finish on or before `split_date 00:00:00 UTC` (`exit_avail_ms <= split_boundary_ms`); boundary-straddling trades are purged from both Dev and OOS. Bar-open gaps past stop-loss or take-profit levels execute at `open.min(stop)` / `open.max(stop)` rather than assuming un-traded stop prices.

---

## 2. Measurement Pitfall Telemetry

Across **700,053** aligned evaluation bars:

| Check | Result | Interpretation |
| --- | --- | --- |
| Fake USD-OI expansion rate | **20.46%** (`5,380 / 26,293`) | 1 in 5 bars with `15m USD OI >= +1%` had zero or negative coin-denominated contract growth. |
| Fixed `3%` 1h OI threshold | Top-10 liquid **0.98%** vs Bottom-10 **0.80%** | Raw percentage cutoffs vary unevenly across contract volatility regimes. |
| Causal `|Z_OI_1h| >= 2.0` | Top-10 liquid **4.54%** vs Bottom-10 **4.67%** | Rolling 7-day Z-score equalizes cross-sectional trigger rates. |

---

## 3. Phase 1: Volatility Screening & Baseline 7-Arm Event Study

### 3.1 Realized Range Expansion (1h Non-Overlapping Stride)

| Regime | Events | Mean 1h Range | P90 1h Range | Mean 4h Range | P90 4h Range |
| --- | ---: | ---: | ---: | ---: | ---: |
| `V0_Unconditional` | 58,400 | 147.3 bps | 258.1 bps | 301.9 bps | 540.5 bps |
| `V1_4h_1h_OI_Build` (`Z >= 1.5`) | 1,791 | 218.4 bps | 409.6 bps | 395.0 bps | 726.1 bps |
| `V2_Compressed_OI_Build` (`|r_4h| <= 1.5x ATR`) | 1,762 | 214.2 bps | 399.1 bps | 391.6 bps | 719.9 bps |
| `V3_MultiHorizon_Cascade` (`+ 10m/15m Z >= 2.0`) | 1,691 | **221.8 bps** | **412.4 bps** | **397.6 bps** | **719.4 bps** |

### 3.2 Directional Fast-Trend Arms (2h Per-Symbol Cooldown, Purged Midpoint Split)

| Arm | Events | 15m Gross | 1h Gross | 2h Gross | 1h MFE / MAE | 1h Net EV @20bp | Long 1h @20bp | Short 1h @20bp | Purged Oct @20bp | Nov @20bp |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `C0_Plain_Breakout` | 17,956 | -0.7 | +1.5 | +0.9 | 1.12 | -18.5 bps | -25.3 bps | -11.8 bps | -18.7 bps | -18.3 bps |
| `C1_Naive_Price_OI_Quad` | 2,279 | +7.0 | +5.4 | +0.6 | 1.28 | -14.6 bps | -20.0 bps | -7.6 bps | -2.9 bps | -24.6 bps |
| `C2_MultiHorizon_OI_Only` | 657 | **+17.9** | +9.4 | +12.7 | 1.42 | -10.6 bps | -22.7 bps | **+5.7 bps** | +10.1 bps | -27.9 bps |
| `C3_Spot_Perp_Resonance` | 702 | +7.7 | +0.6 | -4.0 | 1.27 | -19.4 bps | -24.2 bps | -11.1 bps | -5.6 bps | -32.4 bps |
| `C4_Basis_Squeeze` | 312 | **+20.7** | -11.9 | -19.3 | 1.11 | -31.9 bps | -27.9 bps | -96.7 bps | -18.8 bps | -43.9 bps |
| `C5_Anti_PerpChase_SpotOppose` | 382 | +3.0 | -6.7 | -22.5 | 1.15 | -26.7 bps | -35.7 bps | -14.7 bps | -21.8 bps | -30.2 bps |
| `C6_Anti_Breakout_OIDrop` (`Z_15m <= -1.5`) | 3,087 | +9.4 | **+20.9** | **+24.7** | **1.53** | **+0.9 bps** | -16.0 bps | **+8.0 bps** | **+0.4 bps** | **+1.3 bps** |

---

## 4. Phase 2: Strict Purged Oct-Dev -> Nov-OOS Refinement & Position Sizing

### 4.1 Sub-Direction A: 15m/30m Maker Limit on Multi-Horizon OI Cascade (Falsified OOS)

| Config | Cost | Purged Oct Fills (Fill%) | Oct Net EV | Nov OOS Fills | Nov Win% | Nov OOS Net EV |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `A04_Both_Limit_Close_TT5bp_30m_SL1.2_TP2.2` | 10 bp | 298 (89.5%) | +10.0 bps | 354 | 38.4% | -8.1 bps |
| `A06_Both_Limit_Pull0.25ATR_TT5bp_30m_SL1.2_TP2.2` | 10 bp | 209 (58.4%) | -11.3 bps | 261 | 39.8% | -10.8 bps |
| `A10_ShortOnly_Limit_Close_TT5bp_30m_SL1.2_TP2.2` | 10 bp | 102 (91.9%) | +8.1 bps | 171 | 39.2% | -9.6 bps |
| `*A16_AsymSpotLong+Short_Limit_Close_TT5bp_30m_SL1.2_TP2.2` *(Oct Winner)* | 10 bp | 244 (89.7%) | **+12.5 bps** | 288 | 37.5% | **-10.9 bps** |

### 4.2 Sub-Direction B: Downside Breakdown + Sharp OI Contraction Short Cascade (Verified OOS)

All 20 configs charge full **`20 bps` Taker round-trip cost** with gap-aware stop execution:

| Config | Oct N | Oct PF | Oct Win% | Oct EV @20bp | Nov OOS N | Nov OOS PF | Nov OOS Win% | Nov OOS EV @20bp | Mean SL |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `B02_S0_Z15_le_-1.5_SL1.5_Hold1h` | 1,209 | 1.09 | 42.4% | +5.0 bps | 1,128 | 1.03 | 44.4% | +1.3 bps | 120 bps |
| `B04_S0_Z15_le_-1.5_SL2.0_Hold2h` | 1,130 | 1.37 | 47.6% | +22.5 bps | 1,079 | 1.08 | 46.9% | +5.0 bps | 159 bps |
| `B09_S1_Z15_le_-1.5_SpotDump_SL2.0_Hold2h` | 953 | 1.42 | 49.2% | +25.1 bps | 884 | 1.11 | 47.3% | +6.4 bps | 160 bps |
| `B14_S2_Z15_le_-1.5_PriorCrowd_SL2.0_Hold2h` | 779 | 1.35 | 47.1% | +21.8 bps | 769 | 1.07 | 46.3% | +4.5 bps | 163 bps |
| `B18_S3_Z15_le_-2.0_DeepFlush_SL1.5_Hold2h` | 815 | 1.42 | 46.7% | +26.1 bps | 722 | 1.16 | 46.3% | +9.3 bps | 123 bps |
| `*B19_S3_Z15_le_-2.0_DeepFlush_SL2.0_Hold2h` *(Oct Winner)* | 815 | **1.53** | **49.0%** | **+31.8 bps** | 722 | **1.21** | **49.6%** | **+12.3 bps** | 164 bps |
| `B20_S3_Z15_le_-2.0_DeepFlush_SL1.5_Trail2.0_2h` | 815 | 1.35 | 46.3% | +18.8 bps | 722 | 1.02 | 41.4% | +0.8 bps | 123 bps |

### 4.3 Chronological Portfolio & Position-Sizing Verification on Frozen Winner `B19`

Enforcing **`max_concurrent_positions = 4`**, entry-time `symbol_rank` priority, and entry-locked dollar notional (`<= 1.0x` gross exposure, zero leverage, `20 bps` cost/trade):

| Sizing Rule | Purged Oct Exec | Nov OOS Exec | Oct Return | Oct MaxDD | Nov OOS Return | Nov OOS MaxDD | Full 2M Return | Full MaxDD | Ret / MaxDD | Avg Weight |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `EqualNotional_20pct_Cap4` | 388 | 370 | +4.32% | 5.49% | -1.19% | 11.39% | +3.08% | 11.39% | 0.27 | 20.0% |
| `InvATR_Risk35bps_Cap4` (`0.35%` risk/trade) | 388 | 370 | +3.72% | **4.85%** | **+0.77%** | **9.00%** | +4.52% | **9.00%** | **0.50** | 21.1% |
| `InvATR_Risk50bps_Cap4` (`0.50%` risk/trade) | 388 | 370 | **+5.32%** | 5.37% | **+0.40%** | 11.33% | **+5.75%** | 11.33% | **0.51** | 23.5% |

---

## 5. Limitations and Reproducibility

- **Limitations**: Public `data.binance.vision` `metrics` archives have a 5-minute floor and do not separate forced liquidations (`@forceOrder`) from voluntary closes or sub-minute L2 book depth impact. Results span two calendar months (`Oct–Nov 2026`); multi-quarter validation across aggressive bull-market squeezes is required before considering governed CEX Campaign integration.
- **Evidence Digests**:
  - `collection_manifest.json`: `aec2ca31d62d94273a37fa67830fcb4cf59491f2461d8ac41a2e562480539183`
  - `evaluation_report.json`: `889ea2f69aa3dc56289a0091bfc5fdfb29a28625db62e8a16c3fffc0b39ed8ae`
  - `refinement_report.json`: `9455a5d2562bf65216ab900b525259ca362bfdf643ea15afad0181ec1be92dd2`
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
    --report-out .cache/binance-vision-oi-study/refinement_report.json \
    --split-date 2026-11-01
  ```
