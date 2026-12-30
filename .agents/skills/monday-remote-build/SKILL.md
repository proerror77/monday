---
name: monday-remote-build
description: Choose scoped Monday Rust checks or run an explicitly assigned remote build. Selecting a command does not authorize execution or provisioning.
---

# Monday Rust builds

For command selection, inspect the package in the [unified workspace](../../../rust_hft/Cargo.toml)
and follow [Rust instructions](../../../rust_hft/AGENTS.md). From the repository root,
choose the relevant check and reuse the task's cache.

```bash
cargo test --manifest-path rust_hft/Cargo.toml --locked -p <package> <filter>
cargo clippy --manifest-path rust_hft/Cargo.toml --locked -p <package> --all-targets -- -D warnings
```

Use [cargo-scoped.sh](../../../rust_hft/scripts/cargo-scoped.sh) for package sets.
Even its dry run reads Cargo metadata. A static preview needs no invocation.
Follow [CI](../../../.github/workflows/ci.yml) and its
[package selection](../../../.github/scripts/select-rust-ci-scope.sh).
Local passes and private ACK receipts cannot replace required checks.

## Explicit remote builds

Use the assigned executor and profile only. Before writes verify the source,
command, controller, worker health, placement, admission, deadline and remaining
budget. Stop the affected command on a conflict, expired grant or missing proof.
Never create or renew resources to select a build or work around unavailable CI.

Reuse admitted toolchains and isolated writable caches. Keep workspaces,
toolchains and targets off `ack-system`. For an assigned disposable Cloud Assistant
build, verify the research worker and mounted `/work` capacity. Use an isolated
task root and fresh local cache. Never substitute `/tmp` or remove another cache.
Arm cleanup before writes and persist results before cleanup.

Resume pending operations by ID. Bind terminal results and requested artifact
readback to the exact command and source. Cache hits cannot establish artifact identity.
Scientific compute consumes a verified, admitted binary or image and never builds
Rust on the job. CI timeouts do not change research grant deadlines.
