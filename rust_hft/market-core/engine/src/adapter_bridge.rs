//! Adapter 橋接層
//!
//! 將 MarketStream 適配器連接到 Engine 的 SPSC ring buffer，
//! 實現有界匯流與背壓控制

use crate::dataflow::{EventConsumer, EventIngester, IngestionConfig};
use crate::telemetry::EngineTelemetry;
use futures::StreamExt;
use hft_core::{HftError, InstrumentSpec, Symbol};
use ports::{MarketSinkError, MarketStream, TrackedMarketEvent, TrackedMarketEventSink};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::Notify;
use tracing::{debug, info, trace, warn};

/// Direct SPSC sink handed to adapters with `supports_direct_ingestion() == true`.
/// Eliminates the intermediate `mpsc` + `async_stream` + relay-task hop.
struct DirectEventSink {
    ingester: EventIngester,
    shutdown_flag: Arc<AtomicBool>,
    shutdown_notify: Arc<Notify>,
}

impl DirectEventSink {
    fn new(
        ingester: EventIngester,
        shutdown_flag: Arc<AtomicBool>,
        shutdown_notify: Arc<Notify>,
    ) -> Self {
        Self {
            ingester,
            shutdown_flag,
            shutdown_notify,
        }
    }
}

impl TrackedMarketEventSink for DirectEventSink {
    fn try_push(&mut self, event: TrackedMarketEvent) -> Result<(), MarketSinkError> {
        if self.is_closed() {
            return Err(MarketSinkError::Closed);
        }
        self.ingester.try_ingest_tracked_lossless(event)
    }

    fn push_lossless<'a>(
        &'a mut self,
        event: TrackedMarketEvent,
    ) -> Pin<Box<dyn Future<Output = Result<(), MarketSinkError>> + Send + 'a>> {
        Box::pin(self.ingester.ingest_tracked_lossless_until(
            event,
            &self.shutdown_flag,
            &self.shutdown_notify,
        ))
    }

    fn is_closed(&self) -> bool {
        self.shutdown_flag.load(Ordering::Acquire) || self.ingester.is_consumer_dropped()
    }

    fn closed(&self) -> Pin<Box<dyn Future<Output = ()> + Send + 'static>> {
        let shutdown_flag = Arc::clone(&self.shutdown_flag);
        let shutdown_notify = Arc::clone(&self.shutdown_notify);
        Box::pin(async move {
            if shutdown_flag.load(Ordering::Acquire) {
                return;
            }
            let notified = shutdown_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if shutdown_flag.load(Ordering::Acquire) {
                return;
            }
            notified.await;
        })
    }
}

/// Adapter 橋接器配置
#[derive(Debug, Clone)]
pub struct AdapterBridgeConfig {
    pub ingestion: IngestionConfig,
    pub max_concurrent_adapters: usize,
}

impl Default for AdapterBridgeConfig {
    fn default() -> Self {
        Self {
            ingestion: IngestionConfig::default(),
            max_concurrent_adapters: 8,
        }
    }
}

/// Adapter 橋接器
/// 負責將多個 MarketStream 橋接到 Engine 的事件消費管道
pub struct AdapterBridge {
    config: AdapterBridgeConfig,
    shutdown_flag: Arc<AtomicBool>,
    shutdown_notify: Arc<Notify>,
    is_running: bool,
    /// 可選：引擎喚醒通知器，用於入隊後立即喚醒引擎
    engine_notify: Option<Arc<Notify>>,
    wakeup_flag: Option<Arc<AtomicBool>>,
    telemetry: Option<Arc<EngineTelemetry>>,
}

impl AdapterBridge {
    pub fn new(config: AdapterBridgeConfig) -> Self {
        Self {
            config,
            shutdown_flag: Arc::new(AtomicBool::new(false)),
            shutdown_notify: Arc::new(Notify::new()),
            is_running: false,
            engine_notify: None,
            wakeup_flag: None,
            telemetry: None,
        }
    }

    /// 設置引擎喚醒通知器，使攝取成功入隊時能立即喚醒引擎
    pub fn set_engine_notify(&mut self, notify: Arc<Notify>) {
        self.engine_notify = Some(notify);
    }

    /// Attaches the lock-free wakeup flag forwarded to every spawned `EventIngester`.
    pub fn set_wakeup_flag(&mut self, flag: Arc<AtomicBool>) {
        self.wakeup_flag = Some(flag);
    }

