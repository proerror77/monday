//! HFT gRPC operator control service.
//!
//! Provides authenticated read-only inspection, pause/degrade/emergency controls,
//! OMS/venue-authoritative cancellation, and non-increasing order replacement.

use std::str::FromStr;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use engine::{Engine, EngineReadHandles, ExecutionControlHandle};
use hft_core::{AccountId, HftError, HftResult, OrderId, Price, Quantity, Side, Symbol, VenueId};
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;
use tonic::{Request, Response, Status};
use tracing::{error, info, warn};

#[allow(clippy::result_large_err)]
pub mod proto {
    tonic::include_proto!("hft.control");
}

use proto::hft_control_server::{HftControl, HftControlServer};
use proto::*;

/// gRPC operator control service implementation.
pub struct HftControlService {
    engine: Arc<Mutex<Engine>>,
    execution_control: Option<ExecutionControlHandle>,
}

impl HftControlService {
    /// Construct a new gRPC control service backed by `ExecutionControlHandle`.
    pub fn new(execution_control: ExecutionControlHandle) -> Self {
        Self::with_execution_control(execution_control)
    }

    pub fn with_execution_control(execution_control: ExecutionControlHandle) -> Self {
        Self {
            engine: execution_control.engine(),
            execution_control: Some(execution_control),
        }
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "gRPC server response metadata wall-clock boundary"
    )]
    fn now_us() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_micros() as i64
    }

    #[allow(clippy::result_large_err)]
    fn require_control(&self) -> Result<&ExecutionControlHandle, Status> {
        self.execution_control
            .as_ref()
            .ok_or_else(|| Status::unavailable("execution worker control is not configured"))
    }

    async fn read_handles(&self) -> EngineReadHandles {
        if let Some(control) = &self.execution_control {
            control.read_handles().await
        } else {
            self.engine.lock().await.read_handles()
        }
    }

    #[allow(clippy::result_large_err)]
    async fn dispatch_filtered_cancel(
        &self,
        req: CancelAllOrdersRequest,
    ) -> Result<Response<CancelAllOrdersResponse>, Status> {
        warn!(
            "收到取消訂單請求: symbol={:?}, venue={:?}",
            req.symbol, req.venue
        );

        let venue = match req.venue.as_deref() {
            Some(value) => Some(
                VenueId::from_str(value)
                    .ok_or_else(|| Status::invalid_argument(format!("unknown venue: {value}")))?,
            ),
            None => None,
        };
        let symbol = req.symbol.map(Symbol::new);
        let control = self.require_control()?;
        let report = control
            .cancel_orders_filtered(symbol, venue)
            .await
            .map_err(control_error_to_status)?;

        Ok(Response::new(cancel_report_to_proto(&report)))
    }
}

fn cancel_report_to_proto(
    report: &engine::execution_worker::CancelDispatchReport,
) -> CancelAllOrdersResponse {
    let failed_order_ids = report
        .failures
        .iter()
        .map(|failure| failure.order_id.0.clone())
        .collect::<Vec<_>>();
    CancelAllOrdersResponse {
        ok: report.is_complete(),
        orders_canceled: report.submitted.len() as i32,
        orders_failed: report.failures.len() as i32,
        failed_order_ids,
    }
}

fn control_error_to_status(error: HftError) -> Status {
    match &error {
        HftError::OrderNotFound(_) => Status::not_found(error.to_string()),
        HftError::InvalidOrder(_) | HftError::Risk(_) => {
            Status::failed_precondition(error.to_string())
        }
        HftError::Authentication(_) => Status::unauthenticated(error.to_string()),
        _ => Status::unavailable(error.to_string()),
    }
}

#[allow(clippy::result_large_err)]
fn parse_optional_decimal(field: &str, raw: Option<&str>) -> Result<Option<Decimal>, Status> {
    raw.map(|value| {
        Decimal::from_str(value.trim())
            .map_err(|_| Status::invalid_argument(format!("invalid decimal for {field}: {value}")))
    })
    .transpose()
}

pub(crate) fn execution_account_inspection_to_proto(
    snapshot: engine::execution_worker::WorkerReconcileSnapshot,
    timestamp_us: i64,
) -> InspectExecutionAccountsResponse {
    InspectExecutionAccountsResponse {
        clients: snapshot
            .clients
            .into_iter()
            .map(|client| ExecutionAccountSnapshot {
                client_index: u32::try_from(client.client_index).unwrap_or(u32::MAX),
                venue: client.venue.map(|venue| venue.to_string()),
                account_id: client.account_id.map(|account| account.0),
                asset_inventory_capability: client.asset_inventory_capability.map(|capability| {
                    match capability {
                        ports::AssetInventoryCapability::PositionSnapshotRequired => {
                            ExecutionAssetInventoryCapability {
                                kind: "PositionSnapshotRequired".to_string(),
                                product_type: None,
                            }
                        }
                        ports::AssetInventoryCapability::AuthoritativeAssetInventory {
                            product_type,
                        } => ExecutionAssetInventoryCapability {
                            kind: "AuthoritativeAssetInventory".to_string(),
                            product_type: Some(product_type.to_string()),
                        },
                        ports::AssetInventoryCapability::Unsupported => {
                            ExecutionAssetInventoryCapability {
                                kind: "Unsupported".to_string(),
                                product_type: None,
                            }
                        }
                    }
                }),
                open_orders: Some(map_open_orders_snapshot(client.open_orders)),
                cancellable_orders: Some(map_cancellable_orders_snapshot(
                    client.cancellable_orders,
                )),
                balances: Some(map_balances_snapshot(client.balances)),
                asset_inventory: Some(map_asset_inventory_snapshot(client.asset_inventory)),
                positions: Some(map_positions_snapshot(client.positions)),
                recent_fills: Some(map_fills_snapshot(client.recent_fills)),
            })
            .collect(),
        timestamp_us,
    }
}

fn side_label(side: Side) -> String {
    match side {
        Side::Buy => "Buy".to_string(),
        Side::Sell => "Sell".to_string(),
    }
}

