# Unbounded Channel Audit

Date: 2026-07-13
Scope: `market-core`, `risk-control`, `strategy-framework`, `apps`, `data-pipelines`

Command:

```bash
rg -n "unbounded_channel|UnboundedSender|UnboundedReceiver" \
  market-core risk-control strategy-framework apps data-pipelines -S
```

Guard command, also wired into the root `Rust HFT Engine Fast Lane` CI job:

```bash
cargo test -p hft-engine --test queue_topology_contract --locked
```

Classification:

- `test/demo`: acceptable outside production hot path.
- `control-plane acceptable`: acceptable for commands, lifecycle control, or
  low-rate management paths. Revisit only if it begins carrying market data,
  order acks/fills, or hot strategy traffic.
- `must-fix before live`: production market-data, execution feedback, or trading
  state path that needs a bounded policy before live trading.

## Findings

| File | Usage | Classification | Rationale / next action |
| --- | --- | --- | --- |
| `market-core/engine/src/execution_queues.rs` | engine-applied execution-stream generation acknowledgements | control-plane acceptable | One `u64` acknowledgement per stream attach or recovery generation, never per order/fill. Execution reports remain on the bounded SPSC ring; the low-rate ack prevents reopening before OMS/portfolio/risk application. |
| `market-core/engine/src/execution_worker/mod.rs`, `market-core/engine/src/execution_worker/builder.rs` | `UnboundedReceiver<ControlCommand>` and `unbounded_channel()` for worker control handles | control-plane acceptable | Low-rate worker control path, not order intent or execution feedback. Keep separate from hot path; do not carry market data or reports here. |
| `market-core/engine/src/execution_worker/tests/mod.rs`, `market-core/engine/src/execution_worker/tests/admission.rs`, `market-core/engine/src/execution_worker/tests/control_reconcile.rs`, `market-core/engine/src/execution_worker/tests/streams.rs`, `market-core/engine/src/execution_worker/tests/submission.rs` | worker unit test control channels | test/demo | Unit tests driving low-rate `ControlCommand` channels against `ExecutionWorker`. |
| `market-core/engine/src/execution_worker/tests/submission/priority.rs` | worker priority tests | test/demo | Finite command bursts exercise emergency cancellation, backlog saturation, and private stream isolation. No production sender. |
| `market-core/engine/src/lib.rs`, `market-core/engine/src/engine_setup.rs` | sends pause transitions through the existing worker control handle | control-plane acceptable | One intake-disable command per Engine pause transition, plus initial binding and emergency entry. Reports and orders stay on their bounded queues; no market event payload is sent here. |
| `market-core/engine/src/tests/canonical_book.rs`, `market-core/engine/src/tests/dispatch.rs`, `market-core/engine/src/tests/feed_validity.rs` | strategy, canonical book, and `FeedValidityGate` cancel-all unit test control channels | test/demo | Unit tests asserting low-rate `ControlCommand::CancelOrders` delivery from `Engine`. |
| `market-core/engine/src/execution_control/mod.rs`, `market-core/engine/src/execution_control/commands.rs` | sends emergency, pause, resume, cancel, and reconciliation commands to execution workers | control-plane acceptable | Human/ops lifecycle commands only. Market data, order intents, acks, fills, and private reports use separate bounded queues. |
| `market-core/engine/src/execution_control/tests/mod.rs`, `market-core/engine/src/execution_control/tests/bootstrap.rs`, `market-core/engine/src/execution_control/tests/commands.rs`, `market-core/engine/src/execution_control/tests/reconcile.rs` | execution control unit test channels | test/demo | Unit tests verifying control-plane emergency, pause, replace, reconcile, and bootstrap commands. |
| `market-core/runtime/src/system_builder/runtime_lifecycle.rs` | stores execution-worker control senders | control-plane acceptable | Sender registry for worker lifecycle/control. Acceptable while it remains command-only. |
| `market-core/runtime/tests/integration/risk_reservations.rs` | synthetic reconciliation control request/reply | test/demo | Each test answers one low-rate worker control request. Order intents and execution reports use the real bounded Engine queues. No venue I/O occurs. |
| `market-core/runtime/tests/integration/risk_readback_atomicity.rs` | deterministic reconciliation/cancellation interleaving | test/demo | One synthetic worker snapshot reply drives the Mutex FIFO regression. This is not a production event channel. |
| `market-core/runtime/tests/integration/gbdt_wick_paper_e2e.rs` | deterministic strategy-cancel control channel in paper replay test | test/demo | Captures low-rate `ControlCommand::CancelOrders` emitted by Engine during deterministic paper replay tests. Order intents and execution reports use bounded queues. |
| `market-core/runtime/tests/integration/oms_capabilities_reject_policy_e2e.rs` | protective cancel-all control channel in submit-reject policy E2E test | test/demo | Captures low-rate `ControlCommand::CancelOrders` emitted by Engine on Fatal submit-reject escalation. Private stream events, order intents, and execution reports use bounded channels. |
| `apps/live/tests/gbdt_wick_deployment.rs`, `apps/live/src/helpers/sentinel.rs` | deterministic control-channel tests in signed deployment boot and Sentinel Stop unit tests | test/demo | `#[cfg(test)]` channels capturing low-rate `ControlCommand::SetIntake` and `ControlCommand::CancelOrders` emitted by `ExecutionControlHandle` / `Engine`. Order intents and execution reports use bounded queues. |
| `market-core/runtime/src/system_builder/simulated_execution.rs` | simulated execution event stream | fixed in Q2 local slice | Converted to bounded `tokio::mpsc::channel` with `try_send`, full/closed errors, and a bounded-queue regression test. |
| `data-pipelines/adapters/adapter-bitget/src/bitget_stream.rs` | adapter event sender and stream channel | fixed in Q2 local slice | Converted generic Bitget stream output to bounded `tokio::mpsc::channel` with `try_send` and `BITGET_EVENT_QUEUE_CAPACITY`. Dedicated `latency_audit` remains the p99 evidence path. |
| `data-pipelines/adapters/adapter-bitget/src/zero_copy_stream.rs` | zero-copy adapter event sender and tests | fixed in Q2 local slice | Converted to bounded `tokio::mpsc::channel` with `try_send` and `BITGET_EVENT_QUEUE_CAPACITY`. |
| `data-pipelines/adapters/adapter-binance/src/lib.rs` | adapter stream channel | fixed | Bounded `tokio::mpsc::channel`; snapshot and delta delivery await capacity so sequence-bearing L2 updates are not silently dropped. |
| `data-pipelines/adapters/adapter-bybit/src/lib.rs` | adapter stream channel | fixed | Bounded `tokio::mpsc::channel`; snapshot and delta delivery await capacity so sequence-bearing L2 updates are not silently dropped. |
| `data-pipelines/adapters/adapter-lighter/src/lib.rs` | adapter stream channel | must-fix before live MD path | Same adapter output risk; classify before any live use. |
| `data-pipelines/adapters/adapter-asterdex/src/lib.rs` | adapter stream channel | must-fix before live MD path | Same adapter output risk; classify before any live use. |
| `data-pipelines/adapters/adapter-grvt/src/lib.rs` | adapter stream channel wrapped as stream | must-fix before live MD path | Same adapter output risk; bounded stream conversion needed before production use. |
| `data-pipelines/adapters/adapter-predict-fun/src/lib.rs` | delayed-response regression test synchronization | test/demo | The `#[cfg(test)]` server sends one unit notification when its first orderbook request starts. Production market-event output uses a bounded channel with backpressure. |
| `data-pipelines/adapters/adapter-replay/src/lib.rs` | replay adapter channel | test/demo | Replay is offline and not a live latency authority path. Keep deterministic and avoid using as live queue. |
| `data-pipelines/evm-chain-feed/tests/evm_chain_feed_e2e.rs` | protective cancel-all control channel in EVM chain-feed E2E test | test/demo | Captures low-rate `ControlCommand::CancelOrders` emitted by `Engine` when on-chain reorg or window-drift faults trip `FeedValidityGate`. Production EVM WS streams use bounded `tokio::sync::mpsc::channel`. |

## Current Safe Boundary

The low-latency evidence path does not depend on these generic unbounded adapter
streams:

- Bitget `latency_audit` uses a bounded raw queue and dedicated engine thread.
- Bitget generic `MarketStream` now uses bounded output as well; full queues
  drop stale market events with a warning instead of growing memory without
  bound.
- Binance and Bybit generic market streams use bounded channels with lossless
  backpressure for sequence-bearing L2 events.
- Engine execution queues use bounded SPSC queues for `OrderIntentEnvelope` and
  `ExecutionEvent`.
- Simulated execution now uses bounded event output; paper/shadow code can no
  longer hide unbounded order-report buildup.
- Binance fast lane has its own correctness/replay path; generic Binance stream
  output is now bounded, but the Binance Linux latency runner is still needed
  before production p99/p999 claims.

## Required Q2 Fixes

- Convert the remaining non-Binance/non-Bitget adapter outputs used by any
  trading runtime to bounded queues or an explicit latest-wins policy.
- Keep `cargo test -p hft-engine --test queue_topology_contract --locked` in CI
  so new unclassified `unbounded_channel` usage fails before merge.
- Keep `ControlCommand` unbounded only while it remains low-rate control-plane
  traffic and never carries market data, order reports, fills, or hot signals.
