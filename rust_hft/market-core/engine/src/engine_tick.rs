use crate::dataflow::EventConsumer;
use crate::engine_markouts::{capture_markout_book_sample, MarkoutCaptureInputs};
use crate::engine_order_lifecycle::{
    observe_aggregated_feed_event, AggregatedEventObservation, FeedCancelRequest,
};
use crate::{Engine, EngineTickResult, PendingMarketEvent, PendingStrategyInput, TradingMode};
use hft_core::{now_micros, HftError, HftResult, LatencyStage, Symbol};
use ports::ExecutionEvent;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tracing::{debug, error, info, trace, warn};

impl Engine {
    /// 單次事件循環
    pub fn tick(&mut self) -> Result<EngineTickResult, HftError> {
        self.stats.cycle_count += 1;
        self.telemetry
            .counters
            .cycle_count
            .fetch_add(1, Ordering::Relaxed);
        let mut result = EngineTickResult::default();

        // 只在前 100 個循環和有事件時記錄
        if self.stats.cycle_count <= 100 || self.stats.cycle_count.is_multiple_of(1000) {
            debug!("引擎 tick #{}", self.stats.cycle_count);
        }

        // 階段 1: 消費市場事件
        let mut total_events = 0;
        let mut should_flip = false;
        let mut pending_feed_cancels: Vec<FeedCancelRequest> = Vec::new();

        for (idx, consumer) in self.event_consumers.iter_mut().enumerate() {
            let mut consumer_events = 0;
            let remaining = self
                .config
                .max_events_per_cycle
                .saturating_sub(total_events);
            self.aggregation_engine
                .set_trade_bar_mode(consumer.trade_stream_mode());
            let consumer_should_flip = consumer.consume_events_up_to(remaining, |event| {
                consumer_events += 1;
                total_events += 1;
                result.events_processed += 1;

                let capture_boundary = event.tracker.capture_boundary;
                if capture_boundary.is_receive_latency_cohort() {
                    let ingestion_latency = now_micros().saturating_sub(event.tracker.origin_time);
                    self.latency_monitor
                        .record_latency(LatencyStage::Ingestion, ingestion_latency);
                }

                // 記錄聚合階段開始（零拷貝：直接使用隊列彈出的事件所有權）
                let mut tracked_event = event;
                tracked_event.record_stage(hft_core::latency::LatencyStage::Aggregation);
                let received_at = tracked_event.tracker.origin_time;
                self.recent_market_event_timestamp =
                    Self::receive_latency_anchor(capture_boundary, received_at);

                // 日誌降噪：逐事件日誌改為 debug 級別
                let (event_kind, symbol) = match &tracked_event.event {
                    ports::MarketEvent::Bar(bar) => ("bar", bar.symbol.as_str()),
                    ports::MarketEvent::Trade(trade) => ("trade", trade.symbol.as_str()),
                    ports::MarketEvent::Snapshot(snap) => ("snapshot", snap.symbol.as_str()),
                    ports::MarketEvent::Quote(quote) => ("quote", quote.symbol.as_str()),
                    ports::MarketEvent::Liquidation(liq) => ("liquidation", liq.symbol.as_str()),
                    _ => ("other", ""),
                };

                debug!(
                    cycle = self.stats.cycle_count,
                    seq = total_events,
                    consumer = idx,
                    event_kind,
                    symbol,
                    "引擎 tick 處理事件"
                );

                // 若為 Trade 事件，廣播一份給外部訂閱方（最佳努力）
                if let ports::MarketEvent::Trade(t) = &tracked_event.event {
                    if self.broadcasters.market_trade_tx.receiver_count() > 0 {
                        let _ = self.broadcasters.market_trade_tx.send(t.clone());
                    }
                }
                // 廣播原始市場事件（含 Snapshot/Update/Trade/Bar），供外部導出或監控
                if self.broadcasters.market_event_tx.receiver_count() > 0 {
                    #[allow(unused_must_use)]
                    {
                        let _ = self
                            .broadcasters
                            .market_event_tx
                            .send(tracked_event.event.clone());
                    }
                }

                // 處理事件 -> 聚合引擎
                let aggregation_start = now_micros();
                let raw_key = Self::event_venue_symbol(&tracked_event.event);
                let raw_ts_us = tracked_event.event.ordering_timestamp_us();
                let crossed_quote_key = match &tracked_event.event {
                    ports::MarketEvent::Quote(quote) if quote.bid.price >= quote.ask.price => quote
                        .source_venue
                        .map(|venue| hft_core::VenueSymbol::new(venue, quote.symbol.clone())),
                    _ => None,
                };
                let mut aggregation_events = std::mem::take(&mut self.aggregation_events_buf);
                aggregation_events.clear();
                match self
                    .aggregation_engine
                    .handle_event_into(tracked_event.event, &mut aggregation_events)
                {
                    Ok(()) => {
                        let event_count = aggregation_events.len();
                        if event_count > 0 {
                            debug!("聚合引擎生成 {} 個事件", event_count);
                        }

                        for event in aggregation_events.drain(..) {
                            if crossed_quote_key.is_none()
                                && matches!(
                                    &event,
                                    ports::MarketEvent::Disconnect {
                                        source_venue: None,
                                        ..
                                    }
                                )
                            {
                                self.stats.data_integrity_gaps =
                                    self.stats.data_integrity_gaps.saturating_add(1);
                                self.telemetry
                                    .counters
                                    .data_integrity_gaps
                                    .fetch_add(1, Ordering::Relaxed);
                            }
                            let canonical_l2 = matches!(
                                &event,
                                ports::MarketEvent::Snapshot(_) | ports::MarketEvent::Update(_)
                            );
                            let key = Self::event_venue_symbol(&event);
                            let book = key.as_ref().and_then(|key| {
                                self.aggregation_engine
                                    .orderbooks
                                    .get(key)
                                    .cloned()
                                    .map(|snapshot| (key.venue, snapshot))
                            });
                            let book_is_crossed =
                                book.as_ref().is_some_and(|(_, snap)| snap.is_crossed())
                                    || key.as_ref().is_some_and(|k| {
                                        self.aggregation_engine.is_canonical_book_crossed(k)
                                    });
                            if let Some(risk_ts_us) = observe_aggregated_feed_event(
                                &mut self.feed_validity,
                                AggregatedEventObservation {
                                    event: &event,
                                    key: key.as_ref(),
                                    crossed_quote_key: crossed_quote_key.as_ref(),
                                    recv_us: aggregation_start,
                                    book_is_crossed,
                                },
                                &self.telemetry.counters,
                                &mut pending_feed_cancels,
                            ) {
                                if let (Some(risk_manager), Some(sym)) =
                                    (self.risk_manager.as_mut(), Self::event_symbol(&event))
                                {
                                    risk_manager.update_market_data_timestamp(sym, risk_ts_us);
                                }
                            }
                            let canonical_book =
                                if canonical_l2 && self.strategy_clock_quantum_us.is_some() {
                                    key.as_ref().and_then(|key| {
                                        self.aggregation_engine
                                            .canonical_top_n(key)
                                            .map(|snapshot| (key.venue, snapshot))
                                    })
                                } else {
                                    None
                                };
                            let markout_sample = capture_markout_book_sample(
                                &mut self.markout_tracker,
                                MarkoutCaptureInputs {
                                    aggregation: &self.aggregation_engine,
                                    feed_validity: &self.feed_validity,
                                    ledger: &self.account_ledger,
                                    raw_key: raw_key.as_ref(),
                                    raw_ts_us,
                                },
                                &event,
                                key.as_ref(),
                            );
                            self.pending_market_events.push(PendingMarketEvent {
                                input: PendingStrategyInput::Market(event),
                                received_at,
                                capture_boundary,
                                book,
                                canonical_book,
                                markout_sample,
                            });
                        }
                        self.aggregation_events_buf = aggregation_events;

                        // 記錄聚合階段延遲到統一監控器
                        let aggregation_latency = now_micros().saturating_sub(aggregation_start);
                        self.latency_monitor
                            .record_latency(LatencyStage::Aggregation, aggregation_latency);

                        // 如果此輸入有新事件產生，觸發快照發佈
                        event_count > 0
                    }
                    Err(e) => {
                        self.aggregation_events_buf = aggregation_events;
                        warn!("聚合引擎處理事件失敗: {}", e);
                        false
                    }
                }
            });

            // 日誌降噪：批量統計改為 debug，只有當有事件時才記錄
            if consumer_events > 0 {
                debug!("消費者 {} 處理了 {} 個事件", idx, consumer_events);
            }

            should_flip = should_flip || consumer_should_flip;

            // 批處理限制
            if total_events >= self.config.max_events_per_cycle {
                break;
            }
        }
        if self.event_consumers.len() > 1 {
            self.event_consumers.rotate_left(1);
        }

        for req in pending_feed_cancels {
            let _ =
                self.cancel_open_orders_for_feed_fault(req.venue, req.symbol.as_ref(), req.reason);
        }

        result.events_total = total_events;
        let tick_now = now_micros();
        self.evaluate_feed_silence(tick_now);
        self.sync_feed_validity_telemetry();
        self.check_pending_fill_timeouts(tick_now);
        if tick_now.saturating_sub(self.last_stale_cleanup_us)
            >= self.config.feed_validity.cleanup_interval_us
        {
            self.aggregation_engine.cleanup_stale_data(tick_now);
            self.prune_ledger_terminal_orders(tick_now);
            self.last_stale_cleanup_us = tick_now;
        }
        if self.event_consumers.iter().all(EventConsumer::is_empty) {
            self.queue_due_strategy_clock(tick_now);
        }

        // 階段 2: 處理執行事件 (來自执行队列) - 非阻塞批量接收
        let exec_processed = self.drain_execution_reports()?;
        result.execution_events_processed = exec_processed;
        self.advance_markouts_from_pending_events(exec_processed);

        // 階段 3: 檢查是否需要發佈快照
        if should_flip
            || self.aggregation_engine.should_publish_snapshot()
            || result.execution_events_processed > 0
        {
            self.publish_market_snapshot(&mut result)?;
            self.publish_account_snapshot(&mut result)?;
        }

        // 階段 4: 策略決策 (基於最新快照)
        if !self.pending_market_events.is_empty() {
            // Note: run_strategies simplified to sync for tick() compatibility
            self.run_strategies_sync(&mut result)?;
            self.notify_strategies_packet_end(tick_now);
        }

        // 🔥 降低日誌等級：只在每 100 個 tick 或有大量活動時記錄（避免洪流）
        let should_log = self.stats.cycle_count.is_multiple_of(100)
            || total_events > 100
            || result.orders_generated > 10;

        if should_log && (total_events > 0 || exec_processed > 0 || result.orders_generated > 0) {
            debug!(
                "Tick #{}: {} market events, {} exec events, {} orders, snapshot: {}",
                self.stats.cycle_count,
                total_events,
                exec_processed,
                result.orders_generated,
                result.snapshot_published
            );
        } else if total_events > 0 || exec_processed > 0 || result.orders_generated > 0 {
            // 其他活動 tick 使用 debug! 級別
            trace!(
                "Tick #{}: {} market events, {} exec events, {} orders, snapshot: {}",
                self.stats.cycle_count,
                total_events,
                exec_processed,
                result.orders_generated,
                result.snapshot_published
            );
        }

        if self.stats.cycle_count.is_multiple_of(10) || total_events > 0 || exec_processed > 0 {
            self.telemetry
                .set_queue_utilization(self.current_max_queue_utilization());
            self.telemetry.note_activity(tick_now);
        }

        // 定期觸發延遲監控報告（每 100 個 tick 或有活動時）
        if self.stats.cycle_count.is_multiple_of(100) || total_events > 0 || exec_processed > 0 {
            self.latency_monitor.report_if_due();
        }

        result.more_work_pending = total_events >= self.config.max_events_per_cycle
            || self.event_consumers.iter().any(|c| !c.is_empty())
            || self
                .execution_queues
                .as_ref()
                .is_some_and(crate::execution_queues::EngineQueues::has_pending_events);

        Ok(result)
    }

