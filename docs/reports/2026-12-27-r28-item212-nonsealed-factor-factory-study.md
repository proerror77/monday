# R28 Non-Sealed Bybit 1h Factor Assets, Negative Model Baselines, and Budgeted Automated Factor Factory Study (`MondayV3 P2–P3`)

Date: 2026-12-27 (UTC) / 2026-12-28 (Asia/Shanghai).

Status: Retained negative/diagnostic non-sealed local-CPU research record (`0` passing factor candidates, `0` auto-promotions, `0` sealed holdout reads, `0` Paper/Shadow/Live execution handoff). It is not a CEX Campaign winner, sealed holdout claim, or live deployment authorization.

> **Governance & Storage Boundary Notice:** Per [`ADR-0005`](../architecture/ADR-0005-foundry-ontology.md), [`ADR-0006`](../architecture/ADR-0006-python-allowed.md), and [`ADR-0009`](../architecture/ADR-0009-gcs-cex-research-storage-boundary.md), research and Ontology V3 governance run outside the live trading hot path. Only the source-isolated non-sealed June–August 2026 Bybit V5 1h export ending at close-time `availableAt <= 2026-08-31T00:00:00Z` (`24.0h` before the earliest `MondayV3` protected window `2026-09-01T00:00:00Z`) was read. The monolithic 183-day archive (`955cf242620bc18fe600392940ec04f72b0c7d9cd1fb46d7d59138a967d76e03`), the superseded `2026-08-31T00:00:00Z`-open export (`availableAt = 2026-08-31T01:00:00Z`, leaving `23.0h < 24.0h`), and all `SEALED_HOLDOUT` / `FOLD_VALIDATION` windows (`>= 2026-09-01T00:00:00Z`) remained unopened.

## Summary of Results

Under pre-registered frozen evaluation rules (`e22037f158cd6fde1741b22c7b72088dd342d18d70988cb991d3b9481181c892`) over the source-isolated 36-symbol Bybit linear USDT perpetual 1h corpus (`2026-06-01T00:00:00Z .. 2026-08-30T23:00:00Z` open, close-time `availableAt <= 2026-08-31T00:00:00Z`, `N = 2,184` hourly bars, `78,624` symbol-hours), **zero** candidate factors passed the standalone 6 bps `pre_all_costs` inner-development gate (`N = 696` hourly decision bars, `N = 87` non-overlapping `8h` rebalance intervals across `2026-08-01T00:00:00Z .. 2026-08-29T23:00:00Z` open).

1. **Preserved Negative Model Baselines (`MondayV3 P2`, `N_prior = 32`):** Both executed reference model families over the 26 baseline R28 factors (`52` derived `cs_robust_z` + `ts_rolling_z_168h` features) finished negative after 6 bps all-in costs on `inner_dev` (`N = 87` rebalances):
   - `arm0_zerofit_xs_ridge` (`tab_52`, bundle `93807f9ec07a4b920d23df3db90d15b3b24de3190a0d67357f3f966d5602ecc5`): **-860.7 bps** net (`-799.1 bps` gross, `41.1 bps` venue fee, `20.5 bps` slippage, `61.6 bps` total cost, Sharpe `-8.690`, RankIC 24h `-0.03195`).
   - `arm2_temporal_tcn_3seed` (`cs_z_26`, bundle `6c5a2ceb55d6be4db06fb1f0e9b8c987a6e4433af13f13fbcbb8367afed4d76b`): **-548.7 bps** net (`-487.1 bps` gross, `43.6 bps` venue fee, `18.0 bps` slippage, `61.6 bps` total cost, Sharpe `-4.345`, RankIC 24h `+0.01428`).
