use crate::dataflow::{self, EventConsumer};
use crate::execution_queues::EngineQueues;
use crate::execution_worker;
use crate::feed_validity::{FeedTransitionOutcome, FeedValidityGate};
use crate::latency_monitor::LatencyMonitor;
use crate::rate_budget;
use crate::telemetry::TelemetryEventProducer;
use crate::{gcd, AccountLedger, Engine, PendingMarketEvent, PendingStrategyInput, TradingMode};
use hft_core::{AccountId, HftError, HftResult, Symbol, Timestamp, VenueId, VenueSymbol};
use ports::{ExecutionClient, Strategy, VenueSpec};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::Notify;
use tracing::warn;

impl Engine {
    /// Attach an optional wait-free SPSC producer for structured cold execution telemetry records.
    pub fn set_telemetry_event_producer(&mut self, producer: TelemetryEventProducer) {
        self.telemetry_event_tx = Some(producer);
    }

    /// Borrow the unified per-`(VenueId, Symbol)` market-feed validity gate.
    #[inline]
    pub fn feed_validity(&self) -> &FeedValidityGate {
        &self.feed_validity
    }

    /// Mutably borrow the unified per-`(VenueId, Symbol)` market-feed validity gate.
    #[inline]
    pub fn feed_validity_mut(&mut self) -> &mut FeedValidityGate {
        &mut self.feed_validity
    }

    /// Pre-register a cold-start `(VenueId, Symbol)` as `FeedValidity::NotSeeded`.
    pub fn register_feed_symbol(&mut self, venue: VenueId, symbol: Symbol) {
        self.feed_validity
            .register_symbol(VenueSymbol::new(venue, symbol));
    }

    /// Register per-instrument fixed-point precision for canonical depth book reconstruction.
    pub fn register_instrument_precision(
        &mut self,
        key: VenueSymbol,
        precision: hft_core::InstrumentPrecision,
    ) {
        self.aggregation_engine
            .register_instrument_precision(key, precision);
    }

    /// Registers validated startup instrument metadata and exact fixed-point precision into
    /// BOTH `AggregationEngine` (`CanonicalDepthBook`) and `AccountLedger` before feeds open.
    ///
    /// Fails closed if the symbol-keyed `AccountLedger` already holds a different
    /// `InstrumentPrecision` for `instrument.symbol` (e.g. conflicting cross-venue lot/tick
    /// precision for the same symbol), leaving both `AggregationEngine` and `AccountLedger`
    /// unmodified on error. Identical precision registrations are idempotent.
    pub fn register_startup_instrument_precision(
        &mut self,
        mut instrument: crate::LedgerInstrument,
        precision: hft_core::InstrumentPrecision,
    ) -> HftResult<()> {
        if let Some(existing) = self.account_ledger.instrument(&instrument.symbol) {
            if let Some(existing_prec) = existing.precision.as_ref() {
                if existing_prec != &precision {
                    return Err(HftError::Config(format!(
                        "conflicting AccountLedger InstrumentPrecision for symbol {} (existing venue {}: {:?} vs incoming venue {}: {:?})",
                        instrument.symbol, existing.venue, existing_prec, instrument.venue, precision
                    )));
                }
            }
        }
        let key = VenueSymbol::new(instrument.venue, instrument.symbol.clone());
        self.aggregation_engine
            .register_instrument_precision(key, precision.clone());
        let needs_ledger_insert = self
            .account_ledger
            .instrument(&instrument.symbol)
            .is_none_or(|existing| existing.precision.is_none());
        if needs_ledger_insert {
            instrument.precision = Some(precision);
            self.account_ledger.register_instrument(instrument);
        }
        Ok(())
    }

    /// Returns the registered canonical-book `InstrumentPrecision` for `(venue, symbol)`, if any.
    #[inline]
    pub fn canonical_book_precision(
        &self,
        key: &VenueSymbol,
    ) -> Option<&hft_core::InstrumentPrecision> {
        self.aggregation_engine.instrument_precision(key)
    }