    /// Apply one bounded batch through the canonical owners without running strategies.
    /// Startup bootstrap uses this same path for connection/synchronization markers.
    pub(crate) fn drain_execution_reports(&mut self) -> HftResult<u32> {
        let limit = self
            .execution_queues
            .as_ref()
            .map_or(0, |queues| queues.report_batch_size());
        self.drain_execution_reports_up_to(limit)
    }

    /// After the worker pause ACK, apply the already-published FIFO prefix before readback.
    /// The Engine guard keeps the consumer exclusive; new producer appends cannot extend work.
    pub(crate) fn drain_pause_readback_prefix(&mut self) -> HftResult<u32> {
        let limit = self
            .execution_queues
            .as_ref()
            .map_or(0, |queues| queues.pending_report_count());
        self.drain_execution_reports_up_to(limit)
    }

    pub(crate) fn drain_execution_reports_up_to(&mut self, limit: usize) -> HftResult<u32> {
        let mut processed = 0u32;
        let mut events = std::mem::take(&mut self.execution_events_buf);
        events.clear();
        if let Some(queues) = &mut self.execution_queues {
            queues.receive_reports_into(&mut events, limit);
        }
        let mut first_error = None;
        for report in &events {
            if let Err(error) = self.handle_execution_report(&report.event, report.origin) {
                self.latch_reconciliation_halt();
                first_error.get_or_insert(error);
                // Later reports may contain already-admitted fills. Apply the entire
                // bounded batch while intake stays closed, retaining the original error.
                continue;
            }
            processed += 1;
            self.stats.execution_events_processed += 1;
            self.telemetry
                .counters
                .execution_events_processed
                .fetch_add(1, Ordering::Relaxed);
        }
        // A marker may precede a failing report in the same batch. Confirm only once
        // every report has been applied, reusing the batch without another allocation.
        if first_error.is_none() && !self.reconciliation_halt {
            for report in &events {
                if let ExecutionEvent::ExecutionStreamSynchronized { stream_id, .. } = &report.event
                {
                    if let Some(queues) = &self.execution_queues {
                        queues.acknowledge_applied_execution_stream(*stream_id);
                    }
                }
            }
        }
        events.clear();
        self.execution_events_buf = events;
        // tick() returns early on an error. Publish successfully applied accounting now
        // so independent reconciliation cannot read a snapshot from before this batch.
        if processed > 0 {
            self.sync_account_snapshot_if_dirty();
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(processed),
        }
    }