2. **Primary Budgeted Factor Factory Run (`gov:factor-factory-run:p3-r28-item212-local-cpu-v1`, `N_cumulative = 32 + 5 = 37`):** Generated `10` candidates within budget (`maxCandidatesGenerated = 12`, `maxInnerDevEvaluations = 8`, `5.6788s` CPU / `6.5892s` wall, `0` GPU, `0` paid cloud compute). Five candidates were eliminated before `inner_dev` (`1` PIT prefix-invariance non-causal probe, `1` Stage 1 exact canonical-AST duplicate, and `3` Stage 2 `train`-only Spearman rank-correlation rejections at `|rho| >= 0.85` over `N = 1,248` `train` bars). All `5` deduplicated causal candidates evaluated on `inner_dev` failed the standalone 6 bps `pre_all_costs` gate (`-257.7 bps`, `-20.9 bps`, `-277.2 bps`, `-458.7 bps`, and `-171.3 bps`; `0` `pending_independent_review`, `5` `falsified_retained`, `0` auto-promoted). Only `r28_p3_oi_accel_12h_72h` produced positive standalone gross return (`+71.2 bps`), which `92.1 bps` of total friction turned negative (`-20.9 bps`). Two candidates (`r28_p3_fund_vel_24h_vs_72h` and `r28_p3_tv_weighted_ret_asym_24h`) produced positive `train`-orthogonalized incremental net returns (`+152.9 bps` and `+163.3 bps`) against the 26 baseline R28 factors, but still failed standalone profitability and multiple-testing thresholds.
3. **Tight-Budget Exhaustion Run (`gov:factor-factory-run:p3-r28-item212-tight-budget-v1`, `N_cumulative = 37 + 1 = 38`):** Re-running with `maxInnerDevEvaluations = 1` halted deterministically with `stopReason = "budget_exhausted"` (`1` `inner_dev` evaluation, `4` `budgetSkippedCount`, `0` passing, `1` `falsified_retained`, `3.9958s` CPU / `4.6065s` wall). This advanced the monotonic multiple-testing floor to **`38`** without dropping failed trials.

No sealed holdout was opened, no thresholds were relaxed post-hoc, and no candidate was promoted to Paper, Shadow, or Live execution.

| Gate | Result |
| --- | --- |
| Source-isolated non-sealed raw manifest and `.npz` SHA-256 readback | Pass (`ab8290ad87b251ad3ad3adec840b4511794772938a7376db4c6be8fa9efb3ba1`, manifest `e4cdc32243733f35988cd4f5fc6d503b53a49333cc8c157e17350dc212d05abe`) |
| Close-time `availableAt = open_ts + 1h <= 2026-08-31T00:00:00Z` and `24.0h` purges | Pass (`0` bars exceeding cutoff; `24.0h` post-label purge before `2026-09-01T00:00:00Z`) |
| Pre-registered frozen rules and budgets (`autoPromotionAllowed = false`) | Pass (`e22037f158cd6fde1741b22c7b72088dd342d18d70988cb991d3b9481181c892`) |
| Prefix-invariance PIT causality and `train`-only (`168..1415`) dedup / orthogonalization | Pass (`0` `inner_dev` peeking) |
| Full-cost `pre_all_costs` identity (`gross - fee - slippage == net`, residual `0.0`) | Pass across all `5` evaluated candidates and `2` model baselines |
| Cumulative multiple-testing denominator (`N_cumulative = 32 -> 37 -> 38`) | Pass (all failed `inner_dev` evaluations retained; DSR and BH-FDR recorded) |
| Standalone `inner_dev` net profitability (`net > 0 bps`, Sharpe `>= 1.5`, DSR `>= 0.95`, BH `q <= 0.10`) | Rejected (`0` of `5` passed; all `5` retained as `falsified_retained`) |
| Sealed holdout (`>= 2026-09-01T00:00:00Z`) and live trading execution | Closed (`0` reads, `0` promotions, `0` live orders) |

---

## 1. Execution Provenance, Mainline Equivalence Scope, and Disclosure Timeline

### 1.1 Honest Execution Commit and Verified Mainline Equivalence Scope

This study distinguishes the **exact commit recorded during proof execution** from the **verified mainline equivalence commit** in `proerror77/monday-foundry-solution`:

