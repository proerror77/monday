# Strategy B shadow recovery and handoff

**Status** Offline drill only. Keep the original Tokyo Paper process as the sole writer.
[ADR-0007](ADR-0007-trading-ownership.md) defines ownership and the migration gates.

## Reproduce a restart

Use a reviewed local build of [paper_shadow](../../rust_hft/strategy-framework/strategies/gbdt_wick/examples/paper_shadow.rs).
Use Python 3.10 or later on a POSIX host.
Freeze a complete JSONL journal with the original header and at least 1,508 consecutive closed minutes.
Preserve the observed decision clocks and thresholds. Verify data availability at each clock separately.
Obtain the expected executable and journal digests from independent evidence before the drill.
Supply read-only copies of the original Python runner and its decompressed model.
The drill checks their pinned SHA-256 values without importing or running them.

```bash
tests=rust_hft/strategy-framework/strategies/gbdt_wick/tests
PAPER_SHADOW="$BINARY" python3 -B "$tests/shadow_recovery_test.py" -v
python3 -B "$tests/shadow_recovery.py" \
  --binary "$BINARY" --binary-sha256 "$BINARY_SHA256" \
  --journal "$JOURNAL" --journal-sha256 "$JOURNAL_SHA256" \
  --paper-source "$PAPER_SOURCE" --paper-model "$PAPER_MODEL"
```

1. Run the entire journal once. Save the uninterrupted decisions in memory.
2. Start a fresh child in a temporary directory. Wait for each decision after warm-up.
3. Kill that child after the third-last decision. Require its complete output prefix to match the reference.
4. Compare full replay with a restart from the retained history ending at the checkpoint. Both include two subsequent bars.
5. Require identical metadata and every decision field except elapsed nanoseconds at the checkpoint and both following closes.
6. Reject missing, duplicated, corrupted, misaligned or divergent evidence. Preserve the original journal and record the failure.

The earliest relevant trigger can occur 60 closes before the checkpoint.
Its decision can lag its close by 59,999 ms. A trigger 61 closes back has expired.
The earliest relevant trigger needs 1,445 bars, including its own close.
The test deliberately removes one bar to demonstrate premature eligibility.
Keep at least 1,505 bars through the checkpoint.
An expired deadline remains part of the observed state.
Subtract the cooldown from the verified deadline and round down to the trigger minute.
Extend the replay to include the entire 1,445-bar window ending at that trigger.
This may require the full journal. Never invent a missing trigger or clear an expired deadline.
Reject disagreement in any compared field, including floating-point history.
This comparison covers the supplied trace only. It cannot prove equivalence for arbitrary future streams.

Measure seven alternating pairs after one warm pair. Report process startup through output EOF and exit, including model load and pipe I/O.
Exclude journal preparation, result comparison and the initial kill. Compare the same endpoint and report both history lengths.
A successful run always emits `switch_authorized=false`. Keep the exact binary and journal hashes with the timing samples.

## Before any writer transition

Any missing evidence blocks handoff. Keep Shadow isolated from Paper files, venue credentials, orders and ledger writes.

- Reconcile deployed and candidate ordering on ties. Check the exact runner, model, schema and symbol digests.
- Independently verify consecutive input clocks, data availability, freshness and signal outputs over the approved observation interval.
- Verify rolling scores, threshold state, quotes, fills, positions, cash, fees, breakers and risk latches against independent records.
  A supplied threshold cannot establish rolling parity. A period without fills cannot verify fill handling.
- Demonstrate gap detection, reconnect, restart and rollback with the intended account state, including open positions and pending events.
- Require approved validation, promotion, allocation, risk, deployment, revocation checks and a separate authorization for the specific transition.
- Pin both runtime artifacts, configurations, environment, service identity, checkpoint and journal cursor before handoff.
  Recheck them immediately before any authorized write. Stop on drift.

## Single writer and rollback

The authorized controller must quiesce the old writer and independently verify its fence before admitting another writer.
Preserve an immutable ledger checkpoint and the last committed event identity.
On gaps, duplicates, unexpected balances, stale evidence or health failure, stop admission.
Fence the candidate and account for all subsequent writes before restoring any previous writer.
Verify the exact rollback identity, reconcile the journal and prove one owner, advancing clocks and matching balances after recovery.
Keep both writers paused if ownership or state is uncertain.
The offline child has no account ledger. This drill cannot establish a live fence, recover account state or approve a cutover.