    // 注意：执行客户端连接和流准备现在由 ExecutionWorker 处理

    /// 發佈市場快照（增量版本）
    pub(crate) fn publish_market_snapshot(
        &mut self,
        result: &mut EngineTickResult,
    ) -> Result<(), HftError> {
        // 检查是否需要发布快照
        if !self.aggregation_engine.should_publish_snapshot() {
            return Ok(()); // 没有变化，跳过发布
        }

        // The ledger is symbol-keyed for mark-to-market. Refuse to choose one venue's price
        // when the same symbol is simultaneously present on multiple venues; updating the ledger
        // in that state would silently mix Spot and USD-M mark-to-market values.
        let mut mark_prices = std::mem::take(&mut self.mark_prices_buf);
        mark_prices.clear();
        let should_mark_ledger =
            self.ledger_configured || !self.account_ledger.positions().is_empty();
        if should_mark_ledger {
            if let Err(error) = self.aggregation_engine.collect_changed_mark_prices_into(
                self.mark_prices_full_sync_needed,
                &mut mark_prices,
            ) {
                mark_prices.clear();
                self.mark_prices_buf = mark_prices;
                self.stats.snapshot_publish_failed =
                    self.stats.snapshot_publish_failed.saturating_add(1);
                self.telemetry
                    .counters
                    .snapshot_publish_failed
                    .fetch_add(1, Ordering::Relaxed);
                self.set_trading_mode(TradingMode::Paused);
                return Err(error);
            }
        }

        let (next_view, view_timestamp) = self.prepare_next_market_view();
        if should_mark_ledger {
            if mark_prices.is_empty() {
                self.mark_prices_full_sync_needed = false;
            } else if let Err(error) = self
                .account_ledger
                .apply_mark_prices_slice(&mark_prices, view_timestamp)
            {
                self.mark_prices_full_sync_needed = true;
                warn!(%error, "account ledger rejected mark-to-market price update");
            } else {
                self.mark_prices_full_sync_needed = false;
            }
        }
        mark_prices.clear();
        self.mark_prices_buf = mark_prices;

        // 發佈快照（雙緩衝回收上一次 MarketView，零 FxHashMap 克隆）
        self.commit_market_view(next_view);
        result.snapshot_published = true;
        result.snapshot_sequence += 1;
        self.telemetry
            .counters
            .snapshot_flips
            .fetch_add(1, Ordering::Relaxed);
        self.telemetry
            .counters
            .snapshot_version
            .store(self.aggregation_engine.snapshot_version, Ordering::Relaxed);

        // 标记快照已发布，清除变更标记
        self.aggregation_engine.mark_snapshot_published();

        debug!(
            "發佈增量市場快照 #{} (版本 {})",
            result.snapshot_sequence, self.aggregation_engine.snapshot_version
        );
        Ok(())
    }