fn map_open_orders_snapshot(
    result: Result<Vec<ports::OpenOrder>, HftError>,
) -> ExecutionOpenOrdersSnapshot {
    match result {
        Ok(orders) => ExecutionOpenOrdersSnapshot {
            status: SnapshotStatus::Data as i32,
            orders: orders
                .into_iter()
                .map(|order| ExecutionOpenOrder {
                    order_id: order.order_id.0,
                    client_order_id: order.client_order_id,
                    symbol: order.symbol.as_str().to_string(),
                    side: side_label(order.side),
                    order_type: format!("{:?}", order.order_type),
                    original_quantity: order.original_quantity.0.to_string(),
                    remaining_quantity: order.remaining_quantity.0.to_string(),
                    filled_quantity: order.filled_quantity.0.to_string(),
                    price: order.price.map(|price| price.0.to_string()),
                    status: format!("{:?}", order.status),
                    created_at: order.created_at,
                    updated_at: order.updated_at,
                })
                .collect(),
            error: String::new(),
        },
        Err(error) => ExecutionOpenOrdersSnapshot {
            status: SnapshotStatus::Error as i32,
            orders: Vec::new(),
            error: error.to_string(),
        },
    }
}

fn map_cancellable_orders_snapshot(
    result: Result<Vec<ports::CancellableOrderRef>, HftError>,
) -> ExecutionCancellableOrdersSnapshot {
    match result {
        Ok(orders) => ExecutionCancellableOrdersSnapshot {
            status: SnapshotStatus::Data as i32,
            orders: orders
                .into_iter()
                .map(|order| ExecutionCancellableOrder {
                    order_id: order.order_id.0,
                    client_order_id: order.client_order_id,
                    symbol: order.symbol.as_str().to_string(),
                    order_type: order.order_type,
                    algo_id: order.algo_id,
                })
                .collect(),
            error: String::new(),
        },
        Err(error) => ExecutionCancellableOrdersSnapshot {
            status: SnapshotStatus::Error as i32,
            orders: Vec::new(),
            error: error.to_string(),
        },
    }
}

fn map_balances_snapshot(
    result: Option<Result<Vec<ports::AccountBalance>, HftError>>,
) -> ExecutionBalancesSnapshot {
    match result {
        None => ExecutionBalancesSnapshot {
            status: SnapshotStatus::Unsupported as i32,
            balances: Vec::new(),
            error: String::new(),
        },
        Some(Ok(balances)) => ExecutionBalancesSnapshot {
            status: SnapshotStatus::Data as i32,
            balances: balances
                .into_iter()
                .map(|balance| ExecutionBalance {
                    asset: balance.asset,
                    available: balance.available.to_string(),
                    frozen: balance.frozen.to_string(),
                    total: balance.total.to_string(),
                    usd_value: balance.usd_value.map(|value| value.to_string()),
                })
                .collect(),
            error: String::new(),
        },
        Some(Err(error)) => ExecutionBalancesSnapshot {
            status: SnapshotStatus::Error as i32,
            balances: Vec::new(),
            error: error.to_string(),
        },
    }
}

fn map_asset_inventory_snapshot(
    result: Option<Result<Vec<ports::AssetInventoryRecord>, HftError>>,
) -> ExecutionAssetInventorySnapshot {
    match result {
        None => ExecutionAssetInventorySnapshot {
            status: SnapshotStatus::Unsupported as i32,
            items: Vec::new(),
            error: String::new(),
        },
        Some(Ok(items)) => ExecutionAssetInventorySnapshot {
            status: SnapshotStatus::Data as i32,
            items: items
                .into_iter()
                .map(|record| ExecutionAssetInventory {
                    asset: record.asset,
                    available: record.available.to_string(),
                    locked: record.locked.to_string(),
                    total: record.total.to_string(),
                    usd_value: record.usd_value.map(|value| value.to_string()),
                })
                .collect(),
            error: String::new(),
        },
        Some(Err(error)) => ExecutionAssetInventorySnapshot {
            status: SnapshotStatus::Error as i32,
            items: Vec::new(),
            error: error.to_string(),
        },
    }
}

fn map_positions_snapshot(
    result: Option<Result<Vec<ports::Position>, HftError>>,
) -> ExecutionPositionsSnapshot {
    match result {
        None => ExecutionPositionsSnapshot {
            status: SnapshotStatus::Unsupported as i32,
            positions: Vec::new(),
            error: String::new(),
        },
        Some(Ok(positions)) => ExecutionPositionsSnapshot {
            status: SnapshotStatus::Data as i32,
            positions: positions
                .into_iter()
                .map(|position| ExecutionPosition {
                    symbol: position.symbol.as_str().to_string(),
                    quantity: position.quantity.0.to_string(),
                    average_price: position.avg_price.0.to_string(),
                    unrealized_pnl: position.unrealized_pnl.to_string(),
                })
                .collect(),
            error: String::new(),
        },
        Some(Err(error)) => ExecutionPositionsSnapshot {
            status: SnapshotStatus::Error as i32,
            positions: Vec::new(),
            error: error.to_string(),
        },
    }
}

fn map_fills_snapshot(
    result: Option<Result<Vec<ports::AccountFill>, HftError>>,
) -> ExecutionFillsSnapshot {
    match result {
        None => ExecutionFillsSnapshot {
            status: SnapshotStatus::Unsupported as i32,
            fills: Vec::new(),
            error: String::new(),
        },
        Some(Ok(fills)) => ExecutionFillsSnapshot {
            status: SnapshotStatus::Data as i32,
            fills: fills
                .into_iter()
                .map(|fill| ExecutionFill {
                    fill_id: fill.fill_id,
                    order_id: fill.order_id.0,
                    symbol: fill.symbol.as_str().to_string(),
                    side: side_label(fill.side),
                    price: fill.price.0.to_string(),
                    quantity: fill.quantity.0.to_string(),
                    fee: fill.fee.map(|fee| fee.to_string()),
                    timestamp: fill.timestamp,
                })
                .collect(),
            error: String::new(),
        },
        Some(Err(error)) => ExecutionFillsSnapshot {
            status: SnapshotStatus::Error as i32,
            fills: Vec::new(),
            error: error.to_string(),
        },
    }
}

