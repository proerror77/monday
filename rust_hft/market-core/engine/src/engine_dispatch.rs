use crate::engine_decision::{book_view, DecisionClock, Trigger};
use crate::{Engine, EngineTickResult, PendingStrategyInput};
use hft_core::{monotonic_micros, now_micros, HftError, LatencyStage, VenueSymbol};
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
            if !matches!(strategy.venue_scope(), ports::VenueScope::Single)
                || !self.strategy_venue_by_idx[strategy_idx]
                    .zip(Trigger::Market(event).venue())
                    .is_some_and(|(expected, actual)| expected != actual)
            {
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
            let trigger = match &pending.input {
                PendingStrategyInput::Market(event) => Trigger::Market(event),
                PendingStrategyInput::Clock(timestamp) => Trigger::Clock(*timestamp),
            };
            let event = match trigger {
                Trigger::Market(event) => Some(event),
                Trigger::Clock(_) => None,
            };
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

            let strategy_start = now_micros();
            let l2_book = pending.book.as_ref().map(book_view);
            self.collect_proposals(
                trigger,
                DecisionClock::Live,
                l2_book,
                pending.canonical_book.as_ref().map(book_view),
            );

            // 記錄策略階段完成和延遲（單次讀取時鐘，複用於空路徑與風控前校驗）
            let after_strategy = now_micros();
            let strategy_latency = after_strategy.saturating_sub(strategy_start);
            self.latency_monitor
                .record_latency(LatencyStage::Strategy, strategy_latency);

            if self.intents_work_buf.is_empty() {
                if capture_boundary.is_receive_latency_cohort() {
                    let end_to_end_latency = after_strategy.saturating_sub(received_at);
                    self.latency_monitor
                        .record_latency(LatencyStage::EndToEnd, end_to_end_latency);
                }
                continue;
            }

            let reviewed =
                self.review_proposals(DecisionClock::Live, received_at, after_strategy, l2_book)?;
            let intents_total_before_risk = reviewed.before_risk;
            let mut intents_to_send = reviewed.intents;
            let (risk_completed_mono_us, after_risk_wall_us) = if reviewed.risk_ran {
                let after_risk = now_micros();
                let completed_at = monotonic_micros();
                self.latency_monitor.record_latency(
                    LatencyStage::Risk,
                    after_risk.saturating_sub(after_strategy),
                );
                (Some(completed_at), after_risk)
            } else {
                (None, after_strategy)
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
            self.enforce_trading_mode(&mut intents_to_send);

            // 發送通過風控的意圖到执行队列
            let execution_start = after_risk_wall_us;
            let track_enqueued = !self.delivery_feedback_buf.is_empty();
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
                        self.stamp_source(trigger, &mut envelope, l2_book);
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
            self.notify_delivery(&enqueued_ids);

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