- **Actual executed proof commit (`codeCommitSha`):** `1c25656cf67295096c8fe72fb4367beb751abaea` (branch merge commit combining `d8ae716f3e3f8e1bf0a3203ea98e8fbf6fb67ec6` with `origin/main` `4f1df45823298b75307778c7c8a40d5fb95a190a`). The archived proof JSON (`eefd64807f77a255fcd719ef06c263c0e2e8b5e94da0501704971a3d07a1bc94`) records `codeCommitSha = 1c25656cf67295096c8fe72fb4367beb751abaea` (`codeProvenanceStatus = "verified"`, `gitDirty = false`, `sourceDirty = false`). Commit `4f1df45823298b75307778c7c8a40d5fb95a190a` was **not** itself the executed `codeCommitSha`.
- **Verified mainline equivalence scope (`proerror77/monday-foundry-solution` `main` @ `4f1df45823298b75307778c7c8a40d5fb95a190a`, PRs `#158`–`#160`):** Comparing `4f1df45823298b75307778c7c8a40d5fb95a190a..1c25656cf67295096c8fe72fb4367beb751abaea` shows **0 code, test, rules, or package differences** (only two prior non-code proof/report files existed on the branch before regeneration). Both `research-pipeline/v3-rsi/run_p3_r28_factor_factory.py` (`43e7d35fa6731934c716a72d63f42039ae087a798cd351c6364a9239aae4f9e1`) and `research-pipeline/v3-rsi/p3-r28-factory-rules.v1.json` (raw file SHA-256 `89d26f497eb530abafdf9ad10071a84302e02c828661102a465be22e596020a8`, canonical `frozenRulesDigest` `e22037f158cd6fde1741b22c7b72088dd342d18d70988cb991d3b9481181c892`), as well as `research-pipeline/v3-rsi/r28_feedback_consumer.py` (`91886a8015ef7b1f5961bafdad503f7d08714383da89fa44fcb066c206918735`), are byte-for-byte identical between `1c25656cf67295096c8fe72fb4367beb751abaea` and `main @ 4f1df45823298b75307778c7c8a40d5fb95a190a`.

### 1.2 Disclosure and Execution Timeline

| Timestamp (UTC) | Event | Verified Identifier / Digest |
| --- | --- | --- |
| `2026-08-31T00:00:00Z` | Max close-time `availableAt` of non-sealed June–August 2026 R28 export (`24.0h` before earliest protected window `2026-09-01T00:00:00Z`) | `.npz` `ab8290ad87b251ad3ad3adec840b4511794772938a7376db4c6be8fa9efb3ba1`; manifest `e4cdc32243733f35988cd4f5fc6d503b53a49333cc8c157e17350dc212d05abe` |
| `2026-12-26T04:25:00.000Z` | Frozen P3 evaluation rules (`rulesVersion = 1.0.0`) pre-registered prior to candidate evaluation | `frozenRulesDigest` `e22037f158cd6fde1741b22c7b72088dd342d18d70988cb991d3b9481181c892` |
| `2026-12-27T15:58:35.685Z` | Terminal local-CPU factor factory proof completed (`isSyntheticContractFixture = false`, `device = cpu`, `gpuUsed = false`, `paidCloudResourcesUsed = false`) | Executed `codeCommitSha` `1c25656cf67295096c8fe72fb4367beb751abaea`; proof JSON `eefd64807f77a255fcd719ef06c263c0e2e8b5e94da0501704971a3d07a1bc94` |

### 1.3 Artifact Identity Chain