    /// Returns the registered `AccountLedger` instrument metadata for `symbol`, if any.
    #[inline]
    pub fn ledger_instrument(&self, symbol: &Symbol) -> Option<&crate::LedgerInstrument> {
        self.account_ledger.instrument(symbol)
    }

    /// Latches an external/on-chain fault into `FeedValidityGate` (`Gapped` + protective
    /// cancel-all) for `(venue, symbol)`. Unlike ordinary disconnects, normal market snapshots
    /// cannot auto-clear this fault until [`Self::clear_external_feed_fault`] is called after
    /// resync and state verification succeed.
    pub fn trigger_external_feed_fault(
        &mut self,
        venue: VenueId,
        symbol: Option<&Symbol>,
        now_us: Timestamp,
        reason: &str,
    ) -> FeedTransitionOutcome {
        let outcome = self
            .feed_validity
            .trip_external_fault(Some(venue), symbol, now_us);
        self.markout_tracker
            .invalidate_book_scope(Some(venue), symbol, Some(now_us));
        self.record_feed_transition_outcome(outcome, Some(venue), symbol, reason);
        self.sync_feed_validity_telemetry();
        outcome
    }

    /// Clears a latched external/on-chain fault after resync and state verification succeed,
    /// re-enabling normal post-resync market seed recovery.
    pub fn clear_external_feed_fault(
        &mut self,
        venue: VenueId,
        symbol: Option<&Symbol>,
        now_us: Timestamp,
    ) -> usize {
        let cleared = self
            .feed_validity
            .clear_external_fault(Some(venue), symbol, now_us);
        self.sync_feed_validity_telemetry();
        cleared
    }

    /// Evaluate feed silence timeouts at an explicit timestamp, canceling open orders for
    /// newly silent symbols and evicting stale aggregation state.
    pub fn evaluate_feed_silence(&mut self, now_us: Timestamp) -> usize {
        let mut stale_keys = std::mem::take(&mut self.feed_silence_buf);
        self.feed_validity.evaluate_silence(now_us, &mut stale_keys);
        let newly_stale = stale_keys.len();
        for key in &stale_keys {
            self.record_feed_transition_outcome(
                FeedTransitionOutcome {
                    entered_stale: true,
                    should_cancel_open_orders: true,
                    ..Default::default()
                },
                Some(key.venue),
                Some(&key.symbol),
                "feed silence timeout",
            );
        }
        stale_keys.clear();
        self.feed_silence_buf = stale_keys;
        if newly_stale > 0 {
            self.aggregation_engine.cleanup_stale_data(now_us);
            self.last_stale_cleanup_us = now_us;
        }
        newly_stale
    }

    /// Attach verified deployment ceilings to every strategy intent at the engine boundary.
    pub fn set_intent_execution_limits(
        &mut self,
        max_slippage_bps: Option<i32>,
        max_order_notional: Option<rust_decimal::Decimal>,
        max_order_quantity: Option<rust_decimal::Decimal>,
    ) -> HftResult<()> {
        if max_slippage_bps.is_some_and(|value| !(1..=10_000).contains(&value)) {
            return Err(HftError::Config(
                "intent max_slippage_bps must be in 1..=10000".to_string(),
            ));
        }
        if max_order_notional.is_some_and(|value| value <= rust_decimal::Decimal::ZERO) {
            return Err(HftError::Config(
                "intent max_order_notional must be positive".to_string(),
            ));
        }
        if max_order_quantity.is_some_and(|value| value <= rust_decimal::Decimal::ZERO) {
            return Err(HftError::Config(
                "intent max_order_quantity must be positive".to_string(),
            ));
        }
        self.intent_max_slippage_bps = max_slippage_bps;
        self.intent_max_order_notional = max_order_notional;
        self.intent_max_order_quantity = max_order_quantity;
        Ok(())
    }

