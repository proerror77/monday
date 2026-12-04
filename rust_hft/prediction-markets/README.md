# Prediction Markets Module

Prediction markets are integrated into the [Monday repository](https://github.com/proerror77/monday)
at `rust_hft/prediction-markets`. This module owns event-settlement research,
replay, probability models, and operator tooling. Polymarket and other prediction
exchanges are venue Adapters in the same Monday system, not separate products.

The nested Rust workspace keeps the imported code buildable on Rust `1.98.1` while
it is migrated by capability. It is a transitional build seam, not a second
production authority. Imported paper/runtime contracts remain migration debt;
they may only shrink and cannot gain a concrete venue Adapter. Existing `ploy-*`
names are compatibility identifiers; new crates and entrypoints use functional
Monday names.

The durable runtime, research plane, data diagnostics, training, evaluation, and
operator utilities are Rust today. New code can also use Python
([ADR-0006](../../docs/architecture/ADR-0006-python-allowed.md)). TypeScript is
limited to `ploy-frontend`. There is no nested historical workflow authority.

The authoritative prediction-research LoopRun and binary-probability model are
implemented in `crates/ploy-research`. The LoopRun owns bounded proposal evidence;
the Burn model owns only event-disjoint supervised training and out-of-sample
probability metrics. Neither owns promotion or execution authority.

## Execution seam

Monday's `rust_hft` runtime is the only production authority for risk, OMS,
reconciliation, cancellation, replacement, and order execution.

- Compatibility-daemon live trading is disabled in code, not only by documentation or configuration.
- `PloyDaemon::boot` installs a canonical boundary that rejects probe, submit, cancel, replace,
  and fill-reconciliation operations.
- `ploy-platform-runtime::canonical_execution` owns the fail-closed boundary and
  deterministic test fake; its private-key, CLOB SDK, account-readiness, and real
  order implementation are absent. Real Polymarket execution exists only in
  Monday's canonical Adapter.
- The standalone Node account-operation tools are retired. Polymarket account,
  order, cancellation, and reconciliation operations belong to `rust_hft`.
- `RuntimeMode::Live` always exits fail-closed; compatibility live OMS
  submit/cancel/replace immediately reject with `MONDAY_EXECUTION_DISABLED` and never
  call a venue client. Monday runtime remains the only production execution path.
- The only prediction-market CI authority is the root `.github/workflows/ploy-ci.yml` workflow.
- `scripts/install-platform-service.sh` is a fail-closed compatibility tombstone;
  it cannot install or enable the former standalone service.

Live configuration examples and legacy deployment assets are archived under
`docs/archive/standalone-operations` for historical analysis. They are not
approved Monday deployment entrypoints.

## Supported development scope

The active prediction-market scope inside Monday is:

- research, replay, backtesting, and evidence generation;
- governed native Rust probability-model training via the
  [Burn binary research lane](docs/BURN_BINARY_RESEARCH.md);
- prediction-market data and event contracts;
- paper-mode control-plane and operator flows;
- frontend and sidecar development;
- typed intent handoff work that preserves Monday's execution authority.

Any future attempt to connect a prediction-market strategy to real execution requires a separate reviewed
change in Monday. That change must define the handoff into `rust_hft`, restore secrets
and protected environments from an authoritative source, and prove fail-closed risk,
OMS, reconciliation, and approval gates.

## Workspace layout

- `apps/new-ployd`: paper/control-plane daemon entrypoint
- `apps/new-ploy-runner`: replay, backtest, dry-run, and research runner
- `apps/ploy-agent-sidecar`: crash-safe, prompt-only research-agent queue worker;
  contracts that require external evidence adapters fail closed until those
  Rust adapters are bundled with the release
- `apps/ployctl`: operator client
- `apps/ploytui`: terminal operator console
- `crates/ploy-*`: compatibility-named research, strategy, and operator crates;
  order/account truth lives in `hft-oms-core` and `hft-portfolio-core`
- `ploy-frontend`: operator frontend
- `contracts`: shared JSON schemas
- `config`: retained strategy and deployment examples
- `docs`: current module docs plus explicitly archived standalone material,
  including former deployment and infrastructure trees

## Local development

Run Rust commands from this directory. The workspace is pinned to Rust `1.98.1`.

```bash
cargo +1.98.1 metadata --locked --no-deps
cargo +1.98.1 fmt -p ploy-platform-runtime -p ploy-daemon-host -- --check
cargo +1.98.1 test --locked -p ploy-platform-runtime -p ploy-daemon-host
cargo +1.98.1 check --locked -p new-ploy-runner --features full
```

Use package-scoped checks for ordinary development. Workspace-wide and database-backed
matrices belong to migration closeout or the root prediction-market CI workflow.

The prediction snapshot must consume a typed Rust data audit; a hand-written
status is rejected:

```bash
MONDAY_RESEARCH_DATABASE_URL="${MONDAY_RESEARCH_DATABASE_URL:?required}" \
  cargo run -p ploy-market-data --features audit \
  --example market_data_gap_audit -- \
  --start-ts 2026-07-01T00:00:00Z \
  --end-ts 2026-07-02T00:00:00Z \
  --symbols BTCUSDT,SOLUSDT \
  --output /tmp/prediction-data-audit.json
```

The report separately proves Binance spot/aggTrade/L2, Chainlink, Polymarket
full depth, and official settlement coverage. Query failures are unavailable
evidence, not zero missing rows.

The full runner remains non-executing in Monday:

```bash
cargo +1.98.1 run -p new-ploy-runner --features full -- \
  run --config config/strategies/02-pm5d.v4-dryrun.toml --dry-run
```

Frontend checks:

```bash
npm --prefix ploy-frontend ci
npm --prefix ploy-frontend run contracts:check
npm --prefix ploy-frontend run lint
npm --prefix ploy-frontend run build
```

Rust sidecar checks:

```bash
cargo +1.98.1 test --locked -p ploy-agent-sidecar
cargo +1.98.1 clippy --locked -p ploy-agent-sidecar --all-targets --no-deps -- -D warnings
```

Do not start a local PostgreSQL service for routine migration validation. Database-backed
lanes run in the root [PLOY CI workflow](../../.github/workflows/ploy-ci.yml).

## Migration and provenance

- [Migration record](MIGRATION.md)
- [Adaptation manifest](MIGRATION_ADAPTATIONS.md)
- [Monday integration boundary](../../docs/architecture/PREDICTION_MARKETS.md)
- [Archived standalone README](docs/archive/standalone-source-2026-07-13/README.md)

The import is an adapted snapshot of PLOY
`8ce4e0f150173a44030294101f4b1371cbdf80bc`, not a claim that every tracked
blob is byte-identical at its current path. The manifest records changed, renamed,
replaced, and omitted material with hashes and reasons.
