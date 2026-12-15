# ADR-0007 — Trading ownership and the Strategy B migration

**Decision date** 2026-12-16

**Scope** Architecture and acceptance criteria for Monday V2. This decision grants no deployment, promotion or trading authority.

[ADR-0005](ADR-0005-foundry-ontology.md) keeps MDN Foundry as the only Ontology engine.
[ADR-0006](ADR-0006-python-allowed.md) permits both Python and Rust in production.
Use Rust for the deterministic trading path defined below. Keep Python available for research and offline comparison.

## Ownership

| Decision or fact | Authority | Handoff |
| --- | --- | --- |
| Plans, validation, promotion and allocation | MondayV2 in MDN Foundry | Query reads facts. Function derives a reusable decision. Action rechecks its guards under the write lock and records the transition. |
| Candidate and training evidence | Research worker under an approved plan | Python explores features, trains models and exports frozen artifacts. The registry binds each training run to its artifact digest. |
| Strategy identity | MondayV2 `StrategyVersion` | Pin code, parameters and model identity. An independent evaluator checks the frozen candidate. A trainer cannot approve its own artifact. |
| Deployment intent | MondayV2 `StrategyDeployment` | The host pulls the exact revision, version, approved allocation, risk evidence and current approval. |
| Signing and host operation | Authorized Monday signer and host executor | The signer binds an immutable bundle to a signed deployment envelope. The executor runs only allowlisted host commands. |
| Order admission and execution | Rust runtime | Apply local hard limits to every order. Only the admitted execution adapter may send venue orders or cancels. |
| Order and account state | Rust `AccountLedger` and OMS | The ledger owns reservations, balances and positions. OMS tracks order lifecycle. Risk borrows the ledger view. Reconcile against venue reports. |
| Observed deployment and performance | Running host and independent reader | Publish receipts and timestamped snapshots asynchronously. MondayV2 retains the observed projection separately from desired state. |