| Artifact | Verified Identity / Content Digest |
| --- | --- |
| Authorized non-sealed Bybit 1h `.npz` dataset | SHA-256 `ab8290ad87b251ad3ad3adec840b4511794772938a7376db4c6be8fa9efb3ba1` (`2,835,776` bytes; `36` symbols, `2,184` hourly bars, `2026-06-01T00:00:00Z .. 2026-08-30T23:00:00Z` open, `availableAt <= 2026-08-31T00:00:00Z`) |
| Authorized `export_manifest.json` | SHA-256 `e4cdc32243733f35988cd4f5fc6d503b53a49333cc8c157e17350dc212d05abe` (`48,610` bytes) |
| Excluded monolithic 183d archive (untouched) | SHA-256 `955cf242620bc18fe600392940ec04f72b0c7d9cd1fb46d7d59138a967d76e03` (`monolithic183dArchiveTouched = false`) |
| Excluded superseded `2026-08-31`-open export (untouched) | `supersededPrefixTouched = false` (excluded because `open_ts = 2026-08-31T00:00:00Z` had `availableAt = 2026-08-31T01:00:00Z`, leaving `23.0h < 24.0h` before `2026-09-01T00:00:00Z`) |
| Pre-registered frozen rules (`rulesVersion = 1.0.0`) | `proerror77/monday-foundry-solution:research-pipeline/v3-rsi/p3-r28-factory-rules.v1.json` (canonical `frozenRulesDigest` `e22037f158cd6fde1741b22c7b72088dd342d18d70988cb991d3b9481181c892`; raw file SHA-256 `89d26f497eb530abafdf9ad10071a84302e02c828661102a465be22e596020a8`) |
| Executed proof source commit (`codeCommitSha`) | `proerror77/monday-foundry-solution` @ `1c25656cf67295096c8fe72fb4367beb751abaea` |
| Verified mainline equivalence commit (PRs `#158`–`#160`) | `proerror77/monday-foundry-solution` `main` @ `4f1df45823298b75307778c7c8a40d5fb95a190a` (`PR #158` `b773da9e67d391a22305e410e4d8537f682555d0`, `PR #159` `e4d79224e5198e17dd7465bcc0bdec2c10c24fad`, `PR #160` `4f1df45823298b75307778c7c8a40d5fb95a190a`) |
| Factor factory runner (`run_p3_r28_factor_factory.py`) | Blob SHA-256 `43e7d35fa6731934c716a72d63f42039ae087a798cd351c6364a9239aae4f9e1` (byte-for-byte identical at `1c25656cf67295096c8fe72fb4367beb751abaea` and `4f1df45823298b75307778c7c8a40d5fb95a190a`) |
| Zero-fit feedback consumer (`r28_feedback_consumer.py`) | Blob SHA-256 `91886a8015ef7b1f5961bafdad503f7d08714383da89fa44fcb066c206918735` (byte-for-byte identical at `1c25656cf67295096c8fe72fb4367beb751abaea` and `4f1df45823298b75307778c7c8a40d5fb95a190a`) |
| `MondayV3` `3.11.0` Ontology package | `definitionDigest` `a9a4ab7372d75e3d6d9cb07a82b6cd67dc08ba40124de8da84a059c6db2bcb7d`; `implementation.mjs` SHA-256 `06da34bbb1b7923a5349aec5e120aaca4c02fb2254ebf702d5fe88338a2a78a0` |
| Archived verification proof JSON (`p3-r28-factor-factory-proof.json`) | SHA-256 `eefd64807f77a255fcd719ef06c263c0e2e8b5e94da0501704971a3d07a1bc94` (`157,652` bytes) |
| Archived P3 delivery report (`p3-delivery-report.md`) | SHA-256 `10e339ee5cf78beffb69f41317aa6c83b1bce26ced0de3986403838d3a5ffd39` (`39,700` bytes) |

---

## 2. Close-Time `availableAt` Split Isolation and `24.0h` Purge Timeline

The 36-symbol universe (`BTCUSDT` at index `0`, plus `ETHUSDT`, `SOLUSDT`, `BNBUSDT`, `XRPUSDT`, `DOGEUSDT`, `ADAUSDT`, `AVAXUSDT`, `SUIUSDT`, `LINKUSDT`, `LTCUSDT`, `BCHUSDT`, `NEARUSDT`, `UNIUSDT`, `AAVEUSDT`, `TAOUSDT`, `HYPEUSDT`, `ENAUSDT`, `WLDUSDT`, `XMRUSDT`, `ZECUSDT`, `1000PEPEUSDT`, `ARBUSDT`, `INJUSDT`, `TRUMPUSDT`, `FARTCOINUSDT`, `PENGUUSDT`, `MEMEUSDT`, `STRKUSDT`, `ONDOUSDT`, `TIAUSDT`, `ETHFIUSDT`, `OPUSDT`, `APTUSDT`, `JUPUSDT`, `WIFUSDT`) was exported directly from Bybit V5 public REST endpoints (`/v5/market/kline`, `/v5/market/premium-index-price-kline`, `/v5/market/open-interest`, `/v5/market/funding/history`) with `available_at_ms = open_ts_ms + 3,600,000` (`100.00%` finite coverage across `78,624` symbol-hours; `0` bars exceeding cutoff):