pub(crate) fn authoritative_open_order_symbol(
    snapshot: &engine::execution_worker::WorkerReconcileSnapshot,
    order_id: &OrderId,
) -> HftResult<(Symbol, Option<VenueId>, Option<AccountId>)> {
    if !snapshot.is_complete() {
        return Err(HftError::Execution(
            "authoritative open-order snapshot is incomplete".to_string(),
        ));
    }
    let matches = snapshot
        .clients
        .iter()
        .flat_map(|client| {
            let standard = client
                .open_orders
                .as_ref()
                .ok()
                .into_iter()
                .flatten()
                .filter(|order| order.order_id == *order_id)
                .map(|order| {
                    (
                        order.symbol.clone(),
                        client.venue,
                        client.account_id.clone(),
                    )
                });
            let cancellable = client
                .cancellable_orders
                .as_ref()
                .ok()
                .into_iter()
                .flatten()
                .filter(|order| order.order_id == *order_id)
                .map(|order| {
                    (
                        order.symbol.clone(),
                        client.venue,
                        client.account_id.clone(),
                    )
                });
            standard.chain(cancellable)
        })
        .collect::<Vec<_>>();
    match matches.as_slice() {
        [(symbol, venue, account_id)] if venue.is_some() || account_id.is_some() => {
            Ok((symbol.clone(), *venue, account_id.clone()))
        }
        [_] => Err(HftError::Execution(format!(
            "authoritative order {} has no venue/account routing identity",
            order_id.0
        ))),
        [] => Err(HftError::OrderNotFound(format!(
            "authoritative open order not found: {}",
            order_id.0
        ))),
        _ => Err(HftError::Execution(format!(
            "order ID {} is ambiguous across execution accounts",
            order_id.0
        ))),
    }
}

fn grpc_auth_token() -> anyhow::Result<String> {
    let token = std::env::var("HFT_GRPC_AUTH_TOKEN")
        .map_err(|_| anyhow::anyhow!("HFT_GRPC_AUTH_TOKEN is required"))?;
    validate_grpc_auth_token(&token)?;
    Ok(token)
}

fn validate_grpc_auth_token(token: &str) -> anyhow::Result<()> {
    if token.trim() != token || token.len() < 32 {
        anyhow::bail!("HFT_GRPC_AUTH_TOKEN must be at least 32 characters without edge whitespace");
    }
    Ok(())
}

#[allow(clippy::result_large_err)] // Tonic's Interceptor contract returns Status by value.
fn grpc_auth_interceptor(
    token: String,
) -> impl FnMut(Request<()>) -> Result<Request<()>, Status> + Clone {
    let expected_digest = Sha256::digest(format!("Bearer {token}").as_bytes()).to_vec();
    move |request: Request<()>| {
        let presented = request
            .metadata()
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        let presented_digest = Sha256::digest(presented.as_bytes());
        if presented_digest.as_slice() == expected_digest.as_slice() {
            Ok(request)
        } else {
            Err(Status::unauthenticated("invalid gRPC authorization token"))
        }
    }
}

#[tonic::async_trait]
impl HftControl for HftControlService {
    async fn pause_trading(&self, _request: Request<Empty>) -> Result<Response<Ack>, Status> {
        info!("收到暫停交易請求");

        self.require_control()?
            .pause_trading()
            .await
            .map_err(|error| Status::unavailable(error.to_string()))?;

        Ok(Response::new(Ack {
            ok: true,
            message: "交易已暫停".to_string(),
            timestamp_us: Self::now_us(),
        }))
    }

    async fn enter_degrade_mode(&self, _request: Request<Empty>) -> Result<Response<Ack>, Status> {
        info!("收到進入降頻模式請求");

        self.require_control()?
            .enter_degrade_mode()
            .await
            .map_err(|error| Status::failed_precondition(error.to_string()))?;

        Ok(Response::new(Ack {
            ok: true,
            message: "已進入降頻模式".to_string(),
            timestamp_us: Self::now_us(),
        }))
    }

    async fn emergency_stop(
        &self,
        request: Request<EmergencyStopRequest>,
    ) -> Result<Response<Ack>, Status> {
        let req = request.into_inner();
        error!(
            "收到緊急停止請求: reason={}, cancel_orders={}, close_positions={}",
            req.reason, req.cancel_orders, req.close_positions
        );

        let control = self.require_control()?;
        if req.cancel_orders || req.close_positions {
            let report = control
                .emergency_stop(true)
                .await
                .map_err(|error| Status::unavailable(error.to_string()))?;
            if !report.is_complete() {
                return Ok(Response::new(Ack {
                    ok: false,
                    message: format!(
                        "emergency cancellation incomplete: {} of {} submitted",
                        report.submitted.len(),
                        report.requested
                    ),
                    timestamp_us: Self::now_us(),
                }));
            }
            if req.close_positions {
                return Ok(Response::new(Ack {
                    ok: false,
                    message:
                        "orders canceled and intake disabled; position flattening is not implemented"
                            .to_string(),
                    timestamp_us: Self::now_us(),
                }));
            }
        } else {
            control
                .pause_trading()
                .await
                .map_err(|error| Status::unavailable(error.to_string()))?;
        }

        Ok(Response::new(Ack {
            ok: true,
            message: format!("緊急停止執行完成: {}", req.reason),
            timestamp_us: Self::now_us(),
        }))
    }

    async fn get_status(&self, _request: Request<Empty>) -> Result<Response<SystemStatus>, Status> {
        let handles = self.read_handles().await;
        let snap = handles.telemetry_snapshot();
        let (latency_p50_us, latency_p99_us, latency_max_us) = handles.latency_summary_us();

        let trading_mode = match snap.trading_mode {
            engine::TradingMode::Normal => "Normal",
            engine::TradingMode::Degraded => "Degraded",
            engine::TradingMode::Paused => "Paused",
            engine::TradingMode::Emergency => "Emergency",
        };

        let active_orders = snap
            .counters
            .orders_submitted
            .saturating_sub(snap.counters.orders_filled)
            .saturating_sub(snap.counters.orders_canceled)
            .saturating_sub(snap.counters.orders_rejected);

        Ok(Response::new(SystemStatus {
            is_running: snap.is_running,
            trading_mode: trading_mode.to_string(),
            latency_p50_us: latency_p50_us as i64,
            latency_p99_us: latency_p99_us as i64,
            latency_max_us: latency_max_us as i64,
            orders_submitted: snap.counters.orders_submitted as i64,
            orders_filled: snap.counters.orders_filled as i64,
            orders_canceled: snap.counters.orders_canceled as i64,
            orders_rejected: snap.counters.orders_rejected as i64,
            active_orders: active_orders as i64,
            events_received: snap.counters.cycle_count as i64,
            events_processed: snap.counters.execution_events_processed as i64,
            events_dropped: snap.counters.events_dropped as i64,
            ws_connections_active: 0,
            ws_reconnect_count: 0,
            uptime_seconds: snap.uptime_seconds as i64,
            timestamp_us: Self::now_us(),
        }))
    }