The [solution repository](https://github.com/proerror77/monday-foundry-solution) defines MondayV2.
Keep training grants, holdout isolation and revocations in force.
Ontology actions cannot sign, send orders, change active risk limits, or pause or resume the runtime.
The host retains local control. Never wait for Foundry, a database, an agent or Python during a trading decision.

## Rust decision path

Market data enters the canonical book. Rust computes point-in-time features and frozen model scores.
The strategy maps scores to proposals. The engine applies trading mode, risk, reservations and execution checks.
Missing approval, failed reconciliation or unresolved account state blocks admission.

Share decisions across modes. Keep clocks, IDs, delivery and execution effects explicit.

| Mode | Input and effects |
| --- | --- |
| Replay | Recorded inputs and deterministic time. Simulate execution and keep replay state isolated. |
| Paper | Market observations with simulated execution and an isolated ledger. |
| Shadow | Observe a candidate separately, simulate execution and retain Shadow-scoped attribution. |
| Live | Use venue execution only after signed admission and every applicable gate. Keep `LiveSmall` size and slippage caps on every path. |

The existing Python Strategy B Paper process continues independently during migration.
Do not restart it, replace its model, write its state or attach a second ledger writer.
Use separate local inputs and temporary state for comparisons.

## Deployment and readback contract

1. Keep a blocked validation blocked. A registry entry or fresh portfolio snapshot cannot authorize promotion.
2. Verify the referenced version, allocation, risk assessment, reconciled snapshot and unexpired approval before activation.
3. Bind the content-addressed `monday.runtime_bundle.v1` to the signed envelope. Verify artifact identities, trusted keys, scope, expiry and revocations locally.
4. Check configuration and risk policy hashes. Persist the pre-activation audit and nonce reservation before runtime construction.
5. Require independent host evidence before recording activation. A command exit code or the word `active` alone is insufficient.
6. Match the activation identity below. On any missing or mismatched field, withhold activation confirmation.
7. Persist the receipt before sending it to Foundry. A retry must preserve identity and must never repeat the host operation.
8. Read back the recorded receipt and deployment state. Keep missing, stale or mismatched evidence out of successful activation claims.

### Migrating the activation reader

Upgrade any status-only reader before enabling the stricter executor. Plain `active` cannot prove which process started.
Require one JSON object from the independent reader. Obtain the fields from actual runtime state and its verified activation records.
Never echo the command arguments as evidence.

| Required field | Expected value |
| --- | --- |
| `observedState` | The string `active` |
| `deploymentId`, `revision` | Exact deployment and revision, both strings |
| `externalDeploymentId` | Requested external identity, or the executor-generated `{external_deployment_id}` when the intent supplied none |
| `targetRuntimeDeploymentRef`, `strategyVersionRef` | Exact target and strategy version |
| `codeDigest`, `configDigest` | Bound code and deployment configuration digests |
| `modelDigest` | Exact frozen model digest when the strategy version declares one |

These are acceptance requirements. A local test cannot establish a deployed host's conformance.
The [runtime entry point](../../rust_hft/apps/live/src/startup.rs) and the
[host executor](../../rust_hft/tools/foundry-seam/src/executor/mod.rs) enforce separate checks.

## P3 verification

Use the repository root and a checkout containing the stage under test.
Preserve input hashes, source revisions, model digest, row order and benchmark samples.
Alternate baseline and candidate runs on the same host. Report measured work and tail latency separately from network and venue time.

### P3-01 — Offline Paper comparison

Set `PAPER_SOURCE` to a local copy of a reviewed runner. Use its Python environment.
The comparator checks the source digest and frozen model. It does not start the network loop.

```bash
cargo build --manifest-path rust_hft/Cargo.toml --locked --release -p hft-strategy-gbdt-wick --example paper_replay
OMP_NUM_THREADS=1 python3 rust_hft/strategy-framework/strategies/gbdt_wick/tests/paper_compare.py \
  "$PAPER_SOURCE" "${CARGO_TARGET_DIR:-rust_hft/target}/release/examples/paper_replay" --pairs 7
```

Compare features, scores, breaker state, bids, rolling thresholds and exit reasons.
Use `--cases` for aligned gzip inputs. The timer covers features and scoring only.
Each window starts independently. Quotes and full fills for take-profit, stop and timeout probes are synthetic.
They cannot establish continuous state, venue matching, realized slippage or PnL parity.

### P3-02 — Frozen inference

`FrozenBatch` maps ordered rows to scores in caller-owned buffers. Discard all output on error.
Strategy B retains its LightGBM loader, thresholds and sizing. Other model families require their own validated input and artifact contracts.
Compare batch scores with scalar scores and the frozen Python reference. Test invalid dimensions and non-finite inputs.

```bash
cargo test --manifest-path rust_hft/Cargo.toml --locked -p hft-model-runtime --test gbdt_parity
cargo test --manifest-path rust_hft/Cargo.toml --locked --release -p hft-model-runtime --test gbdt_parity frozen_batch_latency -- --ignored --nocapture
```

### P3-03 — Feature contract

Use `monday.strategy_b.features.v1`. Require the 51 ordered feature names at model loading.
Feed 36 symbols in frozen order and warm up on 1,445 consecutive closed UTC minutes.
The exporter consumes JSON lines. Send the schema and symbols first, then each `bar_close_ms` with rows of open, high, low, close and turnover.
Check the metadata before consuming rows. Discard partial results on failure.
The source must prove availability at each close. The exporter checks alignment and completeness.
Compute in `f64`, map non-finite features to zero and consume the result as `float32` in Python.

```bash
cargo run --manifest-path rust_hft/Cargo.toml --locked --release -p hft-strategy-gbdt-wick --example feature_export < "$MINUTE_JSONL"
cargo test --manifest-path rust_hft/Cargo.toml --locked --release -p hft-strategy-gbdt-wick --test layer1_parity benchmark_feature_windows -- --ignored --nocapture
```


### P3-04 — Governance evidence

Exercise the executor against isolated host commands and a local Foundry test service.
Compare evidence-fetch latency at equal query counts and transport delay.
Test incomplete, expired and mismatched approvals, wrong host identity, receipt retry and failure propagation.

```bash
cargo test --manifest-path rust_hft/Cargo.toml --locked -p hft-foundry-seam --test integration executor_e2e
```

Keep the leaf CLI out of the live dependency graph. Report local contract tests and real readback separately.

### P4-01 — Deterministic turnover ranks

Compute `tv_rank_cs` from the last 1,440 bars. Ignore NaNs when computing the mean and map an absent mean to -1.
Sort ascending. Break equal means by frozen symbol index. Divide each zero-based ordinal by 35 and cast to `float32`.
This kernel rule does not authorize missing input bars. The replay and export boundaries still require complete, finite inputs.

Use a stable sort in Rust and explicit `np.argsort(..., kind="stable")` in Python.
On the zero-turnover fixture, NumPy 2.5.5 returned different symbol indices for the same mean vector.

| Ordering | First six indices |
|---|---|
| Default on the Tokyo x86 host | 5, 10, 15, 20, 8, 7 |
| Default on the ARM Mac | 10, 15, 5, 20, 7, 8 |
| Stable on both hosts | 5, 10, 15, 20, 7, 8 |

The Mac replay of the deployed source changed only ranks on the frozen edge case.
With all 36 turnovers equal, it also changed 32 model scores relative to Rust.
These are synthetic probes. The comparison does not establish a change in actual fills.

Test the frozen edge case, equal turnover and six interleaved groups against each pinned Python source separately.
The Rust test also checks missing means inside the kernel.
Set `RANK_CASES` to a new local gzip path and build the example as in P3-01.

```bash
cargo test --manifest-path rust_hft/Cargo.toml --locked -p hft-strategy-gbdt-wick --test layer1_parity turnover_rank
tests=rust_hft/strategy-framework/strategies/gbdt_wick/tests
python3 "$tests/turnover_rank_cases.py" > "$RANK_CASES"
OMP_NUM_THREADS=1 python3 "$tests/paper_compare.py" "$PAPER_SOURCE" \
  "${CARGO_TARGET_DIR:-rust_hft/target}/release/examples/paper_replay" --cases "$RANK_CASES"
```

The stable reference and the deployed default-sort source have distinct digests in `paper_compare.py`.
Save both results. Never substitute the stable reference for observations from the running Paper process.
**Keep cutover blocked** while deployed ranks diverge, even when scores agree.
Require continuous Shadow comparison, recovery checks, an approved transition and a rollback identity before changing Paper.