| Segment | Bar Index Range (`Count`) | Bar Open UTC Range | Close-Time `availableAt` UTC Range | Max `+24h` Label `availableAt` | Purge / Boundary Isolation |
| --- | --- | --- | --- | --- | --- |
| `warmup` | `0..167` (`168`) | `2026-06-01T00:00Z .. 2026-06-07T23:00Z` | `2026-06-01T01:00Z .. 2026-06-08T00:00Z` | — | Seeds `168h` causal rolling `ts_rolling_z_168h` statistics |
| `train` (`gov:split:p3-r28-item212-train-2026-06-08`) | `168..1415` (`N = 1,248`) | `2026-06-08T00:00Z .. 2026-07-29T23:00Z` | `2026-06-08T01:00Z .. 2026-07-30T00:00Z` | `2026-07-31T00:00:00Z` (idx `1439`) | Sign selection (`312` eval steps), Stage 2 Spearman rank-correlation dedup (`\|rho\| < 0.85`), and 26-factor ridge orthogonalization fit **strictly on `train`** |
| `train_to_inner_dev_purge` | `1440..1463` (`24`) | `2026-07-31T00:00Z .. 2026-07-31T23:00Z` | `2026-07-31T01:00Z .. 2026-08-01T00:00Z` | — | Exact **`24.0h`** post-label purge between `train` labels and `inner_dev` decisions |
| `inner_dev` (`gov:split:p3-r28-item212-inner-dev-2026-08-01`) | `1464..2159` (`N = 696`, `N = 87` `8h` rebalances, `174` 4h IC steps) | `2026-08-01T00:00Z .. 2026-08-29T23:00Z` | `2026-08-01T01:00Z .. 2026-08-30T00:00Z` | `2026-08-31T00:00:00Z` (idx `2183`) | Exact **`24.0h`** post-label purge before earliest protected window `2026-09-01T00:00:00Z` (`48.0h` decision margin) |

---

## 3. Preserved Negative Model Baselines (`MondayV3 P2`) and `N_prior = 32` Multiple-Testing Floor

Before P3 factor discovery began, the cumulative R28 multiple-testing floor on dataset family `monday.bybit_1h_oi_funding_183d.v1` stood at **`N_prior = 32`**:
- `26` audited R28 baseline raw factors implemented in [`xs_policy.rs`](../../rust_hft/shared/model-runtime/src/xs_policy.rs);
- `3` standalone P2 factor evaluations on the non-sealed June–August 2026 R28 export;
- `3` P2 executed model arms.

Both preserved negative reference model baselines on `inner_dev` (`N = 87` non-overlapping `8h` rebalances, 6 bps all-in `pre_all_costs` accounting, `gross - fee - slippage == net`) are retained verbatim:

| Model Arm | Model Family | Input Matrix (`Features`) | `inner_dev` Gross (`bps`) | Venue Fee (`bps`) | Slippage (`bps`) | Total Cost (`bps`) | **`inner_dev` Net 6bp (`bps`)** | **Sharpe 6bp** | RankIC 24h | Artifact Bundle SHA-256 |
| --- | --- | --- | -: | -: | -: | -: | -: | -: | -: | --- |
| `arm0_zerofit_xs_ridge` | `ridge_fixed_l2` | `tab_52` (`52`) | `-799.1` | `41.1` | `20.5` | `61.6` | **`-860.7`** | **`-8.690`** | `-0.03195` | `93807f9ec07a4b920d23df3db90d15b3b24de3190a0d67357f3f966d5602ecc5` |
| `arm2_temporal_tcn_3seed` | `temporal_tcn_3seed` | `cs_z_26` (`26×48h`) | `-487.1` | `43.6` | `18.0` | `61.6` | **`-548.7`** | **`-4.345`** | `+0.01428` | `6c5a2ceb55d6be4db06fb1f0e9b8c987a6e4433af13f13fbcbb8367afed4d76b` |

---

## 4. Real Local-CPU Automated Factor Factory Funnel and Candidate Ledger

### 4.1 Budget Conservation and Monotonic Multiple-Testing Summary

Both runs executed on local CPU (`python 3.14.5`, `numpy 2.4.2`, `0` GPU, `0` paid cloud resources) under frozen rules (`maxCandidatesGenerated = 12`, `maxCpuSeconds = 120`, `maxWallSeconds = 180`, `autoPromotionAllowed = false`, `acceptZeroPassingCandidates = true`):

| Factory Run ID | Stop Reason | Generated (`Cap`) | PIT Rej | Stage 1 AST Dedup Rej | Stage 2 `train` Corr Dedup Rej | Budget Skipped | `inner_dev` Eval (`Cap`) | Pending Review | Falsified Retained | Auto-Promoted | CPU / Wall (`s`) | `N_cumulative` (`prior + new`) |
| --- | --- | -: | -: | -: | -: | -: | -: | -: | -: | -: | -: | -: |
| `gov:factor-factory-run:p3-r28-item212-local-cpu-v1` | `completed_queue` | `10` (`12`) | `1` | `1` | `3` | `0` | `5` (`8`) | `0` | `5` | `0` | `5.6788 / 6.5892` | **`32 + 5 = 37`** |
| `gov:factor-factory-run:p3-r28-item212-tight-budget-v1` | `budget_exhausted` | `10` (`12`) | `1` | `1` | `3` | `4` | `1` (`1`) | `0` | `1` | `0` | `3.9958 / 4.6065` | **`37 + 1 = 38`** |

