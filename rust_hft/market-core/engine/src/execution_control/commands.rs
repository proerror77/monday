use super::reconcile_holdings::{cancel_target, collect_open_targets};
use super::ExecutionControlHandle;
use crate::execution_worker::{CancelDispatchReport, CancelScope, CancelTarget, ControlCommand};
use hft_core::{AccountId, HftError, HftResult, OrderId, Symbol, VenueId};
use rust_decimal::Decimal;
use tokio::sync::{mpsc, oneshot};

impl ExecutionControlHandle {
    pub async fn pause_trading(&self) -> HftResult<()> {
        let _operation = self.operation_gate.lock().await;
        self.pause_trading_unlocked().await
    }

    pub(super) async fn pause_trading_unlocked(&self) -> HftResult<()> {
        self.engine.lock().await.pause_trading();
        if self.execution_enabled {
            self.close_intake().await?;
        }
        Ok(())
    }

    pub async fn resume_trading(&self) -> HftResult<()> {
        let _operation = self.operation_gate.lock().await;
        self.resume_trading_unlocked(crate::TradingMode::Normal)
            .await
    }

    pub async fn enter_degrade_mode(&self) -> HftResult<()> {
        let _operation = self.operation_gate.lock().await;
        let mut engine = self.engine.lock().await;
        match engine.trading_mode() {
            crate::TradingMode::Emergency => {
                return Err(HftError::Risk(
                    "Emergency mode is sticky; restart is required".to_string(),
                ));
            }
            crate::TradingMode::Paused => {
                return Err(HftError::Risk(
                    "degraded mode cannot resume paused execution".to_string(),
                ));
            }
            crate::TradingMode::Normal | crate::TradingMode::Degraded => {}
        }
        engine.ensure_active_degrade_ready()?;
        engine.enter_degrade_mode();
        Ok(())
    }

    pub(super) async fn resume_trading_unlocked(
        &self,
        target_mode: crate::TradingMode,
    ) -> HftResult<()> {
        // Serialize the enable send with the emergency latch. Never hold the
        // engine across a worker ACK. Recheck after any in-flight enable.
        let pending = {
            let engine = self.engine.lock().await;
            if engine.trading_mode() == crate::TradingMode::Emergency {
                return Err(HftError::Risk(
                    "Emergency mode is sticky; restart is required".to_string(),
                ));
            }
            engine.ensure_risk_resume_ready()?;
            self.execution_enabled
                .then(|| self.request_intake(true))
                .transpose()?
        };
        if let Some(reply) = pending {
            self.await_intake(reply).await?;
        }
        let mut engine = self.engine.lock().await;
        if engine.trading_mode() == crate::TradingMode::Emergency {
            drop(engine);
            if self.execution_enabled {
                self.close_intake().await?;
            }
            return Err(HftError::Risk(
                "Emergency mode is sticky; restart is required".to_string(),
            ));
        }
        if let Err(error) = engine.ensure_risk_resume_ready() {
            engine.pause_trading();
            drop(engine);
            if self.execution_enabled {
                self.close_intake().await?;
            }
            return Err(error);
        }
        match target_mode {
            crate::TradingMode::Normal | crate::TradingMode::Degraded => {
                // Enabled execution has acknowledged intake before this controlled restore.
                engine.set_trading_mode(target_mode);
            }
            crate::TradingMode::Paused | crate::TradingMode::Emergency => {
                drop(engine);
                if self.execution_enabled {
                    self.close_intake().await?;
                }
                return Err(HftError::Risk(
                    "cannot resume execution into a non-trading mode".to_string(),
                ));
            }
        }
        Ok(())
    }

    pub async fn emergency_stop(&self, cancel_orders: bool) -> HftResult<CancelDispatchReport> {
        if !cancel_orders {
            // The non-cancelling API is a reversible pause.
            self.pause_trading().await?;
            return Ok(CancelDispatchReport::default());
        }
        // A reconciliation may hold operation_gate across venue I/O. The
        // engine's sticky Emergency state supersedes any pending restore.
        let targets = {
            let mut engine = self.engine.lock().await;
            engine.emergency_exit();
            collect_open_targets(&engine, None, None, None)
        };

        self.dispatch_cancellations(targets, true, CancelScope::All)
            .await
    }

