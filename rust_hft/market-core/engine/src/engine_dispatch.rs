use crate::{Engine, EngineTickResult, PendingStrategyInput, TradingMode};
use hft_core::{monotonic_micros, now_micros, HftError, LatencyStage, OrderType, VenueSymbol};
#[cfg(test)]
use ports::AccountView;
use rustc_hash::FxHashSet;
use std::sync::atomic::Ordering;
use tracing::{debug, warn};

impl Engine {
    /// 處理市場事件給策略（測試用）：依賴策略的 venue_scope 與 runtime 的策略→場館映射
    #[cfg(test)]
    pub fn process_market_event_for_strategies(
        &mut self,
        event: &ports::MarketEvent,
        account: &AccountView,
    ) {
        for (strategy_idx, strategy) in self.strategies.iter_mut().enumerate() {
            let unknown_id = "unknown".to_string();
            let strategy_instance_id = self
                .strategy_instance_ids
                .get(strategy_idx)
                .unwrap_or(&unknown_id);

            // 事件範疇過濾（與 run_strategies_sync 保持一致）：
            let mut should_process = true;
            if matches!(strategy.venue_scope(), ports::VenueScope::Single) {
                // 取得事件來源場域
                let event_venue = match event {
                    ports::MarketEvent::Snapshot(snapshot) => snapshot.source_venue,
                    ports::MarketEvent::Update(update) => update.source_venue,
                    ports::MarketEvent::Quote(quote) => quote.source_venue,
                    ports::MarketEvent::Trade(trade) => trade.source_venue,
                    ports::MarketEvent::Bar(bar) => bar.source_venue,
                    ports::MarketEvent::Disconnect { source_venue, .. } => *source_venue,
                    _ => None,
                };
                if let Some(&expected_venue) = self.strategy_venue_mapping.get(strategy_instance_id)
                {
                    if let Some(ev_venue) = event_venue {
                        should_process = expected_venue == ev_venue;
                    }
                }
            }
            if should_process {
                let _ = strategy.on_market_event(event, account);
            }
        }
    }