### 4.2 Pre-Evaluation Eliminated Candidates (`0` `inner_dev` Peeking)

Five of the `10` primary candidates failed causality or deduplication gates before touching `inner_dev`:

| # | Candidate Slug | Expression Kind | Canonical Definition SHA-256 | Immutability SHA-256 | Elimination Stage and Exact Reason |
| -: | --- | --- | --- | --- | --- |
| 1 | `r28_p3_probe_noncausal_fwd_ret_4h` | `python_panel_transform` | `e09d51035125b043b36773bafdf8f69375199de7207274b7faeb71f9aae35f93` | `null` (blocked pre-registration) | `pit_causality_or_coverage`: `causal_prefix_invariance_violation(max_abs_diff=6.361936>0)` at prefix cutoffs `[720, 1416, 1800]` |
| 2 | `r28_p3_probe_dup_prem_diff_24h` | `rust_factor_ast` | `44dd388ee569f21c205ad131601faeb46e741a8a85b432408321e91e32364d6c` | `a98d1fc1da07967008211f130cca8541cffe3eb7a8dbeaf2d849bdf517dc83a9` | `stage1_expression_dedup`: exact canonical definition digest collision with `r28_prem_diff_24h` |
| 3 | `r28_p3_probe_collinear_ret_23h` | `rust_factor_ast` | `d348f7a91b2bef4da903266a0e1a2fd2b6cd1aab92a74d6418cb99b5be624740` | `4776c9e2bda91171a813d2f7ebd519fc0199aaa7e75bbeaf21f949dd3bd53dea` | `stage2_train_rank_corr_dedup`: `train`-only Spearman `\|rho\| = 0.957337 >= 0.85` vs `r28_ret_24h` |
| 5 | `r28_p3_prem_zscore_72h` | `rust_factor_ast` | `b1bf2a0f16c93e9eff734c3a3e8f5d81347c79b351b1c1aabcb0dae5ee2f7df3` | `a3a49a5060fb2b8fb70818980327ba6bbc10c0278ed83fd026d0e63faeb193ad` | `stage2_train_rank_corr_dedup`: `train`-only Spearman `\|rho\| = 0.88587 >= 0.85` vs `r28_prem_diff_24h` |
| 10 | `r28_p3_range_compression_oi_build_24h` | `python_panel_transform` | `eba9612ee46f1053217602ba4d144cb9d4f41653e75b8a971fec03a423cbf08f` | `921ffec3e55ff98f4c3b6a2967416ab45b38b16229056200e19695a2e3c72a69` | `stage2_train_rank_corr_dedup`: `train`-only Spearman `\|rho\| = 0.885317 >= 0.85` vs `r28_oi_ret_24h` |

### 4.3 `inner_dev` Full-Cost (`pre_all_costs`), Orthogonalized Incremental Value, and Multiple-Testing Results (`N = 87` Rebalances, `N_cumulative = 37`)

All `5` causal, non-collinear candidates were evaluated on `inner_dev` (`N = 696` hourly decision bars, `N = 87` non-overlapping `8h` rebalances, 6 bps taker-equivalent all-in cost model with `gross - fee - slippage == net` and `identityResidualBps = 0.0`). Every candidate failed the standalone full-cost gate (`net > 0 bps`, `sharpeNet6bp >= 1.5`, `DSR >= 0.95`, `BH q <= 0.10`) and was retained as `falsified_retained`:

| # | Candidate Slug (`expressionKind`) | Max `train` `\|rho\|` (vs Baseline) | Gross (`bps`) | Fee (`bps`) | Slip (`bps`) | **Net 6bp (`bps`)** | Sharpe 6bp (`MaxDD%`) | `train`-Orthog. Inc. RankIC 24h / **Inc. Net 6bp** (`train R²`) | Bailey-LdP DSR / BH `q` (`N = 37`) |
| -: | --- | --- | -: | -: | -: | -: | -: | --- | --- |
| 4 | `r28_p3_fund_vel_24h_vs_72h` (`rust_factor_ast`) | `0.581612` (`r28_fund_cum_24h`) | `-180.6` | `51.5` | `25.6` | **`-257.7`** | `-3.863` (`3.678%`) | `+0.01218` / **`+152.9 bps`** (`+236.0 bps` gross, Sharpe `2.396`, `R² = 0.734646`) | `0.000476` / `1.0000` |
| 6 | `r28_p3_oi_accel_12h_72h` (`rust_factor_ast`) | `0.453346` (`r28_oi_ret_24h`) | `+71.2` | `61.5` | `30.6` | **`-20.9`** | `-0.333` (`1.286%`) | `+0.01366` / **`-264.3 bps`** (`-168.0 bps` gross, Sharpe `-6.752`, `R² = 0.434862`) | `0.012065` / `1.0000` |
| 7 | `r28_p3_prem_minus_fund_carry_24h` (`rust_factor_ast`) | `0.754373` (`r28_prem_ma_24h`) | `-237.5` | `26.9` | `12.8` | **`-277.2`** | `-2.761` (`3.622%`) | `-0.00632` / **`-169.2 bps`** (`-97.4 bps` gross, Sharpe `-2.091`, `R² = 0.838748`) | `0.000625` / `1.0000` |
| 8 | `r28_p3_vol_scaled_oi_x_ret_12h` (`python_panel_transform`) | `0.347868` (`r28_oi_x_ret_24h`) | `-375.9` | `55.3` | `27.5` | **`-458.7`** | `-10.362` (`5.076%`) | `-0.00993` / **`-450.1 bps`** (`-365.0 bps` gross, Sharpe `-10.734`, `R² = 0.093850`) | `0.000000` / `1.0000` |
| 9 | `r28_p3_tv_weighted_ret_asym_24h` (`python_panel_transform`) | `0.701137` (`r28_ret_24h`) | `-88.1` | `49.5` | `33.7` | **`-171.3`** | `-2.029` (`3.813%`) | `+0.00541` / **`+163.3 bps`** (`+243.1 bps` gross, Sharpe `1.741`, `R² = 0.515077`) | `0.002872` / `1.0000` |

### 4.4 Evaluated Candidate Cryptographic Digests (`falsified_retained`)

| # | Candidate Slug | `canonicalDefinitionDigest` (SHA-256) | `immutabilityDigest` (SHA-256) | `featureMatrixDigest` (SHA-256) |
| -: | --- | --- | --- | --- |
| 4 | `r28_p3_fund_vel_24h_vs_72h` | `30be93115c7cd2c0483bdec213892811cb8c43f7740dc6cd2e553ed376b3ff11` | `c1d5a8533180347cd7a1e90d32110446c26923e30a07827328eaa5bff3458987` | `996b5f71f15bf66a63f1885c51bbbcf59a89da52e372e2f75248143193e0a877` |
| 6 | `r28_p3_oi_accel_12h_72h` | `63c77002990be582d53982518c34bbdb8bcfe25f5a40648c9381083cd84c3e0e` | `c989d75c4c46be30d066bb2ba8774d7c930751d86e28d4c7ff7ae5c354b2f233` | `7506c7a48e67f39f9892be205b858e458d3af8a1bf7da12b3566e89dda30059d` |
| 7 | `r28_p3_prem_minus_fund_carry_24h` | `37575c46b4887dd895a66946b1a5806cdd20411d9cb096fc3204deddcb45da46` | `a085ce3c7b79de6e9024ada7e359f74b8f86867ca72e7813342eb19abdb6db16` | `7b0e5b0d304446d4db3b1070f5dbb358694ebfab29c951d26d50981b37ee5b66` |
| 8 | `r28_p3_vol_scaled_oi_x_ret_12h` | `5b7df0d418d2ae1e05a12244e341af7e241a9c6e5dba6d941c0bd12e891c0d0d` | `58b9127e44940bd6dc8862874ae1ce725566ce82e811467772e204ad9a876043` | `438087dafe7b623d10f347b6c4a44198134fc0cf0f85189f18818219a8152967` |
| 9 | `r28_p3_tv_weighted_ret_asym_24h` | `a7fa90a77ffd8e00596930105f09cca3e9ff69f1dab19c0fba8f0ef5007f47a1` | `a31911862f44398a5f9f26b22199b4be51937c4666505597f5d4f6e2d7c368d1` | `ae17c35712e57c47b908c29ad51f3c226bc56c2a303d18a9e78447338c9a93a8` |

### 4.5 Zero-Fit Failure Attribution (`r28_feedback_consumer.py`)