    /// Attach lock-free engine telemetry to every `EventIngester` spawned by this bridge.
    pub fn set_telemetry(&mut self, telemetry: Arc<EngineTelemetry>) {
        self.telemetry = Some(telemetry);
    }

    /// 橋接單個 MarketStream 到 Engine
    /// 返回 EventConsumer 供 Engine 使用
    pub async fn bridge_stream<S>(
        &mut self,
        stream: S,
        symbols: Vec<Symbol>,
    ) -> Result<EventConsumer, HftError>
    where
        S: MarketStream + Send + 'static,
    {
        info!("橋接市場數據流，交易對: {:?}", symbols);
        let trade_stream_mode = stream.trade_stream_mode();

        // 創建 SPSC 攝取器
        let (mut ingester, mut consumer) = EventIngester::new(self.config.ingestion.clone());

        // 若有引擎 Notify，掛載到 ingester 以實現真正事件驅動
        if let Some(n) = &self.engine_notify {
            ingester.set_engine_notify(n.clone());
        }
        if let Some(flag) = &self.wakeup_flag {
            ingester.set_wakeup_flag(Arc::clone(flag));
        }
        if let Some(t) = &self.telemetry {
            ingester.set_telemetry(Arc::clone(t));
        }
        consumer.set_trade_stream_mode(trade_stream_mode);

        // 優先直連 SPSC 環，繞過中間 mpsc + async_stream + 橋接任務
        if stream.supports_direct_ingestion() {
            let sink = Box::new(DirectEventSink::new(
                ingester,
                Arc::clone(&self.shutdown_flag),
                Arc::clone(&self.shutdown_notify),
            ));
            stream
                .start_direct_ingestion(symbols, sink)
                .await
                .map_err(|e| HftError::Generic {
                    message: format!("直連訂閱失敗: {}", e),
                })?;
            self.is_running = true;
            return Ok(consumer);
        }

        // 訂閱數據流
        let event_stream =
            stream
                .subscribe_tracked(symbols)
                .await
                .map_err(|e| HftError::Generic {
                    message: format!("訂閱失敗: {}", e),
                })?;

        self.spawn_ingestion_task(event_stream, ingester);
        self.is_running = true;
        Ok(consumer)
    }

    /// 橋接帶產品語義的 MarketStream 到 Engine。
    pub async fn bridge_instrument_stream<S>(
        &mut self,
        stream: S,
        instruments: Vec<InstrumentSpec>,
    ) -> Result<EventConsumer, HftError>
    where
        S: MarketStream + Send + 'static,
    {
        let trade_stream_mode = stream.trade_stream_mode();
        let symbols: Vec<Symbol> = instruments
            .iter()
            .map(|instrument| instrument.symbol.clone())
            .collect();
        info!("橋接市場數據流，商品: {:?}", instruments);

        let (mut ingester, mut consumer) = EventIngester::new(self.config.ingestion.clone());
        if let Some(n) = &self.engine_notify {
            ingester.set_engine_notify(n.clone());
        }
        if let Some(flag) = &self.wakeup_flag {
            ingester.set_wakeup_flag(Arc::clone(flag));
        }
        if let Some(t) = &self.telemetry {
            ingester.set_telemetry(Arc::clone(t));
        }
        consumer.set_trade_stream_mode(trade_stream_mode);

        if stream.supports_direct_ingestion() {
            let sink = Box::new(DirectEventSink::new(
                ingester,
                Arc::clone(&self.shutdown_flag),
                Arc::clone(&self.shutdown_notify),
            ));
            stream
                .start_direct_ingestion_instruments(instruments, sink)
                .await
                .map_err(|e| HftError::Generic {
                    message: format!("直連訂閱失敗: {}", e),
                })?;
            info!("市場數據流直連橋接完成: {:?}", symbols);
            self.is_running = true;
            return Ok(consumer);
        }

        let event_stream = stream
            .subscribe_tracked_instruments(instruments)
            .await
            .map_err(|e| HftError::Generic {
                message: format!("訂閱失敗: {}", e),
            })?;

        self.spawn_ingestion_task(event_stream, ingester);
        info!("市場數據流橋接完成: {:?}", symbols);
        self.is_running = true;
        Ok(consumer)
    }