    /// Prepares the next immutable `MarketView` by reusing `standby_market_view` in place
    /// whenever no external reader holds it and its version lags `snapshot_version` by 2.
    pub(crate) fn prepare_next_market_view(
        &mut self,
    ) -> (Arc<crate::aggregation::MarketView>, hft_core::Timestamp) {
        let target_version = self.aggregation_engine.snapshot_version;
        let expected_standby = target_version.checked_sub(2);
        let next_view = match self.standby_market_view.take() {
            Some(mut standby)
                if expected_standby.is_some()
                    && self.standby_market_view_version == expected_standby =>
            {
                if let Some(view) = Arc::get_mut(&mut standby) {
                    self.aggregation_engine
                        .sync_market_view_into(view, &self.last_published_orderbook_keys);
                    standby
                } else {
                    Arc::new(self.aggregation_engine.build_market_view())
                }
            }
            _ => Arc::new(self.aggregation_engine.build_market_view()),
        };
        let ts = next_view.timestamp;
        (next_view, ts)
    }

    /// Publishes `next_view` atomically and retains the displaced view as the next ping-pong standby.
    pub(crate) fn commit_market_view(&mut self, next_view: Arc<crate::aggregation::MarketView>) {
        let target_version = self.aggregation_engine.snapshot_version;
        self.aggregation_engine
            .copy_changed_orderbook_keys_into(&mut self.last_published_orderbook_keys);
        let prev_published = self.market_snapshots.swap(next_view);
        if let Some(expected_prev) = target_version.checked_sub(1) {
            if prev_published.version == expected_prev {
                self.standby_market_view_version = Some(prev_published.version);
                self.standby_market_view = Some(prev_published);
                return;
            }
        }
        self.standby_market_view = None;
        self.standby_market_view_version = None;
    }

