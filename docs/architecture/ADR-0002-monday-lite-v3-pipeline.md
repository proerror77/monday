# ADR-0002: Monday Lite v3 — Streamlined LOB Research & 7-Gate Evaluation Pipeline

- **Status:** Accepted on branch `feat/monday-lite-v3-pipeline`
- **Date:** 2026-12-02
- **Supersedes:** Legacy CEX multi-step Campaign orchestration (`campaign-precheck` / `campaign-freeze` / `campaign-finalize` / K8s ACK Job / dual DuckDB+PG ledger / CPU-only fixed-horizon IOC replay) for high-frequency LOB perpetuals research.

## Context

Real-data Bybit perpetuals experiments revealed three structural mismatches in the legacy CEX Campaign stack:

1. **Governance overhead exceeded research throughput:** Running a single factor/model comparison required multi-stage manifests, K8s dispatch, dual-ledger bridges, and fixed-horizon CPU Burn jobs.
2. **Legacy modeling assumptions mismatched CEX microstructure:** Fixed holding horizons (`horizon_millis`) and IOC Taker replay cannot express Post-Only MakerChase L2 queue execution or pure dynamic order-flow / optimal-stopping exits.
3. **CPU-only training blocked modern sequence models:** Training 36-factor × 64-step Siamese GRU/TCN models over multi-week tick datasets requires cloud GPU acceleration.

## Decision

Establish **Monday Lite v3** (`rust_hft/monday-lab/`) as a 4-plane, config-driven pipeline that preserves Monday's four non-negotiable safety invariants while cutting orchestration bloat by ~80%:

```mermaid
flowchart LR
    L1["1. Data Lake<br/>Pure-Rust 24/7 Collector + Causal Archive"] --> L2["2. Research Pipeline<br/>experiment.toml -> Rust 36F Extractor -> Cloud GPU Trainer"]
    L2 --> L3["3. Auto-Gate & Ledger<br/>Pure-Rust Tick L2 Queue Simulator -> 7-Gate Pass/Fail -> ledger.jsonl"]
    L3 -->|"Human approval"| L4["4. Live Runtime<br/>Pure-Rust Execution + Atomic Amend + Hard Risk Caps"]
```

### Preserved Invariants
1. **Strict Trust Separation:** Research code (`rust_hft/monday-lab/`) never imports execution adapters, exchange secrets, or order-submission APIs.
2. **Causal Time Lock & Sealed Holdout:** Slow macro series (`5m OI` shifted `+300s`, `1m Basis` shifted `+60s`) are strictly causal. Holdout days never leave the local/ephemeral evaluation host and are never uploaded to GPU training environments.
3. **Append-Only Experiment Ledger:** Every run writes an immutable, SHA-256-bound `ledger.jsonl` entry regardless of `PROMOTE` or `REJECT`.
4. **Rust Execution Parity:** Acquisition, 36-factor computation, tick-by-tick L2 queue backtesting, 7-gate scoring, and live trading remain **100% Pure Rust**.

### Explicit Language & Compute Boundary
- **Pure Rust (`rust_hft/monday-lab/src/`):** Multi-stream acquisition, 36-factor causal extraction, zero-allocation GRU/TCN/Exit inference, millisecond L2 `ob200` queue-depletion simulator, and 7-gate ledger verdict.
- **Offline Cloud GPU Training (`rust_hft/monday-lab/trainer/`):** Parameterized Python/PyTorch trainer executed on ephemeral Colab GPU (reading ONLY Dev/Val binary tensors) and exporting deterministic frozen JSON `ModelBundle` artifacts.
- **Host Isolation & Cloud Provider Preference:** Live trading (`bybit-100usd-paper-tokyo`) and 24/7 data collection (`the Tokyo collector host`) never execute heavy backtests. Multi-week extraction/backtests run on an ephemeral cloud Research Worker (**GCP Compute Engine preferred first**, dedicated project `monday-research-lab-2026`, zone `asia-northeast1-a`, e.g., `e2-standard-8` / `c3-standard-8`, auto-deleted upon completion) paired with Colab GPU, with zero load on developer laptops.

### Mandatory 7-Gate Promotion Standard (`monday_lab_gate`)
A Challenger `ModelBundle` receives `PROMOTE` if and only if **all 7 automated gates pass** on unseen multi-day Sealed Holdout:
1. **Multi-Day Net Edge:** Multi-day Holdout net PnL > 0 AND beats baseline/Champion (`net_bps` or `net_pnl_usd`).
2. **Cross-Symbol Breadth:** `>= 60%` of traded symbols positive AND portfolio stays positive after removing the single highest-earning symbol.
3. **Latency Robustness:** Net PnL degradation from `12ms` to `50ms` order arrival latency is `< 15%`.
4. **Anti-Queue-Illusion Stress (`100% Taker`):** Walking live `ob200` depth on both entry and exit retains positive gross edge (`gross_bps > 0`; and `net_pnl >= 0` on Zero-Fee tracks).
5. **Tail Risk Cap:** Worst-symbol loss and max single-day drawdown stay within the configured risk cap.
6. **Multi-Day Consistency:** Positive-PnL days across Holdout `>= 60%`.
7. **Shadow Parity (Pre-Cutover):** Verified separately via 24h read-only live shadow paper before live runtime cutover.