    async fn get_portfolio_status(
        &self,
        _request: Request<Empty>,
    ) -> Result<Response<PortfolioStatus>, Status> {
        let handles = self.read_handles().await;
        let account_view = handles.load_account();

        let positions: Vec<Position> = account_view
            .positions
            .iter()
            .map(|(sym, pos)| {
                let qty = pos.quantity.0.to_f64().unwrap_or(0.0);
                let avg_price = pos.avg_price.0.to_f64().unwrap_or(0.0);
                let unrealized = pos.unrealized_pnl.to_f64().unwrap_or(0.0);
                Position {
                    symbol: sym.as_str().to_string(),
                    venue: String::new(),
                    quantity: qty,
                    avg_price,
                    unrealized_pnl: unrealized,
                    notional_value: qty.abs() * avg_price,
                }
            })
            .collect();

        let cash = account_view.cash_balance.to_f64().unwrap_or(0.0);
        let unrealized = account_view.unrealized_pnl.to_f64().unwrap_or(0.0);
        let realized = account_view.realized_pnl.to_f64().unwrap_or(0.0);
        let high_water = account_view.high_water_mark.to_f64().unwrap_or(0.0);
        let total_equity = account_view.equity().to_f64().unwrap_or(0.0);

        Ok(Response::new(PortfolioStatus {
            cash_balance: cash,
            total_equity,
            unrealized_pnl: unrealized,
            realized_pnl: realized,
            high_water_mark: high_water,
            drawdown_pct: account_view.drawdown_pct,
            max_drawdown_pct: account_view.max_drawdown_pct,
            positions,
            timestamp_us: Self::now_us(),
        }))
    }

    async fn inspect_execution_accounts(
        &self,
        _request: Request<Empty>,
    ) -> Result<Response<InspectExecutionAccountsResponse>, Status> {
        info!("gRPC: inspecting authoritative execution accounts");
        let snapshot = self
            .require_control()?
            .inspect_account()
            .await
            .map_err(control_error_to_status)?;

        Ok(Response::new(execution_account_inspection_to_proto(
            snapshot,
            Self::now_us(),
        )))
    }

    async fn cancel_all_orders(
        &self,
        request: Request<CancelAllOrdersRequest>,
    ) -> Result<Response<CancelAllOrdersResponse>, Status> {
        self.dispatch_filtered_cancel(request.into_inner()).await
    }

    async fn cancel_orders_filtered(
        &self,
        request: Request<CancelAllOrdersRequest>,
    ) -> Result<Response<CancelAllOrdersResponse>, Status> {
        self.dispatch_filtered_cancel(request.into_inner()).await
    }

    async fn cancel_order_by_id(
        &self,
        request: Request<CancelOrderByIdRequest>,
    ) -> Result<Response<CancelAllOrdersResponse>, Status> {
        let order_id_raw = request.into_inner().order_id;
        if order_id_raw.trim().is_empty() {
            return Err(Status::invalid_argument("order_id is required"));
        }
        info!(order_id = %order_id_raw, "gRPC: cancelling order by ID");
        let target_id = OrderId(order_id_raw);
        let local_symbol = {
            let engine = self.engine.lock().await;
            match engine.account_ledger().order_by_id(&target_id) {
                Some(order) if order.state.is_open() => Some(order.symbol.clone()),
                Some(_) => {
                    return Err(Status::failed_precondition(format!(
                        "OMS order is not open: {}",
                        target_id.0
                    )));
                }
                None => None,
            }
        };

        let control = self.require_control()?;
        let report = match local_symbol {
            Some(symbol) => control
                .cancel_order(target_id, symbol)
                .await
                .map_err(control_error_to_status)?,
            None => {
                let snapshot = control
                    .reconcile(false)
                    .await
                    .map_err(control_error_to_status)?
                    .worker_snapshot;
                let (symbol, venue, account_id) =
                    authoritative_open_order_symbol(&snapshot, &target_id)
                        .map_err(control_error_to_status)?;
                control
                    .cancel_authoritative_order(target_id, symbol, venue, account_id)
                    .await
                    .map_err(control_error_to_status)?
            }
        };

        Ok(Response::new(cancel_report_to_proto(&report)))
    }

    async fn replace_order(
        &self,
        request: Request<ReplaceOrderRequest>,
    ) -> Result<Response<Ack>, Status> {
        let req = request.into_inner();
        if req.order_id.trim().is_empty() || req.symbol.trim().is_empty() {
            return Err(Status::invalid_argument("order_id and symbol are required"));
        }
        let new_quantity = parse_optional_decimal("new_quantity", req.new_quantity.as_deref())?;
        let new_price = parse_optional_decimal("new_price", req.new_price.as_deref())?;
        if new_quantity.is_none() && new_price.is_none() {
            return Err(Status::invalid_argument(
                "replacement requires new_quantity or new_price",
            ));
        }
        info!(
            order_id = %req.order_id,
            symbol = %req.symbol,
            "gRPC: replacing OMS-tracked order"
        );
        self.require_control()?
            .replace_order(
                OrderId(req.order_id),
                Symbol::new(req.symbol),
                new_quantity.map(Quantity),
                new_price.map(Price),
            )
            .await
            .map_err(control_error_to_status)?;

        Ok(Response::new(Ack {
            ok: true,
            message: "order replacement submitted".to_string(),
            timestamp_us: Self::now_us(),
        }))
    }

