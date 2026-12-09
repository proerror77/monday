#[cfg(feature = "grpc")]
pub mod grpc;
pub mod metrics;
pub mod sentinel;

#[cfg(feature = "grpc")]
pub use grpc::prepare_grpc_server;
pub use metrics::{resolve_metrics_bind_address, spawn_metrics_server};
pub use sentinel::{spawn_sentinel_worker, SentinelTelemetrySources, SentinelWorkerConfig};