    fn spawn_ingestion_task(
        &self,
        event_stream: ports::BoxStream<ports::TrackedMarketEvent>,
        mut ingester: EventIngester,
    ) {
        let shutdown_listener = self.shutdown_notify.clone();
        tokio::spawn(async move {
            let mut event_stream = event_stream;
            let mut events_processed = 0u64;

            loop {
                tokio::select! {
                    _ = shutdown_listener.notified() => {
                        info!("收到關閉信號，停止事件攝取");
                        break;
                    }

                    event_result = event_stream.next() => {
                        match event_result {
                            Some(Ok(tracked_event)) => {
                                events_processed += 1;

                                match &tracked_event.event {
                                    ports::MarketEvent::Bar(bar) => {
                                        trace!(
                                            seq = events_processed,
                                            event_kind = "bar",
                                            symbol = %bar.symbol,
                                            close = %bar.close,
                                            source_venue = ?bar.source_venue,
                                            "AdapterBridge 收到事件"
                                        );
                                    }
                                    ports::MarketEvent::Trade(trade) => {
                                        trace!(
                                            seq = events_processed,
                                            event_kind = "trade",
                                            symbol = %trade.symbol,
                                            price = %trade.price,
                                            qty = %trade.quantity,
                                            source_venue = ?trade.source_venue,
                                            "AdapterBridge 收到事件"
                                        );
                                    }
                                    ports::MarketEvent::Snapshot(snap) => {
                                        trace!(
                                            seq = events_processed,
                                            event_kind = "snapshot",
                                            symbol = %snap.symbol,
                                            sequence = snap.sequence,
                                            source_venue = ?snap.source_venue,
                                            "AdapterBridge 收到事件"
                                        );
                                    }
                                    _ => {
                                        trace!(
                                            seq = events_processed,
                                            event_kind = "other",
                                            "AdapterBridge 收到事件"
                                        );
                                    }
                                }

                                if let Err(e) = ingester.ingest_tracked_lossless(tracked_event).await {
                                    tracing::error!("攝取事件失敗: {}", e);
                                } else {
                                    trace!("事件成功攝取到 ring buffer");
                                }

                                if events_processed.is_multiple_of(2000) {
                                    let metrics = ingester.metrics();
                                    debug!("攝取統計: 接收 {}, 丟棄 {}, 陳舊 {}, 最大利用率 {:.2}%",
                                           metrics.events_received,
                                           metrics.events_dropped,
                                           metrics.events_stale,
                                           metrics.ring_utilization_max * 100.0);
                                }
                            }
                            Some(Err(e)) => {
                                warn!("事件流錯誤: {}", e);
                                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                            }
                            None => {
                                warn!("事件流結束");
                                break;
                            }
                        }
                    }
                }
            }

            let final_metrics = ingester.metrics();
            info!(
                "攝取器關閉，最終統計: 接收 {}, 丟棄 {}, 陳舊 {}",
                final_metrics.events_received,
                final_metrics.events_dropped,
                final_metrics.events_stale
            );
        });
    }

    /// 橋接多個 MarketStream 到 Engine
    /// 每個 stream 會創建獨立的 SPSC ring buffer
    pub async fn bridge_multiple_streams<S>(
        &mut self,
        streams_and_symbols: Vec<(S, Vec<Symbol>)>,
    ) -> Result<Vec<EventConsumer>, HftError>
    where
        S: MarketStream + Send + 'static,
    {
        if streams_and_symbols.len() > self.config.max_concurrent_adapters {
            return Err(HftError::Generic {
                message: format!(
                    "超過最大並發適配器數量: {} > {}",
                    streams_and_symbols.len(),
                    self.config.max_concurrent_adapters
                ),
            });
        }

        let mut consumers = Vec::new();

        for (stream, symbols) in streams_and_symbols {
            let consumer = self.bridge_stream(stream, symbols).await?;
            consumers.push(consumer);
        }

        self.is_running = true;
        info!("成功橋接 {} 個市場數據流", consumers.len());

        Ok(consumers)
    }

    /// 停止所有橋接器
    pub async fn shutdown(&mut self) {
        if self.is_running {
            info!("正在關閉 Adapter 橋接器");
            self.shutdown_flag.store(true, Ordering::Release);
            self.shutdown_notify.notify_waiters();
            self.is_running = false;

            // 給後台任務一些時間優雅關閉
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            info!("Adapter 橋接器已關閉");
        }
    }