    pub async fn cancel_all_orders(&self) -> HftResult<CancelDispatchReport> {
        let targets = {
            let engine = self.engine.lock().await;
            collect_open_targets(&engine, None, None, None)
        };
        self.dispatch_cancellations(targets, false, CancelScope::All)
            .await
    }

    pub async fn cancel_orders_filtered(
        &self,
        symbol: Option<Symbol>,
        venue: Option<VenueId>,
    ) -> HftResult<CancelDispatchReport> {
        let targets = {
            let engine = self.engine.lock().await;
            if venue.is_some()
                && engine
                    .account_ledger()
                    .open_bound_orders()
                    .into_iter()
                    .any(|order| {
                        symbol.as_ref().is_none_or(|value| &order.symbol == value)
                            && order.venue.is_none()
                    })
            {
                return Err(HftError::Execution(
                    "cannot safely apply venue filter to OMS orders without venue metadata"
                        .to_string(),
                ));
            }
            collect_open_targets(&engine, symbol.as_ref(), venue, None)
        };
        self.dispatch_cancellations(targets, false, CancelScope::Filter { symbol, venue })
            .await
    }

    pub async fn cancel_orders_for_strategy(
        &self,
        strategy_id: &str,
    ) -> HftResult<CancelDispatchReport> {
        let targets = {
            let engine = self.engine.lock().await;
            collect_open_targets(&engine, None, None, Some(strategy_id))
        };
        self.dispatch_cancellations(
            targets,
            false,
            CancelScope::Strategy(strategy_id.to_string()),
        )
        .await
    }

    pub async fn cancel_order(
        &self,
        order_id: OrderId,
        symbol: Symbol,
    ) -> HftResult<CancelDispatchReport> {
        let target = {
            let engine = self.engine.lock().await;
            engine.account_ledger().order_by_id(&order_id).map_or(
                CancelTarget {
                    order_id: order_id.clone(),
                    symbol,
                    venue: None,
                    account_id: engine.get_account_for_order(&order_id),
                },
                cancel_target,
            )
        };
        self.dispatch_cancellations(vec![target], false, CancelScope::Explicit)
            .await
    }

    /// Cancel an exchange-open order discovered from an authoritative client snapshot even when
    /// Monday has no restored OMS record for it. Venue/account identity is mandatory so the
    /// cancellation cannot be routed by a possibly incomplete symbol catalog after restart.
    pub async fn cancel_authoritative_order(
        &self,
        order_id: OrderId,
        symbol: Symbol,
        venue: Option<VenueId>,
        account_id: Option<AccountId>,
    ) -> HftResult<CancelDispatchReport> {
        if venue.is_none() && account_id.is_none() {
            return Err(HftError::Execution(
                "authoritative cancellation requires venue or account routing identity".to_string(),
            ));
        }
        self.dispatch_cancellations(
            vec![CancelTarget {
                order_id,
                symbol,
                venue,
                account_id,
            }],
            false,
            CancelScope::Explicit,
        )
        .await
    }

