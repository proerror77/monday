use hft_live::telemetry_http::{
    spawn_telemetry_http_server, TelemetryHttpConfig, TelemetryHttpState,
    DEFAULT_TELEMETRY_BIND_ADDRESS,
};
use tokio::task::JoinHandle;
use tracing::info;

pub const DEFAULT_METRICS_BIND_ADDRESS: &str = DEFAULT_TELEMETRY_BIND_ADDRESS;

pub fn default_metrics_server_config(port: u16) -> TelemetryHttpConfig {
    TelemetryHttpConfig::loopback(port)
}

pub fn resolve_metrics_bind_address(cli_bind: Option<&str>) -> String {
    cli_bind
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .or_else(|| {
            std::env::var("HFT_METRICS_BIND")
                .ok()
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        })
        .unwrap_or_else(|| DEFAULT_METRICS_BIND_ADDRESS.to_string())
}

pub fn spawn_metrics_server(
    state: TelemetryHttpState,
    bind_address: String,
    port: u16,
) -> JoinHandle<std::io::Result<()>> {
    let config = default_metrics_server_config(port).with_bind_address(bind_address);
    info!(
        addr = %config.bind_socket_string(),
        "啟動無鎖遙測 HTTP/1.1 服務器 (/health, /healthz, /readiness, /metrics.json)"
    );
    spawn_telemetry_http_server(config, state)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metrics_server_binds_loopback_by_default() {
        let config = default_metrics_server_config(9090);
        assert_eq!(config.bind_address, "127.0.0.1");
        assert_eq!(config.port, 9090);
    }
}