    /// 運行策略決策 (同步版本，用於 tick())
    pub(crate) fn run_strategies_sync(
        &mut self,
        result: &mut EngineTickResult,
    ) -> Result<(), HftError> {
        // 處理所有待處理的市場事件（包括真實的 Bar 事件）
        let mut events_to_process = std::mem::take(&mut self.pending_market_events);

        for pending in &events_to_process {
            let (event, clock_timestamp) = match &pending.input {
                PendingStrategyInput::Market(event) => (Some(event), None),
                PendingStrategyInput::Clock(timestamp) => (None, Some(*timestamp)),
            };
            let exchange_timestamp = event
                .and_then(|event| self.extract_event_timestamp(event))
                .or(clock_timestamp);
            let received_at = pending.received_at;
            let capture_boundary = pending.capture_boundary;
            if event.is_some() {
                self.recent_market_event_timestamp =
                    Self::receive_latency_anchor(capture_boundary, received_at);
            }

            // 日誌降噪：逐事件改為 debug 級別
            let (event_kind, symbol) = match event {
                Some(ports::MarketEvent::Bar(bar)) => ("bar", bar.symbol.as_str()),
                Some(ports::MarketEvent::Trade(trade)) => ("trade", trade.symbol.as_str()),
                Some(ports::MarketEvent::Snapshot(snap)) => ("snapshot", snap.symbol.as_str()),
                Some(ports::MarketEvent::Quote(quote)) => ("quote", quote.symbol.as_str()),
                Some(ports::MarketEvent::Liquidation(liq)) => ("liquidation", liq.symbol.as_str()),
                None => ("clock", ""),
                _ => ("other", ""),
            };

            debug!(event_kind, symbol, "處理市場事件給策略");

            if let Some(market_event) = event {
                if self.feed_validity.should_suppress_dispatch(market_event) {
                    debug!(
                        event_kind,
                        symbol, "FeedValidityGate suppressed strategy dispatch for invalid feed"
                    );
                    continue;
                }
                if let Some(key) = Self::event_venue_symbol(market_event) {
                    let _ = self.feed_validity.take_requote_due(&key);
                }
            }

            // 復用策略意圖工作緩衝，避免熱路徑重分配
            let mut intents_work_buf = std::mem::take(&mut self.intents_work_buf);
            intents_work_buf.clear();
            let expected_capacity = self.strategies.len().saturating_mul(4);
            if intents_work_buf.capacity() < expected_capacity {
                intents_work_buf.reserve(expected_capacity - intents_work_buf.capacity());
            }

            // 收集所有策略的意圖，並自動填充 strategy_id
            let strategy_start = now_micros();

            let l2_book = pending
                .book
                .as_ref()
                .map(|(venue, book)| ports::L2BookView {
                    symbol: &book.symbol,
                    venue: *venue,
                    timestamp: book.timestamp,
                    sequence: book.sequence,
                    bid_prices: &book.bid_prices,
                    bid_quantities: &book.bid_quantities,
                    ask_prices: &book.ask_prices,
                    ask_quantities: &book.ask_quantities,
                    is_synthetic: book.is_synthetic,
                });
            let canonical_l2_book =
                pending
                    .canonical_book
                    .as_ref()
                    .map(|(venue, book)| ports::L2BookView {
                        symbol: &book.symbol,
                        venue: *venue,
                        timestamp: book.timestamp,
                        sequence: book.sequence,
                        bid_prices: &book.bid_prices,
                        bid_quantities: &book.bid_quantities,
                        ask_prices: &book.ask_prices,
                        ask_quantities: &book.ask_quantities,
                        is_synthetic: book.is_synthetic,
                    });
            // 使用預索引的 O(1) 策略路由陣列，避免熱路徑逐事件 HashMap 查找
            let strategy_account_mapping = &self.strategy_account_mapping;
            let strategy_venue_by_idx = &self.strategy_venue_by_idx;
            let strategy_account_by_idx = &self.strategy_account_by_idx;
            let ledger: &dyn ports::LedgerReadView = &self.account_ledger;
            let account_view = ledger.account();
            let mut delivery_feedback = std::mem::take(&mut self.delivery_feedback_buf);
            delivery_feedback.clear();
            let mut strategy_cancels = std::mem::take(&mut self.strategy_cancels_buf);
            strategy_cancels.clear();

            for (strategy_idx, strategy) in self.strategies.iter_mut().enumerate() {
                // 跳過已禁用的策略
                if self.disabled_strategy_indices.contains(&strategy_idx) {
                    continue;
                }

                // 使用策略實例 ID（而非類型名稱）進行事件過濾
                let strategy_instance_id = self
                    .strategy_instance_ids
                    .get(strategy_idx)
                    .map(String::as_str)
                    .unwrap_or("unknown");

                // 事件範疇過濾（使用策略顯式語義）：單場策略僅處理綁定場域事件
                let mut should_process = true;
                if matches!(strategy.venue_scope(), ports::VenueScope::Single) && event.is_some() {
                    // 取得事件來源場域
                    let event_venue = match event {
                        Some(ports::MarketEvent::Snapshot(snapshot)) => snapshot.source_venue,
                        Some(ports::MarketEvent::Update(update)) => update.source_venue,
                        Some(ports::MarketEvent::Quote(quote)) => quote.source_venue,
                        Some(ports::MarketEvent::Trade(trade)) => trade.source_venue,
                        Some(ports::MarketEvent::Bar(bar)) => bar.source_venue,
                        Some(ports::MarketEvent::Disconnect { source_venue, .. }) => *source_venue,
                        _ => None,
                    };
                    let expected_venue = strategy_venue_by_idx
                        .get(strategy_idx)
                        .copied()
                        .flatten()
                        .or_else(|| {
                            self.strategy_venue_mapping
                                .get(strategy_instance_id)
                                .copied()
                        });
                    if let Some(expected_venue) = expected_venue {
                        if let Some(ev_venue) = event_venue {
                            should_process = expected_venue == ev_venue;
                        }
                    }
                }
                if !should_process {
                    let (event_kind, symbol, source) = match event {
                        Some(ports::MarketEvent::Bar(bar)) => {
                            ("bar", bar.symbol.as_str(), bar.source_venue)
                        }
                        Some(ports::MarketEvent::Trade(trade)) => {
                            ("trade", trade.symbol.as_str(), trade.source_venue)
                        }
                        Some(ports::MarketEvent::Snapshot(snap)) => {
                            ("snapshot", snap.symbol.as_str(), snap.source_venue)
                        }
                        Some(ports::MarketEvent::Quote(quote)) => {
                            ("quote", quote.symbol.as_str(), quote.source_venue)
                        }
                        _ => ("other", "", None),
                    };
                    debug!(
                        strategy = %strategy_instance_id,
                        event_kind,
                        symbol,
                        source_venue = ?source,
                        "策略跳過事件（venue 過濾）"
                    );
                    continue;
                }

                let mut intents = match (event, clock_timestamp) {
                    (Some(event), _) => {
                        let strategy_context = ports::StrategyContext {
                            account: account_view,
                            book: if strategy
                                .clock_interval_micros()
                                .is_some_and(|interval| interval > 0)
                            {
                                canonical_l2_book
                            } else {
                                l2_book
                            },
                            ledger: Some(ledger),
                        };
                        strategy.on_market_event_with_context(event, &strategy_context)
                    }
                    (None, Some(timestamp))
                        if strategy
                            .clock_interval_micros()
                            .filter(|interval| *interval > 0)
                            .is_some_and(|interval| timestamp.is_multiple_of(interval)) =>
                    {
                        strategy.on_clock_with_ledger(timestamp, ledger)
                    }
                    (None, None) => Vec::new(),
                    (None, Some(_)) => Vec::new(),
                };

                // 自動填充 strategy_id（如果是空字串）：使用策略實例 ID 而非索引
                for intent in &mut intents {
                    if intent.strategy_id.is_empty() {
                        let sid = self
                            .strategy_instance_ids
                            .get(strategy_idx)
                            .cloned()
                            .unwrap_or_else(|| format!("strategy_{}", strategy_idx));
                        intent.strategy_id = sid;
                    }
                }

                let emitted_at = if intents.is_empty() {
                    0
                } else {
                    monotonic_micros()
                };
                let wants_feedback = strategy.wants_delivery_feedback();
                let preindexed_account = strategy_account_by_idx
                    .get(strategy_idx)
                    .and_then(Option::as_ref);
                intents_work_buf.extend(intents.into_iter().map(|intent| {
                    let mut lifecycle = ports::OrderIntentLifecycle::default();
                    if let Some(deadline) = strategy.intent_semantic_deadline(&intent) {
                        lifecycle.valid_until = lifecycle.valid_until.min(deadline);
                    }
                    lifecycle.reduce_only = strategy.intent_is_reduce_only(&intent);
                    lifecycle.timing.intent_emitted_mono_us = Some(emitted_at);
                    let account_id = if intent.strategy_id == strategy_instance_id {
                        preindexed_account.cloned()
                    } else {
                        strategy_account_mapping
                            .get(&intent.strategy_id)
                            .cloned()
                            .or_else(|| {
                                intent.strategy_id.split_once(':').and_then(|(base, _)| {
                                    strategy_account_mapping.get(base).cloned()
                                })
                            })
                    };
                    let custom_client_order_id = strategy.intent_client_order_id(&intent);
                    let mut envelope = ports::OrderIntentEnvelope::new(intent, lifecycle);
                    if let Some(client_order_id) = custom_client_order_id {
                        envelope = envelope.with_client_order_id(client_order_id);
                    }
                    if let Some(account_id) = account_id {
                        envelope = envelope.with_account_id(account_id);
                    }
                    if wants_feedback
                        || (envelope.intent.asset_class == hft_core::AssetClass::PredictionMarket
                            && envelope.intent.product_type
                                == hft_core::ProductType::PredictionMarket)
                    {
                        delivery_feedback.push((
                            strategy_idx,
                            envelope.intent.clone(),
                            envelope.client_order_id.clone(),
                        ));
                    }
                    envelope
                }));

                let cancels = strategy.drain_cancel_requests();
                if !cancels.is_empty() {
                    strategy_cancels.push((strategy_idx, cancels));
                }
            }
            for (strategy_idx, cancels) in strategy_cancels.drain(..) {
                self.dispatch_strategy_cancel_requests(strategy_idx, cancels);
            }
            self.strategy_cancels_buf = strategy_cancels;

            // 記錄策略階段完成和延遲（單次讀取時鐘，複用於空路徑與風控前校驗）
            let after_strategy = now_micros();
            let strategy_latency = after_strategy.saturating_sub(strategy_start);
            self.latency_monitor
                .record_latency(LatencyStage::Strategy, strategy_latency);

            if intents_work_buf.is_empty() {
                self.intents_work_buf = intents_work_buf;
                delivery_feedback.clear();
                self.delivery_feedback_buf = delivery_feedback;
                if capture_boundary.is_receive_latency_cohort() {
                    let end_to_end_latency = after_strategy.saturating_sub(received_at);
                    self.latency_monitor
                        .record_latency(LatencyStage::EndToEnd, end_to_end_latency);
                }
                continue;
            }

            intents_work_buf
                .retain(|envelope| !self.feed_validity.should_suppress_intent(&envelope.intent));

            // Risk must see an executable reference price for every market intent. Arrival-cost
            // evidence also covers IOC orders without replacing their protection limit.
            if !intents_work_buf.is_empty() {
                let current_market = self.market_snapshots.load();
                for envelope in &mut intents_work_buf {
                    envelope.lifecycle.created_ts = received_at;
                    self.apply_intent_execution_limits(&mut envelope.lifecycle);
                    if envelope.lifecycle.max_slippage_bps.is_some() {
                        if envelope.intent.target_venue.is_none() {
                            Self::capture_arrival_price(&mut envelope.intent, l2_book);
                        }
                        envelope.price_reference =
                            current_market.execution_price_reference(&envelope.intent);
                    }
                }
                if intents_work_buf
                    .iter()
                    .any(|envelope| Self::requires_arrival_quote(&envelope.intent))
                {
                    let before_pricing = intents_work_buf.len();
                    let arrival_now = after_strategy;
                    intents_work_buf.retain_mut(|envelope| {
                        if !Self::requires_arrival_quote(&envelope.intent) {
                            return true;
                        }
                        let arrival_price = if envelope.intent.asset_class
                            == hft_core::AssetClass::PredictionMarket
                            && envelope.intent.product_type
                                == hft_core::ProductType::PredictionMarket
                            && envelope.intent.time_in_force == hft_core::TimeInForce::IOC
                            && l2_book.is_some_and(|book| book.symbol != &envelope.intent.symbol)
                        {
                            Self::capture_prediction_arrival_price(
                                &envelope.intent,
                                &current_market,
                                arrival_now,
                                self.config.intent_max_latency_us,
                            )
                        } else {
                            Self::capture_arrival_price(&mut envelope.intent, l2_book).or_else(
                                || {
                                    (envelope.intent.order_type == OrderType::Limit
                                        && envelope.intent.time_in_force
                                            == hft_core::TimeInForce::IOC
                                        && envelope.intent.target_venue.is_some())
                                    .then(|| {
                                        Self::capture_market_view_arrival_price(
                                            &envelope.intent,
                                            &current_market,
                                            arrival_now,
                                            self.config.intent_max_latency_us,
                                            envelope.lifecycle.max_slippage_bps.is_some(),
                                        )
                                    })
                                    .flatten()
                                },
                            )
                        };
                        envelope.lifecycle.arrival_price = arrival_price;
                        if matches!(envelope.intent.order_type, OrderType::Market) {
                            envelope.intent.price = arrival_price;
                        }
                        arrival_price.is_some()
                    });
                    let rejected = before_pricing.saturating_sub(intents_work_buf.len());
                    if rejected > 0 {
                        warn!(
                            rejected,
                            "market or IOC intents rejected because no current executable quote was available"
                        );
                    }
                }

                // 通過風控審核（如果有配置風控管理器）
                let pre_risk_now = after_strategy;
                intents_work_buf.retain(|envelope| {
                    let validation =
                        envelope
                            .validate_pre_risk(pre_risk_now, None)
                            .and_then(|()| {
                                if self.price_protection_for(&envelope.intent)
                                    == ports::ExecutionPriceProtection::CanonicalBook
                                {
                                    envelope.validate_slippage_reference(
                                        pre_risk_now,
                                        envelope.price_reference.as_ref(),
                                    )
                                } else {
                                    Ok(())
                                }
                            });
                    if let Err(reason) = validation {
                        warn!(?reason, "execution envelope rejected before risk review");
                        false
                    } else {
                        true
                    }
                });
            }
            let intents_total_before_risk = intents_work_buf.len();
            let (mut intents_to_send, risk_completed_mono_us, after_risk_wall_us) =
                if !intents_work_buf.is_empty() && self.risk_manager.is_some() {
                    let risk_start = after_strategy;
                    let reviewed = self.review_risk_envelopes(intents_work_buf)?;
                    let after_risk = now_micros();
                    let risk_latency = after_risk.saturating_sub(risk_start);
                    let completed_at = monotonic_micros();
                    self.latency_monitor
                        .record_latency(LatencyStage::Risk, risk_latency);
                    (reviewed, Some(completed_at), after_risk)
                } else {
                    (intents_work_buf, None, after_strategy) // 無意圖或無風控時零開銷直通
                };

            let orders_count = intents_to_send.len() as u32;
            result.orders_generated += orders_count;

            // 日誌降噪：只有在有訂單時才記錄
            if orders_count > 0 {
                debug!(
                    "策略生成 {} 個訂單意圖，風控通過 {} 個",
                    intents_total_before_risk,
                    intents_to_send.len()
                );
            }
            match self.stats.trading_mode {
                TradingMode::Paused => {
                    let before = intents_to_send.len();
                    let account = self.account_ledger.account_view();
                    intents_to_send.retain(|envelope| {
                        envelope.lifecycle.reduce_only
                            && Self::is_valid_reduce_only_close(&envelope.intent, account)
                    });
                    let blocked = before.saturating_sub(intents_to_send.len());
                    if blocked > 0 {
                        warn!(
                            mode = ?self.stats.trading_mode,
                            blocked,
                            retained_reduce_only = intents_to_send.len(),
                            "暂停交易模式禁止开仓意图，仅放行已验证 reduce_only 平仓意图"
                        );
                    }
                }
                TradingMode::Emergency => {
                    if !intents_to_send.is_empty() {
                        warn!(
                            mode = ?self.stats.trading_mode,
                            blocked = intents_to_send.len(),
                            "交易模式禁止提交新策略意圖"
                        );
                    }
                    intents_to_send.clear();
                }
                TradingMode::Normal | TradingMode::Degraded => {}
            }

            // 發送通過風控的意圖到执行队列
            let execution_start = after_risk_wall_us;
            let track_enqueued = !delivery_feedback.is_empty();
            let mut enqueued_ids = FxHashSet::default();
            if !intents_to_send.is_empty() {
                let latest_book_seq = l2_book.and_then(|book| {
                    self.aggregation_engine
                        .orderbooks
                        .get(&VenueSymbol::new(book.venue, book.symbol.clone()))
                        .map(|snapshot| snapshot.sequence)
                });
                // A risk implementation may tighten limits. Preserve that restriction when
                // reapplying the signed runtime ceiling; the hot path must not overwrite it.
                for envelope in &mut intents_to_send {
                    self.apply_intent_execution_limits(&mut envelope.lifecycle);
                }
                if self.execution_queues.is_some() {
                    let mut dropped = 0usize;
                    let enqueue_now = after_risk_wall_us;
                    for mut envelope in intents_to_send.drain(..) {
                        envelope.lifecycle.source_feature_ts = exchange_timestamp;
                        envelope.lifecycle.source_book_seq =
                            l2_book.map(|book| book.sequence).or(match event {
                                Some(ports::MarketEvent::Snapshot(snapshot)) => {
                                    Some(snapshot.sequence)
                                }
                                Some(ports::MarketEvent::Update(update)) => Some(update.sequence),
                                Some(ports::MarketEvent::Quote(quote)) => Some(quote.sequence),
                                _ => None,
                            });
                        envelope.source_book_identity = l2_book
                            .map(|book| VenueSymbol::new(book.venue, book.symbol.clone()))
                            .or_else(|| match event {
                                Some(ports::MarketEvent::Snapshot(book)) => book
                                    .source_venue
                                    .map(|venue| VenueSymbol::new(venue, book.symbol.clone())),
                                Some(ports::MarketEvent::Update(book)) => book
                                    .source_venue
                                    .map(|venue| VenueSymbol::new(venue, book.symbol.clone())),
                                Some(ports::MarketEvent::Quote(book)) => book
                                    .source_venue
                                    .map(|venue| VenueSymbol::new(venue, book.symbol.clone())),
                                _ => None,
                            });
                        envelope.lifecycle.timing.risk_completed_mono_us = risk_completed_mono_us;
                        envelope.lifecycle.timing.source_market_receive_wall_us = capture_boundary
                            .is_receive_latency_cohort()
                            .then_some(received_at);
                        envelope.lifecycle.timing.source_market_capture_boundary = capture_boundary;
                        let client_order_id = if track_enqueued {
                            Some(envelope.client_order_id.clone())
                        } else {
                            None
                        };
                        if let Err(error) =
                            self.enqueue_reserved_intent(envelope, enqueue_now, latest_book_seq)
                        {
                            warn!(%error, "reviewed intent rejected before execution queue admission");
                            dropped += 1;
                        } else if let Some(cid) = client_order_id {
                            enqueued_ids.insert(cid);
                        }
                    }
                    if dropped > 0 {
                        warn!("{}个意图因队列满载被丢弃", dropped);
                        // P3: 更新引擎統計與指標
                        self.stats.intents_dropped =
                            self.stats.intents_dropped.saturating_add(dropped as u64);
                        self.telemetry
                            .counters
                            .intents_dropped
                            .fetch_add(dropped as u64, Ordering::Relaxed);
                    }
                } else {
                    intents_to_send.clear();
                }
            }
            // Every captured proposal has one actual outcome across pricing,
            // lifecycle, shared Risk, trading mode and queue admission. Only a
            // successful queue send is submission; all other paths are known
            // not submitted. No retry runs inside this notification.
            let ledger: &dyn ports::LedgerReadView = &self.account_ledger;
            for (strategy_index, intent, client_order_id) in delivery_feedback.drain(..) {
                let outcome = if enqueued_ids.contains(&client_order_id) {
                    ports::IntentSubmissionResult::Enqueued {
                        client_order_id: &client_order_id,
                    }
                } else {
                    ports::IntentSubmissionResult::NotSubmitted
                };
                self.strategies[strategy_index]
                    .observe_intent_submission_with_ledger(&intent, outcome, ledger);
            }
            self.delivery_feedback_buf = delivery_feedback;

            // 將複用緩衝歸還給引擎，保留已擴容容量
            self.intents_work_buf = intents_to_send;

            // 記錄執行階段與端到端延遲到統一監控器（單次時鐘讀取）
            let after_exec = now_micros();
            let execution_latency = after_exec.saturating_sub(execution_start);
            self.latency_monitor
                .record_latency(LatencyStage::Execution, execution_latency);

            if capture_boundary.is_receive_latency_cohort() {
                let end_to_end_latency = after_exec.saturating_sub(received_at);
                self.latency_monitor
                    .record_latency(LatencyStage::EndToEnd, end_to_end_latency);
            }
        }

        events_to_process.clear();
        self.pending_market_events = events_to_process;

        Ok(())
    }
}