    pub(crate) fn apply_intent_execution_limits(
        &self,
        lifecycle: &mut ports::OrderIntentLifecycle,
    ) {
        let configured_latency = self.config.intent_max_latency_us.max(1);
        let max_latency = lifecycle
            .max_latency_us
            .map_or(configured_latency, |existing| {
                existing.min(configured_latency)
            });
        lifecycle.max_latency_us = Some(max_latency);
        lifecycle.valid_until = lifecycle
            .valid_until
            .min(lifecycle.created_ts.saturating_add(max_latency));
        if let Some(configured) = self.intent_max_slippage_bps {
            lifecycle.max_slippage_bps = Some(
                lifecycle
                    .max_slippage_bps
                    .map_or(configured, |existing| existing.min(configured)),
            );
        }
        if let Some(configured) = self.intent_max_order_notional {
            lifecycle.max_order_notional = Some(
                lifecycle
                    .max_order_notional
                    .map_or(configured, |existing| existing.min(configured)),
            );
        }
        if let Some(configured) = self.intent_max_order_quantity {
            lifecycle.max_order_quantity = Some(
                lifecycle
                    .max_order_quantity
                    .map_or(configured, |existing| existing.min(configured)),
            );
        }
    }

    /// Runtime supplies this registry from trusted adapter capabilities, not strategy input.
    pub fn set_execution_price_protection(
        &mut self,
        modes: HashMap<VenueId, ports::ExecutionPriceProtection>,
    ) {
        self.execution_price_protection = modes;
    }

    /// Runtime binds only in-process simulated venues whose cancel follows all final fills.
    /// External venue cancellation has no final cumulative quantity and requires readback.
    pub fn set_final_cancellation_venues(&mut self, venues: HashSet<VenueId>) {
        self.final_cancel_venues = venues;
    }

    pub(crate) fn price_protection_for(
        &self,
        intent: &ports::OrderIntent,
    ) -> ports::ExecutionPriceProtection {
        intent
            .target_venue
            .and_then(|venue| self.execution_price_protection.get(&venue).copied())
            .unwrap_or_default()
    }

    /// 设置执行队列系统（Runtime 设置）
    pub fn set_execution_queues(&mut self, queues: EngineQueues) {
        self.execution_queues = Some(queues);
    }

    /// Runtime binds the same single-worker control queue used by operator pause/resume.
    pub fn set_execution_control_sender(
        &mut self,
        sender: tokio::sync::mpsc::UnboundedSender<execution_worker::ControlCommand>,
    ) {
        self.execution_control_sender = Some(sender);
        if matches!(
            self.trading_mode(),
            TradingMode::Paused | TradingMode::Emergency
        ) {
            self.request_worker_intake_pause();
        }
    }

    pub(crate) fn request_worker_intake_pause(&self) {
        if let Some(sender) = &self.execution_control_sender {
            let (reply, _) = tokio::sync::oneshot::channel();
            if sender
                .send(execution_worker::ControlCommand::SetIntake {
                    enabled: false,
                    reply,
                })
                .is_err()
            {
                warn!("execution worker control queue is closed while pausing intake");
            }
        }
    }

    /// Installs or replaces the canonical in-process [`AccountLedger`].
    ///
    /// Replacing an already-configured ledger or installing a ledger with existing
    /// positions, active orders, or reconciliation exceptions pauses trading and
    /// requires independent reconciliation readback before resume.
    pub fn set_account_ledger(&mut self, ledger: AccountLedger) {
        let had_existing_state = self.ledger_configured || !self.account_ledger.is_pristine();
        let incoming_requires_recovery = ledger.has_active_orders()
            || !ledger.positions().is_empty()
            || !ledger.reconciliation_exceptions().is_empty()
            || !ledger.is_risk_ready();
        self.account_ledger = ledger;
        if had_existing_state || incoming_requires_recovery {
            self.account_ledger.mark_owners_replaced();
            self.pause_trading();
        }
        self.ledger_configured = true;
        self.mark_prices_full_sync_needed = true;
        self.sync_account_snapshot_now();
    }

