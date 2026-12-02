use std::sync::Arc;

use engine::Engine;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use tracing::info;

pub fn spawn_metrics_server(
    engine_arc: Arc<Mutex<Engine>>,
    port: u16,
) -> JoinHandle<Result<(), Box<dyn std::error::Error + Send + Sync>>> {
    info!("啟動 Axum Metrics HTTP 服務器於端口 {}", port);
    tokio::spawn(run_axum_metrics_server(engine_arc, port))
}

async fn run_axum_metrics_server(
    engine_arc: Arc<Mutex<Engine>>,
    port: u16,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    use infra_metrics::http_server::{MetricsServer, MetricsServerConfig};

    let config = MetricsServerConfig {
        bind_address: "0.0.0.0".to_string(),
        port,
        verbose_logging: false,
        readiness_max_idle_secs: 5,
        readiness_max_utilization: 0.9,
    };

    let server = MetricsServer::new(config);

    info!("Metrics 服務器監聽於 http://0.0.0.0:{}/metrics", port);

    let sync_engine_arc = engine_arc.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(5));
        loop {
            interval.tick().await;

            if let Ok(engine) = sync_engine_arc.try_lock() {
                if engine.get_statistics().is_running {
                    engine.sync_metrics_to_prometheus();
                }
            }
        }
    });

    server.start().await
}
