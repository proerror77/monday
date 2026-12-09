# Production Deployment Contract

This directory deploys the deterministic Rust runtime. It does not deploy an LLM into the order path and does not enable live-small activation.

## Supported Artifacts

- `docker/Dockerfile.trading`: release `hft-live` image with GBDT wick strategy, Bybit data, Polymarket, lock-free loopback telemetry (`/health`, `/healthz`, `/readiness`, `/metrics.json`), and gRPC support (zero external database clients).
- `docker/docker-compose.yml`: local Docker Compose wiring for signed bundle and feedback-key runtime checks.

The research LoopRun is invoked separately and cannot mutate these artifacts or runtime secrets.

The active Tokyo bare-ECS image deployment path is defined by
[`../../deployment/aliyun/TRADING_ECS_HOST.md`](../../deployment/aliyun/TRADING_ECS_HOST.md).
That path is digest-only, static/boot-disabled, and currently permits signed
Paper or Shadow activation only.

## Build

From `rust_hft/`:

```bash
docker build \
  -t hft-trading:<immutable-tag> \
  -f deployment/docker/Dockerfile.trading \
  .
```

The builder uses Rust 1.98.1, `--release --locked`, and the production `grpc,polymarket` feature graph (excluding ClickHouse and Redis). BuildKit caches Cargo registry and target artifacts, but the final binary is copied out of the cache before the runtime stage. The runtime image runs as the unprivileged `hft` user and contains only the binary, CA certificates, health-check client, and required runtime libraries.

## Required External Inputs

Do not create populated copies in the repository.

- External runtime infrastructure credentials, gRPC credentials, and a dedicated 32-byte Ed25519 feedback signing key encoded as 64 hex characters.
- Signed `envelope.json` and the exact `bundle.json`.
- Runtime-owned `policy.json` and `trusted-keys.json`.
- Digest-pinned `hft-trading` image from the published registry.

The deployment-envelope signing private key is not a runtime input. The separate runtime feedback signing private key is mounted read-only; its public key belongs in the research plane's `runtime-feedback-trusted-keys.json`. The runtime authority directory contains only deployment public keys plus approval evidence.

`policy.json` must include an `approvals` array. Every envelope approval id must resolve to an active record with the exact approval class, promotion id, and normalized deployment scope hash. Unknown, expired, revoked, or mismatched evidence is rejected even when the envelope signature is valid.

Create the runtime feedback key outside Git with restrictive permissions, then derive and register its public key for research ingestion:

```bash
umask 077
openssl rand -hex 32 > /secure/feedback-signing-key.hex
cargo run --manifest-path rust_hft/research-core/Cargo.toml -p alpha-harness -- feedback public-key \
  --signing-key /secure/feedback-signing-key.hex \
  --key-id runtime-feedback-1 \
  > /secure/runtime-feedback-trusted-keys.json
```

The mounted secret key is referenced by `--deployment-feedback-signing-key`; `--deployment-feedback-key-id` must match the key id in the research plane's trusted-key map. Feedback keys and deployment-envelope keys must be different.

## Offline Validation

From the repository root:

```bash
cargo test --manifest-path rust_hft/Cargo.toml -p hft-infra-secrets --test tracked_secrets_contract --locked -- --nocapture
cargo test --manifest-path rust_hft/Cargo.toml -p hft-live --no-default-features --test deployment_artifacts --locked
```

These checks validate the canonical runtime configuration and Docker image contracts without contacting a trading venue. They do not prove that external secrets, accounts, exchange permissions, or host mounts are correct.

## Deployment

Follow [`../../deployment/aliyun/TRADING_ECS_HOST.md`](../../deployment/aliyun/TRADING_ECS_HOST.md) for digest-pinned Aliyun ECS Docker + systemd deployment and readback. Runtime state uses persistent host storage so nonce replay and audit evidence survive restarts.

## Allowed Modes

- **Paper**: signed Formula bundle, paper venue execution.
- **Shadow**: signed Formula bundle, simulated Paper fills with Shadow-scoped attribution; no real venue order is sent.
- **LiveSmall**: disabled by the runtime even when the research loop records eligibility.

## External Release Gates

The repository cannot complete these actions locally:

1. Rotate every credential previously exposed in Git history.
2. Decide and execute a coordinated public-history rewrite and hosting/cache purge.
3. Provision least-privilege venue/testnet credentials with withdrawals disabled.
4. Run real-venue reconciliation, disconnect/recovery, reduce-only exit, order-size, slippage, and shadow-soak acceptance tests.
5. Record a scoped, expiring human approval only after those tests pass.

Until all five are complete, production means research plus Paper/Shadow operation, not real-money autonomy.