    /// 發佈帳戶與帳本快照（僅在 dirty 時更新）
    pub(crate) fn publish_account_snapshot(
        &mut self,
        result: &mut EngineTickResult,
    ) -> Result<(), HftError> {
        self.sync_account_snapshot_if_dirty();
        debug!("發佈帳戶快照 #{}", result.snapshot_sequence);
        Ok(())
    }

    /// 主循環
    pub async fn run(&mut self) -> Result<(), HftError> {
        info!("引擎開始運行");
        self.stats.is_running = true;
        self.telemetry.set_running(true);

        // 採用事件驅動 + 輕量退避：
        // - 正常情況完全事件驅動（Notify 喚醒）
        // - 若上游未傳遞 Notify（某些適配器路徑），小幅超時作為保險
        let mut backoff_us: u64 = 50; // 初始 50us
        let max_backoff_us: u64 = 10_000; // 最大 10ms（極低負載時）

        while self.stats.is_running {
            // 等待事件或超時計時（保證 liveness）
            tokio::select! {
                _ = self.wakeup_notify.notified() => {
                    backoff_us = 50; // 收到事件，重置退避
                }
                _ = tokio::time::sleep(std::time::Duration::from_micros(backoff_us)) => {
                    // 無通知，維持/增加退避
                    backoff_us = (backoff_us.saturating_mul(2)).min(max_backoff_us);
                }
            }

            // 被喚醒/超時後，緊湊處理直到隊列清空
            loop {
                match self.tick() {
                    Ok(tick_result) => {
                        // 無活動則退出內層循環，回到等待狀態
                        if tick_result.events_total == 0
                            && tick_result.execution_events_processed == 0
                        {
                            break;
                        }
                    }
                    Err(e) => {
                        error!("引擎循環錯誤: {}", e);
                        // 輕微等待避免刷屏後返回等待狀態
                        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                        break;
                    }
                }
            }
        }

        info!("引擎停止運行");
        Ok(())
    }

