//! gRPC 控制服務 Helper
//!
//! 提供遠程控制交易引擎的 gRPC 接口

/// 在系統啟動前驗證 `HFT_GRPC_AUTH_TOKEN` 並綁定控制端口，確保 fail-closed。
pub async fn prepare_grpc_server(port: u16) -> anyhow::Result<hft_grpc_server::PreparedGrpcServer> {
    let addr = std::net::SocketAddr::from(([0, 0, 0, 0], port));
    hft_grpc_server::prepare_grpc_server(addr).await
}