    /// 檢查橋接器狀態
    pub fn is_running(&self) -> bool {
        self.is_running
    }
}

impl Drop for AdapterBridge {
    fn drop(&mut self) {
        if self.is_running {
            // 發送關閉信號
            self.shutdown_flag.store(true, Ordering::Release);
            self.shutdown_notify.notify_waiters();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dataflow::FlipPolicy;

    #[test]
    fn test_adapter_bridge_config() {
        let config = AdapterBridgeConfig::default();
        assert_eq!(config.max_concurrent_adapters, 8);
        assert!(matches!(config.ingestion.flip_policy, FlipPolicy::OnUpdate));
    }

    #[tokio::test]
    async fn test_adapter_bridge_creation() {
        let config = AdapterBridgeConfig::default();
        let bridge = AdapterBridge::new(config);
        assert!(!bridge.is_running());
    }

    struct DirectMockStream {
        started: Arc<AtomicBool>,
        exited: Arc<AtomicBool>,
    }

    #[async_trait::async_trait]
    impl MarketStream for DirectMockStream {
        fn supports_direct_ingestion(&self) -> bool {
            true
        }

        async fn start_direct_ingestion(
            &self,
            symbols: Vec<Symbol>,
            mut sink: Box<dyn TrackedMarketEventSink>,
        ) -> hft_core::HftResult<()> {
            self.started.store(true, Ordering::Release);
            let exited = Arc::clone(&self.exited);
            let symbol = symbols
                .into_iter()
                .next()
                .unwrap_or_else(|| Symbol::new("BTCUSDT"));
            tokio::spawn(async move {
                let trade = ports::MarketEvent::Trade(ports::Trade {
                    symbol,
                    price: hft_core::Price::from_f64(50_000.0).unwrap(),
                    quantity: hft_core::Quantity::from_f64(0.1).unwrap(),
                    side: hft_core::Side::Buy,
                    trade_id: "direct-1".to_string(),
                    timestamp: hft_core::now_micros(),
                    source_venue: Some(hft_core::VenueId::BINANCE),
                    timestamps: Default::default(),
                    aggregate: None,
                });
                sink.try_push(TrackedMarketEvent::new(trade)).unwrap();
                sink.closed().await;
                exited.store(true, Ordering::Release);
            });
            Ok(())
        }

        async fn subscribe(
            &self,
            _symbols: Vec<Symbol>,
        ) -> hft_core::HftResult<ports::BoxStream<ports::MarketEvent>> {
            panic!("direct stream must not fall back to subscribe()")
        }

        async fn health(&self) -> ports::ConnectionHealth {
            ports::ConnectionHealth {
                connected: true,
                latency_ms: None,
                last_heartbeat: 0,
            }
        }

        async fn connect(&mut self) -> hft_core::HftResult<()> {
            Ok(())
        }

        async fn disconnect(&mut self) -> hft_core::HftResult<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn direct_spsc_ingestion_delivers_events_and_shuts_down_cleanly() {
        let mut bridge = AdapterBridge::new(AdapterBridgeConfig::default());
        let wakeup_flag = Arc::new(AtomicBool::new(false));
        bridge.set_wakeup_flag(Arc::clone(&wakeup_flag));
        let started = Arc::new(AtomicBool::new(false));
        let exited = Arc::new(AtomicBool::new(false));
        let stream = DirectMockStream {
            started: Arc::clone(&started),
            exited: Arc::clone(&exited),
        };
        let mut consumer = bridge
            .bridge_stream(stream, vec![Symbol::new("BTCUSDT")])
            .await
            .unwrap();
        assert!(started.load(Ordering::Acquire));

        let mut received = 0usize;
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while received == 0 {
                consumer.consume_events_up_to(8, |_| {
                    received += 1;
                    true
                });
                if received == 0 {
                    tokio::task::yield_now().await;
                }
            }
        })
        .await
        .expect("direct sink must push event straight into SPSC ring");
        assert_eq!(received, 1);
        assert!(wakeup_flag.load(Ordering::Acquire));

        bridge.shutdown().await;
        assert!(
            exited.load(Ordering::Acquire),
            "shutdown must wake sink.closed() and terminate direct adapter task"
        );
    }
}