    pub async fn replace_order(
        &self,
        order_id: OrderId,
        symbol: Symbol,
        new_quantity: Option<hft_core::Quantity>,
        new_price: Option<hft_core::Price>,
    ) -> HftResult<()> {
        if new_quantity.is_none() && new_price.is_none() {
            return Err(HftError::InvalidOrder(
                "replacement requires a new quantity or price".to_string(),
            ));
        }
        {
            let engine = self.engine.lock().await;
            if matches!(
                engine.trading_mode(),
                crate::TradingMode::Paused | crate::TradingMode::Emergency
            ) {
                return Err(HftError::Risk(
                    "order replacement is disabled while trading is paused or emergency-latched"
                        .to_string(),
                ));
            }
            let order = engine
                .account_ledger()
                .order_by_id(&order_id)
                .ok_or_else(|| {
                    HftError::OrderNotFound(format!(
                        "replacement requires an OMS-tracked order: {}",
                        order_id.0
                    ))
                })?;
            if order.symbol != symbol {
                return Err(HftError::InvalidOrder(format!(
                    "replacement symbol mismatch for {}: expected {}, got {}",
                    order_id.0,
                    order.symbol.as_str(),
                    symbol.as_str()
                )));
            }
            if !order.state.is_open() {
                return Err(HftError::InvalidOrder(format!(
                    "order {} is not open and cannot be replaced",
                    order_id.0
                )));
            }
            if order.filled_qty.0 > Decimal::ZERO {
                return Err(HftError::InvalidOrder(format!(
                    "order {} is partially filled; cancel and submit a new reviewed intent",
                    order_id.0
                )));
            }
            if let Some(quantity) = new_quantity {
                if quantity.0 <= Decimal::ZERO {
                    return Err(HftError::InvalidOrder(
                        "replacement quantity must be positive".to_string(),
                    ));
                }
                if quantity.0 > order.original_qty.0 {
                    return Err(HftError::Risk(format!(
                        "replacement quantity cannot increase from {} to {} without a new risk-reviewed intent",
                        order.original_qty.0, quantity.0
                    )));
                }
            }
            if new_price.is_some_and(|price| price.0 <= Decimal::ZERO) {
                return Err(HftError::InvalidOrder(
                    "replacement price must be positive".to_string(),
                ));
            }
            engine.validate_replacement_risk(&order_id, new_quantity, new_price)?;
        }
        let worker_tx = self.worker_sender()?;
        let (reply_tx, reply_rx) = oneshot::channel();
        worker_tx
            .send(ControlCommand::ReplaceOrder {
                order_id,
                symbol,
                new_quantity,
                new_price,
                reply: reply_tx,
            })
            .map_err(|_| HftError::Execution("execution worker control channel closed".into()))?;
        self.await_reply(reply_rx, "order replacement")
            .await?
            .map_err(HftError::Execution)
    }

    pub(super) async fn dispatch_cancellations(
        &self,
        targets: Vec<CancelTarget>,
        emergency: bool,
        scope: CancelScope,
    ) -> HftResult<CancelDispatchReport> {
        if targets.is_empty() && !self.execution_enabled {
            return Ok(CancelDispatchReport::default());
        }

        let worker_tx = self.worker_sender()?;
        let (reply_tx, reply_rx) = oneshot::channel();
        let command = if emergency {
            ControlCommand::EnterEmergency {
                targets,
                reply: reply_tx,
            }
        } else {
            ControlCommand::CancelOrders {
                targets,
                scope,
                reply: reply_tx,
            }
        };
        worker_tx
            .send(command)
            .map_err(|_| HftError::Execution("execution worker control channel closed".into()))?;
        self.await_reply(reply_rx, "cancellation").await
    }

    fn request_intake(&self, enabled: bool) -> HftResult<oneshot::Receiver<Result<(), String>>> {
        let worker_tx = self.worker_sender()?;
        let (reply_tx, reply_rx) = oneshot::channel();
        worker_tx
            .send(ControlCommand::SetIntake {
                enabled,
                reply: reply_tx,
            })
            .map_err(|_| HftError::Execution("execution worker control channel closed".into()))?;
        Ok(reply_rx)
    }

    async fn close_intake(&self) -> HftResult<()> {
        self.await_intake(self.request_intake(false)?).await
    }

    async fn await_intake(&self, reply_rx: oneshot::Receiver<Result<(), String>>) -> HftResult<()> {
        self.await_reply(reply_rx, "execution intake")
            .await?
            .map_err(HftError::Execution)
    }

    pub(super) fn worker_sender(&self) -> HftResult<mpsc::UnboundedSender<ControlCommand>> {
        self.worker_tx.clone().ok_or_else(|| {
            HftError::Execution("execution worker control is unavailable".to_string())
        })
    }

    pub(super) async fn await_reply<T>(
        &self,
        reply_rx: oneshot::Receiver<T>,
        operation: &str,
    ) -> HftResult<T> {
        tokio::time::timeout(self.response_timeout, reply_rx)
            .await
            .map_err(|_| HftError::Timeout(format!("{operation} control reply timed out")))?
            .map_err(|_| HftError::Execution(format!("{operation} control reply dropped")))
    }
}