    async fn health_check(
        &self,
        _request: Request<Empty>,
    ) -> Result<Response<HealthResponse>, Status> {
        let handles = self.read_handles().await;
        let snap = handles.telemetry_snapshot();

        let mode = snap.trading_mode;
        let healthy = snap.is_running
            && matches!(
                mode,
                engine::TradingMode::Normal | engine::TradingMode::Degraded
            );
        let status = if healthy { "healthy" } else { "unhealthy" };

        let mut components = std::collections::HashMap::new();
        components.insert(
            "engine".to_string(),
            ComponentHealth {
                healthy,
                message: format!("mode: {:?}, cycles: {}", mode, snap.counters.cycle_count),
                last_check_us: Self::now_us(),
            },
        );

        Ok(Response::new(HealthResponse {
            healthy,
            status: status.to_string(),
            components,
        }))
    }
}

/// Pre-bound, bearer-token-validated gRPC operator control listener.
pub struct PreparedGrpcServer {
    incoming: tonic::transport::server::TcpIncoming,
    local_addr: std::net::SocketAddr,
    auth_token: String,
}

impl PreparedGrpcServer {
    pub fn local_addr(&self) -> std::net::SocketAddr {
        self.local_addr
    }

    pub fn start(
        self,
        execution_control: ExecutionControlHandle,
    ) -> tokio::task::JoinHandle<anyhow::Result<()>> {
        let Self {
            incoming,
            local_addr,
            auth_token,
        } = self;
        let service = HftControlService::with_execution_control(execution_control);
        let service =
            HftControlServer::with_interceptor(service, grpc_auth_interceptor(auth_token));
        info!("啟動 gRPC 控制服務: {}", local_addr);
        tokio::spawn(async move {
            tonic::transport::Server::builder()
                .add_service(service)
                .serve_with_incoming(incoming)
                .await
                .map_err(|error| {
                    error!("gRPC 服務器錯誤: {}", error);
                    anyhow::Error::from(error)
                })
        })
    }
}

/// Validate `HFT_GRPC_AUTH_TOKEN` and bind `addr` before starting runtime execution.
pub async fn prepare_grpc_server(addr: std::net::SocketAddr) -> anyhow::Result<PreparedGrpcServer> {
    let auth_token = grpc_auth_token()?;
    let listener = tokio::net::TcpListener::bind(addr).await?;
    let local_addr = listener.local_addr()?;
    let incoming = tonic::transport::server::TcpIncoming::from_listener(listener, true, None)
        .map_err(|error| anyhow::anyhow!("failed to configure gRPC TCP listener: {error}"))?;
    Ok(PreparedGrpcServer {
        incoming,
        local_addr,
        auth_token,
    })
}

/// Start the authenticated gRPC control server on `addr`.
pub async fn start_grpc_server(
    execution_control: ExecutionControlHandle,
    addr: std::net::SocketAddr,
) -> anyhow::Result<()> {
    let prepared = prepare_grpc_server(addr).await?;
    prepared.start(execution_control).await?
}

/// Verified receipt produced when an authenticated `PauseTrading` RPC succeeds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PauseReceipt {
    pub endpoint: String,
    pub timestamp_us: i64,
    pub message: String,
    pub receipt_sha256: String,
}

/// Dispatch an authenticated, bounded-timeout `PauseTrading` RPC to a running
/// `HftControl` gRPC server (Phase 4 Ontology de-escalation seam).
///
/// Only loopback `http://127.0.0.1` / `http://[::1]` endpoints are accepted because
/// `hft-grpc-server` builds `tonic` without TLS features (loopback/host firewall isolation
/// is enforced by deployment); `https://` and non-loopback endpoints fail closed so control
/// bearer tokens can never traverse plaintext TCP over a remote network.
/// `ResumeTrading` is intentionally absent from `hft_control.proto`.
pub async fn request_pause_trading(
    endpoint: &str,
    auth_token: &str,
) -> anyhow::Result<PauseReceipt> {
    validate_grpc_auth_token(auth_token)?;
    let uri: tonic::transport::Uri = endpoint
        .parse()
        .map_err(|_| anyhow::anyhow!("invalid gRPC control endpoint"))?;
    let scheme = uri.scheme_str().unwrap_or_default();
    let host = uri.host().unwrap_or_default();
    let is_loopback_http = scheme == "http" && matches!(host, "127.0.0.1" | "[::1]" | "::1");
    anyhow::ensure!(
        is_loopback_http,
        "gRPC control pause endpoint must use loopback http://127.0.0.1 or http://[::1] (TLS transport is not enabled in hft-grpc-server)"
    );
    let channel = tonic::transport::Endpoint::from_shared(endpoint.to_string())?
        .connect_timeout(std::time::Duration::from_secs(5))
        .timeout(std::time::Duration::from_secs(5))
        .connect()
        .await
        .map_err(|_| anyhow::anyhow!("gRPC control server unavailable"))?;

    let mut client = proto::hft_control_client::HftControlClient::new(channel);
    let mut req = Request::new(Empty {});
    let header = tonic::metadata::MetadataValue::try_from(format!("Bearer {auth_token}"))
        .map_err(|_| anyhow::anyhow!("invalid authorization metadata"))?;
    req.metadata_mut().insert("authorization", header);

    let ack = client
        .pause_trading(req)
        .await
        .map_err(|status| {
            anyhow::anyhow!(
                "gRPC PauseTrading rejected: {:?} ({})",
                status.code(),
                status.message()
            )
        })?
        .into_inner();
    anyhow::ensure!(ack.ok, "gRPC PauseTrading returned ok=false");

    let mut hasher = Sha256::new();
    hasher.update(b"monday.grpc.pause_receipt.v1:");
    hasher.update(endpoint.as_bytes());
    hasher.update(b":");
    hasher.update(ack.timestamp_us.to_string().as_bytes());
    let receipt_sha256: String = hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();

    Ok(PauseReceipt {
        endpoint: endpoint.to_string(),
        timestamp_us: ack.timestamp_us,
        message: ack.message,
        receipt_sha256,
    })
}

