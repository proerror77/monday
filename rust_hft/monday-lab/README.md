# Monday Lite v3 (`monday-lab`)

Streamlined 4-plane CEX LOB research & evaluation pipeline defined in [ADR-0002](../../docs/architecture/ADR-0002-monday-lite-v3-pipeline.md).

## Components

- **Pure Rust (`src/`)**:
  - `src/lib.rs`: Single source of truth for causal 36-factor computation (`Factor36State`), Siamese GRU/TCN multi-seed ensemble inference (`EnsembleEntryModel`), Bellman 44-dim dynamic exit (`ExitNet44`), and automated 7-Gate scoring (`evaluate_seven_gates`).
  - `src/bin/monday_lab_extract.rs`: Parallel 36-factor extractor (`ob200.zip` + `trades.csv.gz` + causal `+300s` OI / `+60s` Basis -> `MTCN0036` Dev binary + 4-horizon IC audit).
  - `src/bin/monday_lab_gate.rs`: Tick-by-tick millisecond L2 queue-depletion simulator across `12ms / 25ms / 50ms` + `100% Taker` stress -> automated `PROMOTE / REJECT` verdict appended to `ledger.jsonl`.
  - `src/bin/monday_collector.rs`: 24/7 read-only 7-stream Bybit (`ob200`, `publicTrade`, `tickers` 1s OI/Funding/Basis, `allLiquidation`) + Binance (`bookTicker`, `aggTrade`, `!forceOrder@arr`) collector.
- **Offline Cloud GPU Trainer (`trainer/`)**:
  - `train_colab_gpu.py`: Parameterized multi-seed Siamese GRU/TCN trainer running strictly on Colab GPU against Dev/Val tensors ONLY (Sealed Holdout never leaves the evaluation host).
  - `run_pipeline.py`: Single-command end-to-end orchestrator driven by one TOML spec (`experiments/*.toml`).

## Usage

```bash
# 1. Build & verify Pure-Rust core
cargo test --all-targets
cargo clippy --all-targets -- -D warnings
cargo build --release --bin monday_lab_extract --bin monday_lab_gate

# 2. Run one full multi-regime experiment (on ephemeral cloud Research Worker + Colab GPU)
python3 trainer/run_pipeline.py \
  --spec experiments/exp001_crypto_14d.toml \
  --work-dir /data/monday_lab_work \
  --bin-dir target/release
```