    /// 設置策略到場所的映射（用於單場策略事件過濾）
    pub fn set_strategy_venue_mapping(&mut self, mapping: HashMap<String, VenueId>) {
        self.strategy_venue_mapping = mapping.into_iter().collect();
        self.rebuild_strategy_route_caches();
    }

    /// 設置策略到帳戶的映射（Phase 1 多帳戶）
    pub fn set_strategy_account_mapping(&mut self, mapping: HashMap<String, hft_core::AccountId>) {
        self.strategy_account_mapping = mapping.into_iter().collect();
        self.rebuild_strategy_route_caches();
    }

    pub(crate) fn rebuild_strategy_route_caches(&mut self) {
        self.strategy_venue_by_idx.clear();
        self.strategy_venue_by_idx
            .reserve(self.strategy_instance_ids.len());
        self.strategy_account_by_idx.clear();
        self.strategy_account_by_idx
            .reserve(self.strategy_instance_ids.len());
        for instance_id in &self.strategy_instance_ids {
            self.strategy_venue_by_idx
                .push(self.strategy_venue_mapping.get(instance_id).copied());
            let account = self
                .strategy_account_mapping
                .get(instance_id)
                .cloned()
                .or_else(|| {
                    instance_id
                        .split_once(':')
                        .and_then(|(base, _)| self.strategy_account_mapping.get(base).cloned())
                });
            self.strategy_account_by_idx.push(account);
        }
    }

    pub(crate) fn account_for_strategy(&self, strategy_id: &str) -> Option<hft_core::AccountId> {
        self.strategy_account_mapping
            .get(strategy_id)
            .cloned()
            .or_else(|| {
                strategy_id
                    .split_once(':')
                    .and_then(|(base, _)| self.strategy_account_mapping.get(base).cloned())
            })
    }

    /// 移出执行客户端给 worker 使用 (仅调用一次)
    pub fn take_execution_clients(&mut self) -> Vec<Box<dyn ExecutionClient>> {
        std::mem::take(&mut self.execution_clients)
    }

    /// Stage validated budget state and egress bindings before the execution worker starts.
    pub fn set_execution_rate_budget(
        &mut self,
        budget: rate_budget::RateBudget,
        account_egress: HashMap<AccountId, String>,
    ) {
        self.pending_execution_rate_budget = (budget, account_egress);
    }

    /// Move charged state once. Subsequent takes return empty, deny-all bindings.
    pub fn take_execution_rate_budget(
        &mut self,
    ) -> (rate_budget::RateBudget, HashMap<AccountId, String>) {
        std::mem::take(&mut self.pending_execution_rate_budget)
    }

    /// 获取引擎唤醒通知器的克隆，用于外部触发引擎唤醒
    pub fn get_wakeup_notify(&self) -> Arc<Notify> {
        self.wakeup_notify.clone()
    }

