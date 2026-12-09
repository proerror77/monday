# Feature Gates 指南

本指南概述了 workspace 各 crate 的 feature 设计、命名规范以及推荐的特性组合，帮助在不同运行场景下快速启用合适的能力，并降低特性矩阵的复杂度风险。

## 命名与分组原则

- 作用域前缀：`adapter-*`、`strategy-*`、`infrastructure`（如 `clickhouse`、`redis`、`grpc`）、`simd`
- 转发而不重命名：上层 crate 仅做特性转发，不改变下游特性语义
- 小而清晰：避免“超级特性”聚合过多子特性（如 `full` 仅用于开发便捷）

## 核心 crates 特性

### hft-engine

- 无锁原子遥测（`EngineTelemetry`）与 `LatencyMonitor` 始终启用，不再依赖可选 feature。
- 旧 `metrics` feature 与 `hft-infra-metrics` / `prometheus` 依赖已在 Wave 2 (`W2-PR2`) 永久移除。

### hft-integration

- `json-simd`: 启用 `simd-json`，用于更快的 JSON 解析

### hft-runtime

- 适配器特性：`adapter-*-data`、`adapter-*-execution`
- 策略特性：`strategy-*`
- 基础设施：`clickhouse`、`redis`
- 便捷聚合：`bitget`、`binance`、`bybit`、`polymarket`、`binance-prediction`、`all-strategies`、`full`

说明：`hft-runtime` 始终聚合 `EngineTelemetry` 与 `SelectivityCountersAtomic`，无需任何 `metrics` 特性开关。

## 应用层特性组合

### hft-live（受治理运行时）

默认特性：`bybit-data`、`binance-data`、`gbdt-wick-strategy`、`simd`

- 零依赖回环遥测 HTTP/1.1 服务（`127.0.0.1:<--metrics-port>`，默认 `9090`）在所有 `hft-live` 构建中始终启用（包括 `--no-default-features`），提供只读 `/health`、`/healthz`、`/readiness` 与 `/metrics.json`。
- 不再依赖 `hft-infra-metrics`、`prometheus`、`protobuf` 或 `axum` 暴露健康与遥测端点。

常用构建：

```bash
cargo build --manifest-path Cargo.toml -p hft-live --features "bybit-data,binance-data,gbdt-wick-strategy,simd"
```

## 推荐实践

- 明确场景组合：优先以最小所需 venue 与受治理策略特性组合编译 `hft-live`，避免“all-*”大集成用于生产
- 热路径观测与冷路径分析解耦：进程内仅维护无锁原子计数、固定窗口 `LatencyMonitor` 与异步落盘日志，离线分析与汇总由外部 `hft-foundry-seam` / QuestDB / MondayV2 承担

## Telemetry 使用（示例）

- 最小特性检查（回环遥测端点默认启用）：
  - `cargo check --manifest-path Cargo.toml -p hft-live --no-default-features`
- 生产镜像特性检查：
  - `cargo check --manifest-path Cargo.toml -p hft-live --no-default-features --features "grpc,polymarket,bybit-data,gbdt-wick-strategy"`
- 本地只读查询：
  - `curl -s http://127.0.0.1:9090/healthz | jq`
  - `curl -s http://127.0.0.1:9090/readiness | jq`
  - `curl -s http://127.0.0.1:9090/metrics.json | jq`
- `metrics.json` 可观测项（无锁原子快照）：
  - `counters`：`cycle_count`、`events_received`、`events_dropped`、`events_stale`、`orders_submitted/ack/filled/rejected/canceled`、`intents_dropped`、`data_integrity_gaps`、`reconcile_runs/errors`
  - `selectivity_counters`：`post_only_reject_count`、`cancel_race_fill_count`、`partial_fill_count`、`burst_latency_applied_count`、`missed_touch_queue_count`
  - `latency_us`：按阶段（`ingestion`/`aggregation`/`strategy`/`risk`/`execution`/`submission`/`end_to_end`）输出 `{count, mean_us, p50_us, p95_us, p99_us}`
  - `runtime`：`is_running`、`trading_mode`、`risk_halted`、`queue_utilization`、`uptime_seconds`、`reconciliation_complete`、`reconciliation_healthy`
- 文档即代码：新增特性务必在本文件补充说明与示例

## 后续计划（提案）

- 添加 `profile-live`、`profile-paper`、`profile-replay` 三个场景特性，封装稳定组合，进一步简化特性矩阵
