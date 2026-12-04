# Rust 構建與發布指南

這個 workspace 把構建路徑分成兩條：

- 開發與 CI 檢查：編譯要快，盡量復用快取。
- Release 發布：二進制要小、吞吐要高、產物資訊要可追溯。

The repository-root `rust-toolchain.toml` pins active commands to Rust 1.98.1.

## 開發路徑

dev profile 保持 Cargo 增量編譯，並禁用 LTO。不要在 `.cargo/config.toml` 里用 `CARGO_INCREMENTAL=1` 硬設環境變量；`sccache` 會拒絕這種組合。增量策略交給 Cargo profile 即可。

```toml
[profile.dev]
incremental = true
lto = false
```

`rust_hft/.cargo/config.toml` 只設置 `build.jobs = 8`。它不設置 `rustc-wrapper`，也不指定 linker。需要 sccache 的 CI lane 自己設置 `RUSTC_WRAPPER`。沒有安裝 sccache 的開發機和安全掃描因此不會被項目配置裡的 wrapper 擋住。

2026-10-07 在 4 核機器上測量了 runtime workspace 默認成員的冷編譯、單行增量、空編譯和 `cargo check`。對照見 `docs/reports/2026-10-07-rust-build-speed.md`。mold、lld、`debug = "line-tables-only"`、依賴 `opt-level = 1`，以及把 sccache 寫進項目配置，都沒有採用。`jobs = 8` 比按核數並行更快，所以保留。本地構建不需要為了這份 Cargo 配置安裝 mold 或 lld。

## CI 快取路徑

CI 顯式設置：

```bash
RUSTC_WRAPPER=sccache
SCCACHE_GHA_ENABLED=true
CARGO_INCREMENTAL=0
TZ=UTC LC_ALL=C LANG=C
```

`CARGO_INCREMENTAL=0` 是有意為之：Rust 的增量編譯產物不能被 `sccache` 有效復用。也就是說，本地開發保留增量編譯，CI 則關閉增量編譯，讓 sccache 共享 crate 級編譯快取。

CI cache key 至少要按下列維度隔離：

- Rust toolchain
- runner OS / target triple
- feature set
- sccache-enabled 與非 sccache job
- sccache version
- `Cargo.lock` 變更，這部分由 `Swatinem/rust-cache` 處理

不要讓不可信 PR 和受保護 release job 共用可寫快取。PR job 只 restore cache，不 save cache；release job 從源碼重建，並發布 checksum。

這個 monorepo 的 GitHub workflow 只保留在倉庫根目錄 `.github/workflows/`，避免同一個 Rust graph 被多份配置重複編譯。

## Release Profile

release profile 優先保持運行時性能，同時縮小可分發產物：

```toml
[profile.release]
opt-level = 3
lto = "thin"
codegen-units = 1
panic = "abort"
strip = "symbols"
split-debuginfo = "packed"
```

只有在基準測試證明 latency 或 throughput 有明確收益時，才把 `lto` 改成 `"fat"`，因為 fat LTO 會顯著拉長 link 時間。

## 可復現發布構建

發布自動化中固定時間戳與 locale：

```bash
export SOURCE_DATE_EPOCH="$(git log -1 --format=%ct)"
export TZ=UTC LC_ALL=C LANG=C
cargo build --manifest-path runtime/Cargo.toml --release -p hft-live
```

每個發布產物旁邊都生成 checksum：

```bash
shasum -a 256 runtime/target/release/hft-live > hft-live.sha256
```

## 可攜 Linux 二進制

客戶環境或部署環境的系統庫不可控時，優先用獨立的 static target，並先驗證 C library 依賴：

```bash
rustup target add x86_64-unknown-linux-musl
cargo build --manifest-path runtime/Cargo.toml --release --target x86_64-unknown-linux-musl -p hft-live
```

依賴 OpenSSL、zlib 或其他 C library 的 crate，需要對應 `*-sys` 依賴支持靜態構建。能用純 Rust TLS stack 時，優先用 rustls。

根目錄 release workflow 會同時產出 `x86_64-unknown-linux-gnu` 和 `x86_64-unknown-linux-musl`。musl job 在 CI 內安裝 `musl-tools`，並只在該 target 上設置 `CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=musl-gcc`，避免破壞 macOS 本地構建。

## 容器發布形態

Canonical production image: `deployment/docker/Dockerfile.trading`. It builds `hft-live` with `--release --locked` and the `clickhouse,redis,grpc,polymarket` graph, installs `protobuf-compiler` for the gRPC build, and uses BuildKit registry/target caches. The compiled binary is copied out of the cache mount before the runtime stage.

```bash
docker build \
  -t hft-trading:<immutable-tag> \
  -f deployment/docker/Dockerfile.trading \
  .
```

The Debian runtime layer contains CA certificates, `curl` for `/readiness`, and required shared libraries. It runs as the unprivileged `hft` user, exposes only `9090` and `9092`, and starts `hft-live` directly. The image does not contain `hft-collector`, source credentials, signing private keys, or an LLM runtime.

## Release Workflow

倉庫根目錄 `.github/workflows/release-rust.yml` 會在 `v*` tag 或手動 dispatch 時發布核心二進制：

- `hft-live`
- `hft-backtest`

每個平台產出一個 `tar.gz` 和一個 `.sha256`。發布 job 使用 `--locked`，所以 `Cargo.lock` 必須納入版本控制；這是 release 可復現的基本邊界。

## Production Gate

Release packaging is not deployment approval. Before a Paper/Shadow deployment, run from the repository root:

```bash
cargo test --manifest-path rust_hft/runtime/Cargo.toml -p hft-infra-secrets --test tracked_secrets_contract --locked -- --nocapture
cargo test --manifest-path rust_hft/runtime/Cargo.toml -p hft-live --no-default-features --test deployment_artifacts --locked
kubectl apply --dry-run=client -f rust_hft/deployment/k8s/
```

Then verify the built image metadata and CLI:

```bash
docker image inspect hft-trading:<immutable-tag>
docker run --rm hft-trading:<immutable-tag> --help
```

Real venue credentials, reconciliation/exit tests, shadow soak, and a scoped human approval remain external gates. A release tag never enables live-small by itself.