    /// Returns the lock-free atomic wakeup flag paired with [`Self::get_wakeup_notify`].
    pub fn get_wakeup_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.wakeup_flag)
    }

    /// 唤醒引擎（触发新的 tick 周期）
    pub fn wake_engine(&self) {
        self.wakeup_flag.store(true, Ordering::Release);
        self.wakeup_notify.notify_one();
    }

    /// 獲取延遲監控器的引用
    pub fn latency_monitor(&self) -> &LatencyMonitor {
        &self.latency_monitor
    }

    /// 設置 VenueSpec 映射
    pub fn set_venue_specs(&mut self, venue_specs: HashMap<VenueId, VenueSpec>) {
        self.venue_specs = venue_specs;
    }

    /// 添加單個 VenueSpec
    pub fn add_venue_spec(&mut self, venue_id: VenueId, spec: VenueSpec) {
        self.venue_specs.insert(venue_id, spec);
    }

    /// 註冊事件消費者 (對應一個 market adapter)
    pub fn register_event_consumer(&mut self, mut consumer: EventConsumer) {
        // 为消费者设置引擎唤醒通知器
        consumer.set_engine_notify(self.wakeup_notify.clone());
        consumer.set_wakeup_flag(Arc::clone(&self.wakeup_flag));
        self.event_consumers.push(consumer);
        self.telemetry
            .consumers_count
            .store(self.event_consumers.len() as u64, Ordering::Relaxed);
    }

    /// 創建配對的 EventIngester 和 EventConsumer (用於零拷貝適配器)
    pub fn create_event_ingester_pair(&mut self) -> Arc<std::sync::Mutex<dataflow::EventIngester>> {
        let config = dataflow::IngestionConfig {
            queue_capacity: self.config.ingestion.queue_capacity,
            stale_threshold_us: self.config.ingestion.stale_threshold_us,
            ..Default::default()
        };

        let (mut ingester, mut consumer) = dataflow::EventIngester::new(config);

        // 將引擎喚醒通知器掛載到攝取器與消費者
        let notify = self.wakeup_notify.clone();
        let flag = Arc::clone(&self.wakeup_flag);
        ingester.set_engine_notify(notify.clone());
        ingester.set_wakeup_flag(Arc::clone(&flag));
        ingester.set_telemetry(Arc::clone(&self.telemetry));
        consumer.set_engine_notify(notify);
        consumer.set_wakeup_flag(flag);

        // 註冊消費者到引擎
        self.event_consumers.push(consumer);
        self.telemetry
            .consumers_count
            .store(self.event_consumers.len() as u64, Ordering::Relaxed);

        // 返回攝取器供零拷貝適配器使用
        Arc::new(std::sync::Mutex::new(ingester))
    }

    /// 註冊策略
    pub fn register_strategy<S: Strategy + 'static>(&mut self, s: S) {
        // 在註冊策略時記錄其實例 ID（而不是類型名稱）
        let instance_id = self.extract_strategy_instance_id(&s);
        self.register_strategy_clock(s.clock_interval_micros());
        self.strategy_instance_ids.push(instance_id);
        self.strategies.push(Box::new(s));
        self.rebuild_strategy_route_caches();
        self.telemetry
            .strategies_count
            .store(self.strategies.len() as u64, Ordering::Relaxed);
    }

    pub fn register_strategy_boxed(&mut self, s: Box<dyn Strategy>) {
        // 在註冊策略時記錄其實例 ID（而不是類型名稱）
        let instance_id = self.extract_strategy_instance_id(s.as_ref());
        self.register_strategy_clock(s.clock_interval_micros());
        self.strategy_instance_ids.push(instance_id);
        self.strategies.push(s);
        self.rebuild_strategy_route_caches();
        self.telemetry
            .strategies_count
            .store(self.strategies.len() as u64, Ordering::Relaxed);
    }

    pub(crate) fn register_strategy_clock(&mut self, interval_us: Option<u64>) {
        let Some(interval_us) = interval_us.filter(|interval| *interval > 0) else {
            return;
        };
        self.strategy_clock_quantum_us = Some(
            self.strategy_clock_quantum_us
                .map_or(interval_us, |current| gcd(current, interval_us)),
        );
        self.next_strategy_clock_us = None;
    }

    pub(crate) fn queue_due_strategy_clock(&mut self, now: Timestamp) {
        let Some(quantum) = self.strategy_clock_quantum_us else {
            return;
        };
        let next = *self.next_strategy_clock_us.get_or_insert_with(|| {
            let floor = now - now % quantum;
            if now.is_multiple_of(quantum) {
                now
            } else {
                floor.saturating_add(quantum)
            }
        });
        if now < next {
            return;
        }

        let scheduled_at = now - now % quantum;
        if scheduled_at > next {
            self.stats.data_integrity_gaps = self.stats.data_integrity_gaps.saturating_add(1);
            self.telemetry
                .counters
                .data_integrity_gaps
                .fetch_add(1, Ordering::Relaxed);
            self.pause_trading();
        }
        self.next_strategy_clock_us = Some(scheduled_at.saturating_add(quantum));
        let insert_at = self
            .pending_market_events
            .iter()
            .position(|pending| pending.received_at > scheduled_at)
            .unwrap_or(self.pending_market_events.len());
        self.pending_market_events.insert(
            insert_at,
            PendingMarketEvent {
                input: PendingStrategyInput::Clock(scheduled_at),
                received_at: now,
                capture_boundary: hft_core::LatencyCaptureBoundary::Unspecified,
                book: None,
                canonical_book: None,
                markout_sample: None,
            },
        );
    }

    pub fn strategy_instance_ids(&self) -> Vec<String> {
        self.strategy_instance_ids.clone()
    }

    /// 通过策略 ID 获取策略的不可变引用
    #[allow(clippy::borrowed_box)]
    pub fn get_strategy_by_id(&self, strategy_id: &str) -> Option<&Box<dyn Strategy>> {
        let index = self
            .strategy_instance_ids
            .iter()
            .position(|id| id == strategy_id)?;
        self.strategies.get(index)
    }

    /// 通过策略 ID 获取策略的可变引用
    #[allow(clippy::borrowed_box)]
    pub fn get_strategy_mut_by_id(&mut self, strategy_id: &str) -> Option<&mut Box<dyn Strategy>> {
        let index = self
            .strategy_instance_ids
            .iter()
            .position(|id| id == strategy_id)?;
        self.strategies.get_mut(index)
    }

    /// 设置策略启用/禁用状态
    pub fn set_strategy_enabled(&mut self, strategy_id: &str, enabled: bool) -> HftResult<()> {
        let index = self
            .strategy_instance_ids
            .iter()
            .position(|id| id == strategy_id)
            .ok_or_else(|| HftError::Config(format!("策略 {} 不存在", strategy_id)))?;

        if enabled {
            // 从禁用列表中移除
            self.disabled_strategy_indices.remove(&index);
        } else {
            // 添加到禁用列表
            self.disabled_strategy_indices.insert(index);
        }

        Ok(())
    }

    pub fn replace_strategy(
        &mut self,
        index: usize,
        mut strategy: Box<dyn Strategy>,
    ) -> HftResult<()> {
        if index >= self.strategies.len() {
            return Err(HftError::Config(format!(
                "策略索引超出範圍: {} (總數 {})",
                index,
                self.strategies.len()
            )));
        }

        strategy.initialize()?;
        let instance_id = self.extract_strategy_instance_id(strategy.as_ref());

        if let Some(old) = self.strategies.get_mut(index) {
            let _ = old.shutdown();
        }

        self.strategies[index] = strategy;
        self.strategy_instance_ids[index] = instance_id;
        self.rebuild_strategy_route_caches();
        Ok(())
    }

    /// 提取策略實例 ID（用於事件過濾映射）：優先使用 Strategy::id()
    pub(crate) fn extract_strategy_instance_id<S: Strategy + ?Sized>(
        &self,
        strategy: &S,
    ) -> String {
        strategy.id().to_string()
    }

    /// 註冊風控管理器
    pub fn register_risk_manager<R: ports::RiskManager + 'static>(&mut self, r: R) {
        self.risk_manager = Some(Box::new(r));
    }

    pub fn register_risk_manager_boxed(&mut self, r: Box<dyn ports::RiskManager>) {
        self.risk_manager = Some(r);
    }

    /// 註冊執行客戶端
    pub fn register_execution_client<E: ExecutionClient + 'static>(&mut self, e: E) {
        self.execution_clients.push(Box::new(e));
        self.telemetry
            .execution_clients_count
            .store(self.execution_clients.len() as u64, Ordering::Relaxed);
    }

    pub fn register_execution_client_boxed(&mut self, e: Box<dyn ExecutionClient>) {
        self.execution_clients.push(e);
        self.telemetry
            .execution_clients_count
            .store(self.execution_clients.len() as u64, Ordering::Relaxed);
    }
}