- All `10` candidate `canonicalDefinitionDigest` values (the `5` pre-evaluation digests in §4.2 and the `5` evaluated digests in §4.4) are recorded as blocked against duplicate re-registration in subsequent rounds.
- **Cost-erased gross edge (`costs_erased_gross`):** Only `r28_p3_oi_accel_12h_72h` achieved positive standalone gross return (`+71.2 bps`). Under the `6 bps` fee-rate assumption, cumulative sample-window cost (`61.5 bps` venue fee + `30.6 bps` slippage = `92.1 bps`, average daily turnover `1.058`) turned it negative (`-20.9 bps`); holding gross return constant at `+71.2 bps`, cumulative sample-window cost would have to decline from `92.1 bps` to `71.2 bps` to break even—a cumulative cost reduction of `20.9 bps` (approximately `22.7%`, i.e., `20.9 / 92.1`), without inferring any turnover reduction figure.
- **Non-positive standalone gross return (`nonpositive_gross`):** The other four evaluated candidates (`r28_p3_fund_vel_24h_vs_72h`, `r28_p3_prem_minus_fund_carry_24h`, `r28_p3_vol_scaled_oi_x_ret_12h`, `r28_p3_tv_weighted_ret_asym_24h`) produced negative standalone gross returns (`-180.6 bps`, `-237.5 bps`, `-375.9 bps`, `-88.1 bps`) and are excluded from cost-only calibration retries.
- **Orthogonalized residual signal:** Fitted strictly on `train` against the `26` baseline R28 factors, `r28_p3_fund_vel_24h_vs_72h` (`+152.9 bps` incremental net, Sharpe `2.396`, `R² = 0.734646`) and `r28_p3_tv_weighted_ret_asym_24h` (`+163.3 bps` incremental net, Sharpe `1.741`, `R² = 0.515077`) showed positive residual signal on `inner_dev`. Because standalone net returns and multiple-testing scores failed, both remain `falsified_retained`.

---

## 5. Sample Limitations, Consumption Boundary, and Deterministic Reproducibility

1. **Single 29-Day Non-Sealed `inner_dev` Window (`N = 696` hourly decision bars, `N = 87` `8h` rebalances):** Strict source isolation prior to `2026-09-01T00:00:00Z` limits `inner_dev` to `2026-08-01T00:00:00Z .. 2026-08-29T23:00:00Z` open (`availableAt <= 2026-08-30T00:00:00Z`, `+24h` label `availableAt <= 2026-08-31T00:00:00Z`, `24.0h` post-label purge before `2026-09-01T00:00:00Z`). Zero sealed holdout bars (`>= 2026-09-01T00:00:00Z`) were read, zero candidates were promoted, and zero live trading occurred.
2. **Consumed Window Boundary for Future Evaluation (`MondayV3 P4`):** Bar indices `1464..2159` (`2026-08-01T00:00:00Z .. 2026-08-29T23:00:00Z` open) have now been consumed by both P2 model baselines and P3 factor factory evaluations. Subsequent P4 multi-fold or equal-budget researcher A/B evaluation **must use a genuinely unseen, non-overlapping evaluation corpus** rather than reusing `1464..2159` as an out-of-sample gate, must start from `priorCumulativeTrials >= 38`, and must enforce the `10` blocked `canonicalDefinitionDigest` values.
3. **Deterministic CPU Reproducibility Command (in `proerror77/monday-foundry-solution`):**
   Supply local copies of the verified `.npz` (`ab8290ad87b251ad3ad3adec840b4511794772938a7376db4c6be8fa9efb3ba1`) and `export_manifest.json` (`e4cdc32243733f35988cd4f5fc6d503b53a49333cc8c157e17350dc212d05abe`). The archived proof ran at `1c25656cf67295096c8fe72fb4367beb751abaea`; the equivalent mainline commit `4f1df45823298b75307778c7c8a40d5fb95a190a` carries byte-for-byte identical runner and frozen rules files:
   ```bash
   PYTHONDONTWRITEBYTECODE=1 python3 -B research-pipeline/v3-rsi/run_p3_r28_factor_factory.py \
     --readback-npz <local_verified_npz_path> \
     --readback-manifest <local_verified_manifest_path> \
     --rules research-pipeline/v3-rsi/p3-r28-factory-rules.v1.json \
     --output-dir <local_output_dir> \
     --declared-code-commit-sha 4f1df45823298b75307778c7c8a40d5fb95a190a \
     --require-verified-code-commit
   ```