    /// 停止引擎
    pub fn stop(&mut self) {
        info!("正在停止引擎");
        self.stats.is_running = false;
        self.telemetry.set_running(false);
        // 確保喚醒 run() / spin-wait 內的等待者，讓其能夠立即退出
        self.wakeup_flag.store(true, Ordering::Release);
        self.wakeup_notify.notify_waiters();
    }

    pub(crate) fn event_symbol(event: &ports::MarketEvent) -> Option<&Symbol> {
        match event {
            ports::MarketEvent::Snapshot(snapshot) => Some(&snapshot.symbol),
            ports::MarketEvent::Update(update) => Some(&update.symbol),
            ports::MarketEvent::Quote(quote) => Some(&quote.symbol),
            ports::MarketEvent::Trade(trade) => Some(&trade.symbol),
            ports::MarketEvent::Bar(bar) => Some(&bar.symbol),
            ports::MarketEvent::Liquidation(_)
            | ports::MarketEvent::Arbitrage(_)
            | ports::MarketEvent::Disconnect { .. } => None,
        }
    }

    pub(crate) fn event_venue_symbol(event: &ports::MarketEvent) -> Option<hft_core::VenueSymbol> {
        match event {
            ports::MarketEvent::Snapshot(snapshot) => snapshot
                .source_venue
                .map(|venue| hft_core::VenueSymbol::new(venue, snapshot.symbol.clone())),
            ports::MarketEvent::Update(update) => update
                .source_venue
                .map(|venue| hft_core::VenueSymbol::new(venue, update.symbol.clone())),
            ports::MarketEvent::Quote(quote) => quote
                .source_venue
                .map(|venue| hft_core::VenueSymbol::new(venue, quote.symbol.clone())),
            ports::MarketEvent::Trade(trade) => trade
                .source_venue
                .map(|venue| hft_core::VenueSymbol::new(venue, trade.symbol.clone())),
            ports::MarketEvent::Bar(bar) => bar
                .source_venue
                .map(|venue| hft_core::VenueSymbol::new(venue, bar.symbol.clone())),
            ports::MarketEvent::Liquidation(_)
            | ports::MarketEvent::Arbitrage(_)
            | ports::MarketEvent::Disconnect { .. } => None,
        }
    }
}