/// Spawn the authenticated gRPC control server in the background.
pub fn spawn_grpc_server(
    execution_control: ExecutionControlHandle,
    port: u16,
) -> tokio::task::JoinHandle<()> {
    let addr = format!("0.0.0.0:{}", port).parse().unwrap();

    tokio::spawn(async move {
        if let Err(e) = start_grpc_server(execution_control, addr).await {
            error!("gRPC 服務器錯誤: {}", e);
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use engine::execution_worker::{CancelDispatchReport, ControlCommand};

    const CONTROL_PROTO: &str = include_str!("../../../../protos/hft_control.proto");

    #[test]
    fn test_now_us() {
        let ts = HftControlService::now_us();
        assert!(ts > 0);
    }

    #[test]
    fn proto_schema_excludes_direct_mutation_rpcs_and_retains_operator_controls() {
        let rpc_lines: Vec<&str> = CONTROL_PROTO
            .lines()
            .map(str::trim)
            .filter(|line| line.starts_with("rpc ") || line.starts_with("message "))
            .collect();
        let declarations = rpc_lines.join("\n");

        for retired in [
            "rpc LoadModel",
            "message LoadModelRequest",
            "rpc ResumeTrading",
            "rpc UpdateRiskConfig",
            "message RiskConfigUpdate",
        ] {
            assert!(
                !declarations.contains(retired),
                "hft_control.proto must not expose retired mutation surface {retired:?}"
            );
        }

        for required in [
            "rpc PauseTrading",
            "rpc EnterDegradeMode",
            "rpc EmergencyStop",
            "rpc GetStatus",
            "rpc GetPortfolioStatus",
            "rpc InspectExecutionAccounts",
            "rpc CancelAllOrders",
            "rpc CancelOrdersFiltered",
            "rpc CancelOrderById",
            "rpc ReplaceOrder",
            "rpc HealthCheck",
        ] {
            assert!(
                declarations.contains(required),
                "hft_control.proto must retain operator RPC {required:?}"
            );
        }
    }

    #[test]
    fn grpc_auth_requires_a_long_exact_bearer_token() {
        assert!(validate_grpc_auth_token("short").is_err());
        assert!(validate_grpc_auth_token(&"a".repeat(32)).is_ok());

        let token = "a".repeat(32);
        let mut interceptor = grpc_auth_interceptor(token.clone());
        assert!(interceptor(Request::new(())).is_err());

        let mut request = Request::new(());
        request.metadata_mut().insert(
            "authorization",
            format!("Bearer {token}").parse().expect("metadata value"),
        );
        assert!(interceptor(request).is_ok());
    }

    #[test]
    fn cancel_by_id_can_resolve_an_exchange_only_order_from_authoritative_state() {
        let order_id = OrderId("venue-order-1".to_string());
        let symbol = Symbol::new("123");
        let snapshot = engine::execution_worker::WorkerReconcileSnapshot {
            clients: vec![engine::execution_worker::ClientReconcileSnapshot {
                client_index: 0,
                venue: Some(VenueId::POLYMARKET),
                account_id: Some(AccountId("poly-main".to_string())),
                open_orders: Ok(vec![ports::OpenOrder {
                    order_id: order_id.clone(),
                    client_order_id: None,
                    symbol: symbol.clone(),
                    side: Side::Buy,
                    order_type: hft_core::OrderType::Limit,
                    original_quantity: Quantity(Decimal::from(2)),
                    remaining_quantity: Quantity(Decimal::from(2)),
                    filled_quantity: Quantity(Decimal::ZERO),
                    price: Some(Price(Decimal::new(51, 2))),
                    status: ports::OrderStatus::Accepted,
                    created_at: 1,
                    updated_at: 1,
                }]),
                balances: None,
                positions: None,
                recent_fills: None,
                ..Default::default()
            }],
        };

        assert_eq!(
            authoritative_open_order_symbol(&snapshot, &order_id)
                .expect("authoritative order identity"),
            (
                symbol,
                Some(VenueId::POLYMARKET),
                Some(AccountId("poly-main".to_string()))
            )
        );
        assert!(matches!(
            authoritative_open_order_symbol(&snapshot, &OrderId("missing".to_string())),
            Err(HftError::OrderNotFound(_))
        ));
    }

    #[test]
    fn authoritative_account_mapping_preserves_data_unsupported_and_errors() {
        let snapshot = engine::execution_worker::WorkerReconcileSnapshot {
            clients: vec![
                engine::execution_worker::ClientReconcileSnapshot {
                    client_index: 0,
                    venue: Some(VenueId::POLYMARKET),
                    account_id: Some(AccountId("poly-main".to_string())),
                    open_orders: Ok(Vec::new()),
                    balances: Some(Ok(vec![ports::AccountBalance {
                        asset: "USDC".to_string(),
                        available: Decimal::from(10),
                        frozen: Decimal::ONE,
                        total: Decimal::from(11),
                        usd_value: Some(Decimal::from(11)),
                    }])),
                    positions: Some(Ok(vec![ports::Position {
                        symbol: Symbol::new("123"),
                        quantity: Quantity(Decimal::from(2)),
                        avg_price: Price(Decimal::new(51, 2)),
                        unrealized_pnl: Decimal::new(5, 2),
                        realized_pnl: Decimal::ZERO,
                    }])),
                    recent_fills: Some(Ok(vec![ports::AccountFill {
                        fill_id: "fill-1".to_string(),
                        order_id: OrderId("order-1".to_string()),
                        symbol: Symbol::new("123"),
                        side: Side::Buy,
                        price: Price(Decimal::new(51, 2)),
                        quantity: Quantity(Decimal::ONE),
                        fee: Some(Decimal::new(1, 3)),
                        timestamp: 123_000,
                    }])),
                    ..Default::default()
                },
                engine::execution_worker::ClientReconcileSnapshot {
                    client_index: 1,
                    venue: Some(VenueId::BINANCE),
                    account_id: None,
                    open_orders: Ok(Vec::new()),
                    balances: None,
                    positions: None,
                    recent_fills: Some(Err(HftError::Network("history unavailable".to_string()))),
                    ..Default::default()
                },
            ],
        };

        let inspection = execution_account_inspection_to_proto(snapshot, 42);
        assert_eq!(inspection.clients.len(), 2);
        let polymarket = &inspection.clients[0];
        assert_eq!(polymarket.venue.as_deref(), Some("POLYMARKET"));
        assert_eq!(polymarket.account_id.as_deref(), Some("poly-main"));
        let balances = polymarket.balances.as_ref().expect("balances snapshot");
        assert_eq!(balances.status, SnapshotStatus::Data as i32);
        assert_eq!(balances.balances[0].total, "11");
        let positions = polymarket.positions.as_ref().expect("positions snapshot");
        assert_eq!(positions.status, SnapshotStatus::Data as i32);
        assert_eq!(positions.positions[0].symbol, "123");
        let fills = polymarket.recent_fills.as_ref().expect("fills snapshot");
        assert_eq!(fills.status, SnapshotStatus::Data as i32);
        assert_eq!(fills.fills[0].fill_id, "fill-1");

        let binance = &inspection.clients[1];
        assert_eq!(
            binance.positions.as_ref().expect("positions").status,
            SnapshotStatus::Unsupported as i32
        );
        let binance_fills = binance.recent_fills.as_ref().expect("recent fills");
        assert_eq!(binance_fills.status, SnapshotStatus::Error as i32);
        assert!(binance_fills.error.contains("history unavailable"));
    }

    #[tokio::test]
    async fn operator_commands_fail_closed_without_execution_worker_or_valid_inputs() {
        let engine = Arc::new(Mutex::new(Engine::new(engine::EngineConfig::default())));
        let control = ExecutionControlHandle::new(engine, None, false);
        let service = HftControlService::with_execution_control(control);

        assert_eq!(
            service
                .inspect_execution_accounts(Request::new(Empty {}))
                .await
                .expect_err("inspection without worker must fail closed")
                .code(),
            tonic::Code::Unavailable
        );
        assert_eq!(
            service
                .cancel_order_by_id(Request::new(CancelOrderByIdRequest {
                    order_id: "unknown".to_string(),
                }))
                .await
                .expect_err("cancel_order_by_id without worker must fail closed")
                .code(),
            tonic::Code::Unavailable
        );
        assert_eq!(
            service
                .replace_order(Request::new(ReplaceOrderRequest {
                    order_id: "unknown".to_string(),
                    symbol: "123".to_string(),
                    new_quantity: None,
                    new_price: None,
                }))
                .await
                .expect_err("replace_order without fields must reject")
                .code(),
            tonic::Code::InvalidArgument
        );
        assert_eq!(
            service
                .replace_order(Request::new(ReplaceOrderRequest {
                    order_id: "unknown".to_string(),
                    symbol: "123".to_string(),
                    new_quantity: Some("1".to_string()),
                    new_price: None,
                }))
                .await
                .expect_err("replace_order for unknown OMS order must return not_found")
                .code(),
            tonic::Code::NotFound
        );
        assert_eq!(
            service
                .cancel_orders_filtered(Request::new(CancelAllOrdersRequest {
                    symbol: None,
                    venue: Some("NOT_A_VENUE".to_string()),
                }))
                .await
                .expect_err("unknown venue filter must reject")
                .code(),
            tonic::Code::InvalidArgument
        );
        let empty = service
            .cancel_orders_filtered(Request::new(CancelAllOrdersRequest {
                symbol: Some("123".to_string()),
                venue: Some("POLYMARKET".to_string()),
            }))
            .await
            .expect("empty OMS filter")
            .into_inner();
        assert!(empty.ok);
        assert_eq!(empty.orders_canceled, 0);
        assert_eq!(empty.orders_failed, 0);
    }

    #[tokio::test]
    async fn close_positions_is_explicitly_unsupported_after_emergency_cancel() {
        let engine = Arc::new(Mutex::new(Engine::new(engine::EngineConfig::default())));
        let (worker_tx, mut worker_rx) = tokio::sync::mpsc::unbounded_channel();
        let control = ExecutionControlHandle::new(engine.clone(), Some(worker_tx), true);
        let service = HftControlService::with_execution_control(control);
        let worker = tokio::spawn(async move {
            match worker_rx.recv().await.expect("control command") {
                ControlCommand::EnterEmergency { reply, .. } => reply
                    .send(CancelDispatchReport::default())
                    .expect("send cancellation report"),
                _ => panic!("unexpected control command"),
            }
        });

        let response = service
            .emergency_stop(Request::new(EmergencyStopRequest {
                reason: "test".to_string(),
                cancel_orders: true,
                close_positions: true,
            }))
            .await
            .expect("grpc response")
            .into_inner();

        assert!(!response.ok);
        assert!(response.message.contains("not implemented"));
        assert_eq!(
            engine.lock().await.trading_mode(),
            engine::TradingMode::Emergency
        );
        worker.await.expect("worker task");
    }

    #[tokio::test]
    async fn enter_degrade_mode_cannot_leave_emergency() {
        let mut engine = Engine::new(engine::EngineConfig::default());
        engine.emergency_exit();
        let engine = Arc::new(Mutex::new(engine));
        let control = ExecutionControlHandle::new(engine.clone(), None, false);
        let service = HftControlService::with_execution_control(control);

        let error = service
            .enter_degrade_mode(Request::new(Empty {}))
            .await
            .expect_err("Emergency must stay sticky");
        assert_eq!(error.code(), tonic::Code::FailedPrecondition);
        assert!(error.message().contains("sticky"));
        assert_eq!(
            engine.lock().await.trading_mode(),
            engine::TradingMode::Emergency
        );
    }

    #[tokio::test]
    async fn enter_degrade_mode_cannot_resume_paused_worker() {
        let engine = Arc::new(Mutex::new(Engine::new(engine::EngineConfig::default())));
        let (worker_tx, mut worker_rx) = tokio::sync::mpsc::unbounded_channel();
        let control = ExecutionControlHandle::new(engine.clone(), Some(worker_tx), true);
        let service = HftControlService::new(control);
        let worker = tokio::spawn(async move {
            match worker_rx.recv().await.expect("pause command") {
                ControlCommand::SetIntake {
                    enabled: false,
                    reply,
                } => reply.send(Ok(())).expect("pause acknowledgement"),
                _ => panic!("pause must disable worker intake"),
            }
            worker_rx
        });

        service.pause_trading(Request::new(Empty {})).await.unwrap();
        let mut worker_rx = worker.await.unwrap();
        let error = service
            .enter_degrade_mode(Request::new(Empty {}))
            .await
            .expect_err("degrade must not act as a disabled direct-resume route");

        assert_eq!(error.code(), tonic::Code::FailedPrecondition);
        assert_eq!(
            engine.lock().await.trading_mode(),
            engine::TradingMode::Paused
        );
        assert!(
            worker_rx.try_recv().is_err(),
            "degrade must not reopen worker intake"
        );
    }

    #[tokio::test]
    async fn enter_degrade_mode_keeps_active_worker_intake() {
        let engine = Arc::new(Mutex::new(Engine::new(engine::EngineConfig::default())));
        let (worker_tx, mut worker_rx) = tokio::sync::mpsc::unbounded_channel();
        let control = ExecutionControlHandle::new(engine.clone(), Some(worker_tx), true);
        let service = HftControlService::new(control);

        let response = service
            .enter_degrade_mode(Request::new(Empty {}))
            .await
            .expect("active mode may reduce its trading rate")
            .into_inner();

        assert!(response.ok);
        assert_eq!(
            engine.lock().await.trading_mode(),
            engine::TradingMode::Degraded
        );
        assert!(
            worker_rx.try_recv().is_err(),
            "degrade must preserve worker intake"
        );
    }

    #[tokio::test]
    async fn paused_engine_is_not_reported_as_healthy() {
        let mut engine = Engine::new(engine::EngineConfig::default());
        engine.pause_trading();
        let control = ExecutionControlHandle::new(Arc::new(Mutex::new(engine)), None, false);
        let service = HftControlService::new(control);

        let response = service
            .health_check(Request::new(Empty {}))
            .await
            .expect("health response")
            .into_inner();

        assert!(!response.healthy);
        assert_eq!(response.status, "unhealthy");
        assert!(response.components["engine"].message.contains("Paused"));
    }

    #[tokio::test]
    async fn read_rpcs_complete_lock_free_while_engine_mutex_is_held() {
        let engine = Arc::new(Mutex::new(Engine::new(engine::EngineConfig::default())));
        let control = ExecutionControlHandle::new(Arc::clone(&engine), None, false);
        let service = HftControlService::new(control);

        // Hold the Engine mutex across all three cold read RPCs; none may contend on it.
        let _engine_guard = engine.lock().await;

        let health = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            service.health_check(Request::new(Empty {})),
        )
        .await
        .expect("health_check must not block on Mutex<Engine>")
        .expect("health_check response")
        .into_inner();
        assert!(health.healthy);

        let status = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            service.get_status(Request::new(Empty {})),
        )
        .await
        .expect("get_status must not block on Mutex<Engine>")
        .expect("get_status response")
        .into_inner();
        assert!(status.is_running);
        assert_eq!(status.trading_mode, "Normal");

        let portfolio = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            service.get_portfolio_status(Request::new(Empty {})),
        )
        .await
        .expect("get_portfolio_status must not block on Mutex<Engine>")
        .expect("get_portfolio_status response")
        .into_inner();
        assert!(portfolio.timestamp_us > 0);
    }

    #[tokio::test]
    async fn prepare_grpc_server_validates_token_and_binds_before_start() {
        let previous = std::env::var_os("HFT_GRPC_AUTH_TOKEN");
        std::env::remove_var("HFT_GRPC_AUTH_TOKEN");
        let missing_err = prepare_grpc_server(std::net::SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .err()
            .expect("missing token must fail before runtime start");
        assert!(missing_err
            .to_string()
            .contains("HFT_GRPC_AUTH_TOKEN is required"));

        std::env::set_var("HFT_GRPC_AUTH_TOKEN", "0123456789abcdef0123456789abcdef");
        let prepared = prepare_grpc_server(std::net::SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .expect("valid token and ephemeral loopback port must bind");
        let bound_addr = prepared.local_addr();
        assert!(
            prepare_grpc_server(bound_addr).await.is_err(),
            "occupied port must fail closed before runtime start"
        );
        drop(prepared);

        match previous {
            Some(value) => std::env::set_var("HFT_GRPC_AUTH_TOKEN", value),
            None => std::env::remove_var("HFT_GRPC_AUTH_TOKEN"),
        }
    }

    #[tokio::test]
    async fn request_pause_trading_authenticates_pauses_engine_and_returns_receipt() {
        let token = "grpc-pause-bridge-token-0123456789abcdef";
        let wrong_token = "wrong-pause-bridge-token-0123456789abcde";

        // Non-loopback plaintext HTTP and unconfigured HTTPS must both fail closed before connecting.
        assert!(request_pause_trading("http://10.0.0.5:9092", token)
            .await
            .is_err());
        assert!(
            request_pause_trading("https://control.internal:9092", token)
                .await
                .is_err()
        );

        let engine = Arc::new(Mutex::new(Engine::new(engine::EngineConfig::default())));
        let control = ExecutionControlHandle::new(engine.clone(), None, false);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let incoming =
            tonic::transport::server::TcpIncoming::from_listener(listener, true, None).unwrap();
        let prepared = PreparedGrpcServer {
            incoming,
            local_addr: addr,
            auth_token: token.to_string(),
        };
        let server_handle = prepared.start(control);
        let endpoint = format!("http://{addr}");

        // Wrong token must be rejected with Unauthenticated without pausing the engine.
        let bad_err = request_pause_trading(&endpoint, wrong_token)
            .await
            .expect_err("wrong bearer token must be rejected");
        assert!(bad_err.to_string().contains("Unauthenticated"));
        assert_eq!(
            engine.lock().await.trading_mode(),
            engine::TradingMode::Normal
        );

        // Valid token pauses the engine and returns a 64-hex SHA-256 receipt digest.
        let receipt = request_pause_trading(&endpoint, token)
            .await
            .expect("authenticated PauseTrading must succeed");
        assert_eq!(receipt.endpoint, endpoint);
        assert_eq!(receipt.receipt_sha256.len(), 64);
        assert!(receipt
            .receipt_sha256
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
        assert_eq!(
            engine.lock().await.trading_mode(),
            engine::TradingMode::Paused
        );

        server_handle.abort();
        let _ = server_handle.await;
    }
}
