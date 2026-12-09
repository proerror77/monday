//! Unified capability-driven multi-venue quote contract test suite covering:
//! - Bybit Linear (`VenueId::BYBIT_LINEAR`, gated by `adapter-bybit-data` / `bybit`)
//! - Binance USD-M (`VenueId::BINANCE_FUTURES`, gated by `adapter-binance-data` / `binance`)
//! - Polymarket CLOB (`VenueId::POLYMARKET`, gated by `adapter-polymarket-data` / `polymarket`)

use async_trait::async_trait;
use hft_core::{
    HftResult, InstrumentPrecision, LocalReceiveTimestamp, PrecisionError, Price, Quantity,
    RoundingMode, VenueId,
};
use ports::{AggregatedBar, BookLevel, MarketEvent};
use rust_decimal::Decimal;
use std::str::FromStr;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct VenueQuoteCapabilities {
    supports_top_of_book_quote: bool,
    supports_kline_1m_warmup: bool,
    supports_static_precision_parser: bool,
    price_bounds: Option<(Decimal, Decimal)>,
}

#[derive(Debug, Clone, Copy)]
struct QuoteFixture<'a> {
    bid: &'a str,
    bid_qty: &'a str,
    ask: &'a str,
    ask_qty: &'a str,
    seq: u64,
    received_at_unix_us: u64,
}

#[derive(Debug, Clone)]
struct WarmupRunOutcome {
    emitted_bars: Vec<AggregatedBar>,
    ws_replayed_emitted: usize,
    ws_live_next_emitted: usize,
    http_request_count: usize,
}

#[derive(Debug, Clone)]
struct ReconnectRecoveryOutcome {
    events: Vec<MarketEvent>,
    dropped_stale_confirmed: bool,
}

#[async_trait]
trait VenueQuoteContractDriver: Send {
    fn venue_id(&self) -> VenueId;
    fn capabilities(&self) -> VenueQuoteCapabilities;
    fn sample_quotes(&self) -> [QuoteFixture<'static>; 2];
    fn invalid_crossed_quote(&self) -> QuoteFixture<'static>;
    fn invalid_zero_qty_quote(&self) -> QuoteFixture<'static>;
    /// Returns `(valid_on_tick_price, valid_on_step_qty, invalid_off_tick_price)`.
    fn sample_precision_wire_values(&self) -> (&'static str, &'static str, &'static str);
    fn expected_warmup_http_requests(&self) -> usize;

    fn feed_bbo_fixture(&mut self, fixture: QuoteFixture<'_>) -> HftResult<Vec<MarketEvent>>;

    fn feed_kline_1m_fixture(
        &mut self,
        open_ms: u64,
        ohlcv_quote: [&str; 6],
        confirmed: bool,
        received_at_unix_us: u64,
    ) -> HftResult<Vec<MarketEvent>>;

    async fn run_warmup_and_tail_catchup_mock(
        &self,
        total_bars: usize,
        crossed_minutes: u64,
    ) -> HftResult<WarmupRunOutcome>;

    async fn run_reconnect_and_stale_generation_drop(
        &mut self,
    ) -> HftResult<ReconnectRecoveryOutcome>;

    fn parse_precision_fixture(&self) -> HftResult<InstrumentPrecision>;
}

#[cfg(any(feature = "adapter-bybit-data", feature = "adapter-binance-data"))]
mod mock_kline_http {
    use std::collections::HashMap;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    };
    use std::thread::{self, JoinHandle};
    use std::time::Duration;

    type RequestHandler = Box<dyn Fn(&str, &HashMap<String, String>) -> String + Send + 'static>;

    pub(super) struct MockKlineHttpServer {
        base_url: String,
        shutdown: Arc<AtomicBool>,
        requests_served: Arc<AtomicUsize>,
        handle: Option<JoinHandle<()>>,
    }

    impl MockKlineHttpServer {
        pub(super) fn start(handler: RequestHandler) -> Self {
            let listener =
                TcpListener::bind("127.0.0.1:0").expect("bind local loopback mock REST server");
            let addr = listener.local_addr().expect("mock server local_addr");
            listener
                .set_nonblocking(true)
                .expect("configure non-blocking accept");

            let shutdown = Arc::new(AtomicBool::new(false));
            let requests_served = Arc::new(AtomicUsize::new(0));
            let worker_shutdown = Arc::clone(&shutdown);
            let worker_count = Arc::clone(&requests_served);

            let handle = thread::spawn(move || {
                while !worker_shutdown.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                            let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

                            let mut request = Vec::with_capacity(1024);
                            let mut chunk = [0_u8; 1024];
                            while request.len() < 16_384 {
                                match stream.read(&mut chunk) {
                                    Ok(0) => break,
                                    Ok(n) => {
                                        request.extend_from_slice(&chunk[..n]);
                                        if request.windows(4).any(|w| w == b"\r\n\r\n") {
                                            break;
                                        }
                                    }
                                    Err(_) => break,
                                }
                            }

                            let req_text = String::from_utf8_lossy(&request);
                            let target = req_text
                                .lines()
                                .next()
                                .and_then(|line| line.split_whitespace().nth(1))
                                .unwrap_or("/");
                            let (path, query_str) = target.split_once('?').unwrap_or((target, ""));
                            let mut params = HashMap::new();
                            for pair in query_str.split('&').filter(|p| !p.is_empty()) {
                                if let Some((k, v)) = pair.split_once('=') {
                                    params.insert(k.to_string(), v.to_string());
                                }
                            }

                            let body = handler(path, &params);
                            worker_count.fetch_add(1, Ordering::AcqRel);
                            let response = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                body.len(),
                                body
                            );
                            let _ = stream.write_all(response.as_bytes());
                            let _ = stream.flush();
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(1));
                        }
                        Err(_) => break,
                    }
                }
            });

            Self {
                base_url: format!("http://{addr}"),
                shutdown,
                requests_served,
                handle: Some(handle),
            }
        }

        pub(super) fn base_url(&self) -> &str {
            &self.base_url
        }

        pub(super) fn requests_served(&self) -> usize {
            self.requests_served.load(Ordering::Acquire)
        }
    }

    impl Drop for MockKlineHttpServer {
        fn drop(&mut self) {
            self.shutdown.store(true, Ordering::Release);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }
}

#[cfg(feature = "adapter-bybit-data")]
mod bybit_driver {
    use super::mock_kline_http::MockKlineHttpServer;
    use super::*;
    use adapter_bybit_data::{
        fetch_rest_kline_warmup_bars, filter_dedup_kline_bar,
        parse_linear_instruments_info_precisions, parse_received_ws_frame, plan_tail_catchup_bars,
        BybitCategory, BybitGenerationStream, BybitL2TopicSequence, MINUTE_MS,
    };
    use futures::StreamExt;
    use hft_core::{HftError, Symbol};
    use ports::TrackedMarketEvent;
    use std::collections::HashMap;
    use std::sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    };

    const BYBIT_LINEAR_PRECISION_FIXTURE: &str = r#"{
        "retCode": 0,
        "retMsg": "OK",
        "result": {
            "category": "linear",
            "list": [
                {
                    "symbol": "BTCUSDT",
                    "contractType": "LinearPerpetual",
                    "status": "Trading",
                    "priceFilter": { "tickSize": "0.10" },
                    "lotSizeFilter": {
                        "qtyStep": "0.001",
                        "minOrderQty": "0.001",
                        "maxOrderQty": "1190.000",
                        "minNotionalValue": "5"
                    }
                },
                {
                    "symbol": "1000PEPEUSDT",
                    "contractType": "LinearPerpetual",
                    "status": "Trading",
                    "priceFilter": { "tickSize": "0.0000001" },
                    "lotSizeFilter": {
                        "qtyStep": "100",
                        "minOrderQty": "100",
                        "minNotionalValue": "5"
                    }
                }
            ]
        }
    }"#;

    pub(super) struct BybitLinearQuoteDriver {
        last_update_ids: HashMap<String, BybitL2TopicSequence>,
    }

    impl BybitLinearQuoteDriver {
        pub(super) fn new() -> Self {
            Self {
                last_update_ids: HashMap::new(),
            }
        }

        fn build_kline_ws_json(open_ms: u64, ohlcv_quote: [&str; 6], confirmed: bool) -> String {
            let end_ms = open_ms + MINUTE_MS - 1;
            let ts_ms = open_ms + MINUTE_MS;
            format!(
                r#"{{"topic":"kline.1.BTCUSDT","type":"snapshot","ts":{ts_ms},"data":[{{"start":{open_ms},"end":{end_ms},"interval":"1","open":"{o}","high":"{h}","low":"{l}","close":"{c}","volume":"{v}","turnover":"{q}","confirm":{confirmed},"timestamp":{ts_ms}}}]}}"#,
                o = ohlcv_quote[0],
                h = ohlcv_quote[1],
                l = ohlcv_quote[2],
                c = ohlcv_quote[3],
                v = ohlcv_quote[4],
                q = ohlcv_quote[5],
            )
        }
    }

    #[async_trait]
    impl VenueQuoteContractDriver for BybitLinearQuoteDriver {
        fn venue_id(&self) -> VenueId {
            VenueId::BYBIT_LINEAR
        }

        fn capabilities(&self) -> VenueQuoteCapabilities {
            VenueQuoteCapabilities {
                supports_top_of_book_quote: true,
                supports_kline_1m_warmup: true,
                supports_static_precision_parser: true,
                price_bounds: None,
            }
        }

        fn sample_quotes(&self) -> [QuoteFixture<'static>; 2] {
            [
                QuoteFixture {
                    bid: "95123.1",
                    bid_qty: "2.345",
                    ask: "95123.2",
                    ask_qty: "1.875",
                    seq: 101,
                    received_at_unix_us: 1_765_152_000_111_000,
                },
                QuoteFixture {
                    bid: "95123.4",
                    bid_qty: "3.100",
                    ask: "95123.5",
                    ask_qty: "0.750",
                    seq: 102,
                    received_at_unix_us: 1_765_152_000_222_000,
                },
            ]
        }

        fn invalid_crossed_quote(&self) -> QuoteFixture<'static> {
            QuoteFixture {
                bid: "95123.6",
                bid_qty: "1.000",
                ask: "95123.5",
                ask_qty: "1.000",
                seq: 103,
                received_at_unix_us: 1_765_152_000_333_000,
            }
        }

        fn invalid_zero_qty_quote(&self) -> QuoteFixture<'static> {
            QuoteFixture {
                bid: "95123.1",
                bid_qty: "0",
                ask: "95123.2",
                ask_qty: "1.000",
                seq: 104,
                received_at_unix_us: 1_765_152_000_444_000,
            }
        }

        fn sample_precision_wire_values(&self) -> (&'static str, &'static str, &'static str) {
            ("95123.4", "1.235", "95123.45")
        }

        fn expected_warmup_http_requests(&self) -> usize {
            // 1000 + 500 for 1,500-bar warmup + 1 for UTC minute boundary tail catch-up.
            3
        }

        fn feed_bbo_fixture(&mut self, fixture: QuoteFixture<'_>) -> HftResult<Vec<MarketEvent>> {
            let mut raw = format!(
                r#"{{"topic":"orderbook.1.BTCUSDT","type":"snapshot","ts":1765152000100,"data":{{"s":"BTCUSDT","b":[["{}","{}"]],"a":[["{}","{}"]],"u":{},"seq":{},"cts":1765152000099}}}}"#,
                fixture.bid, fixture.bid_qty, fixture.ask, fixture.ask_qty, fixture.seq, fixture.seq
            )
            .into_bytes();
            parse_received_ws_frame(
                &mut raw,
                &mut self.last_update_ids,
                true,
                VenueId::BYBIT_LINEAR,
                Some(fixture.received_at_unix_us),
            )
        }

        fn feed_kline_1m_fixture(
            &mut self,
            open_ms: u64,
            ohlcv_quote: [&str; 6],
            confirmed: bool,
            received_at_unix_us: u64,
        ) -> HftResult<Vec<MarketEvent>> {
            let mut raw = Self::build_kline_ws_json(open_ms, ohlcv_quote, confirmed).into_bytes();
            parse_received_ws_frame(
                &mut raw,
                &mut self.last_update_ids,
                true,
                VenueId::BYBIT_LINEAR,
                Some(received_at_unix_us),
            )
        }

        async fn run_warmup_and_tail_catchup_mock(
            &self,
            total_bars: usize,
            crossed_minutes: u64,
        ) -> HftResult<WarmupRunOutcome> {
            let cutoff_ms: u64 = 1_765_152_000_000;
            let visible_cutoff_ms = Arc::new(AtomicU64::new(cutoff_ms));
            let server_cutoff = Arc::clone(&visible_cutoff_ms);

            let server = MockKlineHttpServer::start(Box::new(move |_path, params| {
                let limit = params
                    .get("limit")
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(1000)
                    .min(1000);
                let visible = server_cutoff.load(Ordering::Acquire);
                let latest_closed = visible.saturating_sub(MINUTE_MS);
                let end_ms = params
                    .get("end")
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(visible.saturating_sub(1));
                let anchor_ms = ((end_ms / MINUTE_MS) * MINUTE_MS).min(latest_closed);

                let mut rows = Vec::with_capacity(limit);
                for i in 0..limit {
                    let start_ms = anchor_ms.saturating_sub((i as u64) * MINUTE_MS);
                    rows.push(format!(
                        r#"["{start_ms}","95000.1","95010.2","94990.0","95005.5","10.25","973806.375"]"#
                    ));
                }
                format!(
                    r#"{{"retCode":0,"retMsg":"OK","result":{{"category":"linear","symbol":"BTCUSDT","list":[{}]}}}}"#,
                    rows.join(",")
                )
            }));

            let sym = Symbol::new("BTCUSDT");
            let warmup_bars = fetch_rest_kline_warmup_bars(
                server.base_url(),
                BybitCategory::Linear,
                &sym,
                total_bars,
                cutoff_ms,
            )
            .await?;

            let mut seen = HashMap::new();
            let mut emitted_bars = Vec::with_capacity(total_bars + crossed_minutes as usize);
            for bar in warmup_bars {
                if let Some(bar) = filter_dedup_kline_bar(&mut seen, bar) {
                    emitted_bars.push(bar);
                }
            }
            let last_warmup_open_ms = emitted_bars
                .last()
                .map(|b| b.open_time / 1_000)
                .ok_or_else(|| HftError::Parse("empty Bybit warmup".to_string()))?;

            // Simulate crossing `crossed_minutes` UTC minute boundaries while WS subscribes.
            let post_subscribe_ms = cutoff_ms + crossed_minutes * MINUTE_MS;
            visible_cutoff_ms.store(post_subscribe_ms, Ordering::Release);
            let tail_target = plan_tail_catchup_bars(cutoff_ms, post_subscribe_ms);
            let tail_bars = fetch_rest_kline_warmup_bars(
                server.base_url(),
                BybitCategory::Linear,
                &sym,
                tail_target,
                post_subscribe_ms,
            )
            .await?;
            for bar in tail_bars {
                if let Some(bar) = filter_dedup_kline_bar(&mut seen, bar) {
                    emitted_bars.push(bar);
                }
            }
            let last_catchup_open_ms = emitted_bars
                .last()
                .map(|b| b.open_time / 1_000)
                .ok_or_else(|| HftError::Parse("empty Bybit tail catchup".to_string()))?;

            // WS replays both the last warmup minute and the last catch-up minute -> must dedup to 0.
            let mut ws_replayed_emitted = 0usize;
            let mut ids = HashMap::new();
            for replay_ms in [last_warmup_open_ms, last_catchup_open_ms] {
                let mut raw = Self::build_kline_ws_json(
                    replay_ms,
                    [
                        "95000.1",
                        "95010.2",
                        "94990.0",
                        "95005.5",
                        "10.25",
                        "973806.375",
                    ],
                    true,
                )
                .into_bytes();
                for event in parse_received_ws_frame(
                    &mut raw,
                    &mut ids,
                    true,
                    VenueId::BYBIT_LINEAR,
                    Some((replay_ms + MINUTE_MS) * 1_000),
                )? {
                    if let MarketEvent::Bar(bar) = event {
                        if filter_dedup_kline_bar(&mut seen, bar).is_some() {
                            ws_replayed_emitted += 1;
                        }
                    }
                }
            }

            // Next live WS minute (`post_subscribe_ms`) must be accepted.
            let mut ws_live_next_emitted = 0usize;
            let mut next_raw = Self::build_kline_ws_json(
                post_subscribe_ms,
                [
                    "95010.0", "95020.0", "95005.0", "95015.0", "8.5", "807627.5",
                ],
                true,
            )
            .into_bytes();
            for event in parse_received_ws_frame(
                &mut next_raw,
                &mut ids,
                true,
                VenueId::BYBIT_LINEAR,
                Some((post_subscribe_ms + MINUTE_MS) * 1_000),
            )? {
                if let MarketEvent::Bar(bar) = event {
                    if filter_dedup_kline_bar(&mut seen, bar).is_some() {
                        ws_live_next_emitted += 1;
                    }
                }
            }

            let http_request_count = server.requests_served();
            Ok(WarmupRunOutcome {
                emitted_bars,
                ws_replayed_emitted,
                ws_live_next_emitted,
                http_request_count,
            })
        }

        async fn run_reconnect_and_stale_generation_drop(
            &mut self,
        ) -> HftResult<ReconnectRecoveryOutcome> {
            let (mux, mut stream) = BybitGenerationStream::channel(4, VenueId::BYBIT_LINEAR);
            let gen1 = mux.current_generation();
            let quotes = self.sample_quotes();
            let stale_event = self.feed_bbo_fixture(quotes[0])?.pop().unwrap();
            mux.try_send(gen1, TrackedMarketEvent::new(stale_event))
                .expect("queue pre-disconnect gen1 quote");

            let gen2 = mux.invalidate("simulated Bybit reconnect".to_string(), None, false);
            assert!(gen2 > gen1);

            let fresh_event = self.feed_bbo_fixture(quotes[1])?.pop().unwrap();
            mux.try_send(gen2, TrackedMarketEvent::new(fresh_event))
                .expect("queue post-reconnect gen2 quote");
            drop(mux);

            let mut events = Vec::new();
            while let Some(item) = stream.next().await {
                events.push(item?.event);
            }
            let dropped_stale_confirmed = events.iter().all(|ev| match ev {
                MarketEvent::Quote(q) => q.sequence != quotes[0].seq,
                _ => true,
            });
            Ok(ReconnectRecoveryOutcome {
                events,
                dropped_stale_confirmed,
            })
        }

        fn parse_precision_fixture(&self) -> HftResult<InstrumentPrecision> {
            let parsed = parse_linear_instruments_info_precisions(
                BYBIT_LINEAR_PRECISION_FIXTURE,
                &[Symbol::new("BTCUSDT")],
            )?;
            Ok(parsed.into_iter().next().expect("BTCUSDT precision").1)
        }
    }
}

#[cfg(feature = "adapter-binance-data")]
mod binance_driver {
    use super::mock_kline_http::MockKlineHttpServer;
    use super::*;
    use adapter_binance_data::{
        filter_dedup_kline_bar, parse_received_stream_frame, parse_usdm_exchange_info_precisions,
        plan_tail_catchup_bars, BinanceGenerationStream, BinanceRestClient,
        BINANCE_USDM_REST_KLINE_MAX_LIMIT,
    };
    use futures::StreamExt;
    use hft_core::{HftError, Symbol};
    use ports::TrackedMarketEvent;
    use std::collections::HashMap;
    use std::sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    };

    const MINUTE_MS: u64 = 60_000;

    const BINANCE_USDM_PRECISION_FIXTURE: &str = r#"{
        "symbols": [
            {
                "symbol": "BTCUSDT",
                "contractType": "PERPETUAL",
                "status": "TRADING",
                "filters": [
                    {"filterType": "PRICE_FILTER", "tickSize": "0.10"},
                    {"filterType": "LOT_SIZE", "minQty": "0.001", "stepSize": "0.001"},
                    {"filterType": "MIN_NOTIONAL", "notional": "100"}
                ]
            },
            {
                "symbol": "DOGEUSDT",
                "contractType": "PERPETUAL",
                "status": "TRADING",
                "filters": [
                    {"filterType": "PRICE_FILTER", "tickSize": "0.00001"},
                    {"filterType": "LOT_SIZE", "minQty": "1", "stepSize": "1"},
                    {"filterType": "MIN_NOTIONAL", "notional": "5"}
                ]
            }
        ]
    }"#;

    pub(super) struct BinanceUsdmQuoteDriver;

    impl BinanceUsdmQuoteDriver {
        pub(super) fn new() -> Self {
            Self
        }

        fn build_kline_ws_json(open_ms: u64, ohlcv_quote: [&str; 6], confirmed: bool) -> String {
            let close_ms = open_ms + MINUTE_MS - 1;
            let event_ms = open_ms + MINUTE_MS;
            format!(
                r#"{{"stream":"btcusdt@kline_1m","data":{{"e":"kline","E":{event_ms},"s":"BTCUSDT","k":{{"t":{open_ms},"T":{close_ms},"s":"BTCUSDT","i":"1m","f":1,"L":100,"o":"{o}","c":"{c}","h":"{h}","l":"{l}","v":"{v}","n":42,"x":{confirmed},"q":"{q}","V":"5.0","Q":"475000.0","B":"0"}}}}}}"#,
                o = ohlcv_quote[0],
                h = ohlcv_quote[1],
                l = ohlcv_quote[2],
                c = ohlcv_quote[3],
                v = ohlcv_quote[4],
                q = ohlcv_quote[5],
            )
        }
    }

    #[async_trait]
    impl VenueQuoteContractDriver for BinanceUsdmQuoteDriver {
        fn venue_id(&self) -> VenueId {
            VenueId::BINANCE_FUTURES
        }

        fn capabilities(&self) -> VenueQuoteCapabilities {
            VenueQuoteCapabilities {
                supports_top_of_book_quote: true,
                supports_kline_1m_warmup: true,
                supports_static_precision_parser: true,
                price_bounds: None,
            }
        }

        fn sample_quotes(&self) -> [QuoteFixture<'static>; 2] {
            [
                QuoteFixture {
                    bid: "95123.1",
                    bid_qty: "2.345",
                    ask: "95123.2",
                    ask_qty: "1.875",
                    seq: 201,
                    received_at_unix_us: 1_765_152_000_111_000,
                },
                QuoteFixture {
                    bid: "95123.4",
                    bid_qty: "3.100",
                    ask: "95123.5",
                    ask_qty: "0.750",
                    seq: 202,
                    received_at_unix_us: 1_765_152_000_222_000,
                },
            ]
        }

        fn invalid_crossed_quote(&self) -> QuoteFixture<'static> {
            QuoteFixture {
                bid: "95123.6",
                bid_qty: "1.000",
                ask: "95123.5",
                ask_qty: "1.000",
                seq: 203,
                received_at_unix_us: 1_765_152_000_333_000,
            }
        }

        fn invalid_zero_qty_quote(&self) -> QuoteFixture<'static> {
            QuoteFixture {
                bid: "95123.1",
                bid_qty: "0",
                ask: "95123.2",
                ask_qty: "1.000",
                seq: 204,
                received_at_unix_us: 1_765_152_000_444_000,
            }
        }

        fn sample_precision_wire_values(&self) -> (&'static str, &'static str, &'static str) {
            ("95123.4", "1.235", "95123.45")
        }

        fn expected_warmup_http_requests(&self) -> usize {
            // 1500 in 1 page for Binance USD-M + 1 for UTC minute boundary tail catch-up.
            2
        }

        fn feed_bbo_fixture(&mut self, fixture: QuoteFixture<'_>) -> HftResult<Vec<MarketEvent>> {
            let mut raw = format!(
                r#"{{"stream":"btcusdt@bookTicker","data":{{"u":{},"s":"BTCUSDT","b":"{}","B":"{}","a":"{}","A":"{}"}}}}"#,
                fixture.seq, fixture.bid, fixture.bid_qty, fixture.ask, fixture.ask_qty
            )
            .into_bytes();
            Ok(parse_received_stream_frame(
                &mut raw,
                VenueId::BINANCE_FUTURES,
                Some(fixture.received_at_unix_us),
            )?
            .into_iter()
            .collect())
        }

        fn feed_kline_1m_fixture(
            &mut self,
            open_ms: u64,
            ohlcv_quote: [&str; 6],
            confirmed: bool,
            received_at_unix_us: u64,
        ) -> HftResult<Vec<MarketEvent>> {
            let mut raw = Self::build_kline_ws_json(open_ms, ohlcv_quote, confirmed).into_bytes();
            Ok(parse_received_stream_frame(
                &mut raw,
                VenueId::BINANCE_FUTURES,
                Some(received_at_unix_us),
            )?
            .into_iter()
            .collect())
        }

        async fn run_warmup_and_tail_catchup_mock(
            &self,
            total_bars: usize,
            crossed_minutes: u64,
        ) -> HftResult<WarmupRunOutcome> {
            let cutoff_ms: u64 = 1_765_152_000_000;
            let visible_cutoff_ms = Arc::new(AtomicU64::new(cutoff_ms));
            let server_cutoff = Arc::clone(&visible_cutoff_ms);

            let server = MockKlineHttpServer::start(Box::new(move |_path, params| {
                let limit = params
                    .get("limit")
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(BINANCE_USDM_REST_KLINE_MAX_LIMIT)
                    .min(BINANCE_USDM_REST_KLINE_MAX_LIMIT);
                let visible = server_cutoff.load(Ordering::Acquire);
                let latest_closed = visible.saturating_sub(MINUTE_MS);
                let end_ms = params
                    .get("endTime")
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(visible.saturating_sub(1));
                let anchor_ms = ((end_ms / MINUTE_MS) * MINUTE_MS).min(latest_closed);
                let earliest_ms =
                    anchor_ms.saturating_sub((limit.saturating_sub(1) as u64) * MINUTE_MS);

                let mut rows = Vec::with_capacity(limit);
                for i in 0..limit {
                    let open_ms = earliest_ms + (i as u64) * MINUTE_MS;
                    let close_ms = open_ms + MINUTE_MS - 1;
                    rows.push(format!(
                        r#"[{open_ms},"95000.1","95010.2","94990.0","95005.5","10.25",{close_ms},"973806.375",42,"5.0","475000.0","0"]"#
                    ));
                }
                format!("[{}]", rows.join(","))
            }));

            let client = BinanceRestClient::with_base_url(server.base_url()).with_usdm();
            let sym = Symbol::new("BTCUSDT");
            let warmup_bars = client
                .fetch_symbol_warmup_bars(
                    &sym,
                    total_bars,
                    cutoff_ms + 500,
                    VenueId::BINANCE_FUTURES,
                )
                .await?;

            let mut seen = HashMap::new();
            let mut emitted_bars = Vec::with_capacity(total_bars + crossed_minutes as usize);
            for bar in warmup_bars {
                if let Some(bar) = filter_dedup_kline_bar(&mut seen, bar) {
                    emitted_bars.push(bar);
                }
            }
            let last_warmup_open_ms = emitted_bars
                .last()
                .map(|b| b.open_time / 1_000)
                .ok_or_else(|| HftError::Parse("empty Binance warmup".to_string()))?;

            let post_subscribe_ms = cutoff_ms + crossed_minutes * MINUTE_MS;
            visible_cutoff_ms.store(post_subscribe_ms, Ordering::Release);
            let tail_target = plan_tail_catchup_bars(cutoff_ms, post_subscribe_ms);
            let tail_bars = client
                .fetch_symbol_warmup_bars(
                    &sym,
                    tail_target,
                    post_subscribe_ms + 500,
                    VenueId::BINANCE_FUTURES,
                )
                .await?;
            for bar in tail_bars {
                if let Some(bar) = filter_dedup_kline_bar(&mut seen, bar) {
                    emitted_bars.push(bar);
                }
            }
            let last_catchup_open_ms = emitted_bars
                .last()
                .map(|b| b.open_time / 1_000)
                .ok_or_else(|| HftError::Parse("empty Binance tail catchup".to_string()))?;

            let mut ws_replayed_emitted = 0usize;
            for replay_ms in [last_warmup_open_ms, last_catchup_open_ms] {
                let mut raw = Self::build_kline_ws_json(
                    replay_ms,
                    [
                        "95000.1",
                        "95010.2",
                        "94990.0",
                        "95005.5",
                        "10.25",
                        "973806.375",
                    ],
                    true,
                )
                .into_bytes();
                if let Some(MarketEvent::Bar(bar)) = parse_received_stream_frame(
                    &mut raw,
                    VenueId::BINANCE_FUTURES,
                    Some((replay_ms + MINUTE_MS) * 1_000),
                )? {
                    if filter_dedup_kline_bar(&mut seen, bar).is_some() {
                        ws_replayed_emitted += 1;
                    }
                }
            }

            let mut ws_live_next_emitted = 0usize;
            let mut next_raw = Self::build_kline_ws_json(
                post_subscribe_ms,
                [
                    "95010.0", "95020.0", "95005.0", "95015.0", "8.5", "807627.5",
                ],
                true,
            )
            .into_bytes();
            if let Some(MarketEvent::Bar(bar)) = parse_received_stream_frame(
                &mut next_raw,
                VenueId::BINANCE_FUTURES,
                Some((post_subscribe_ms + MINUTE_MS) * 1_000),
            )? {
                if filter_dedup_kline_bar(&mut seen, bar).is_some() {
                    ws_live_next_emitted += 1;
                }
            }

            let http_request_count = server.requests_served();
            Ok(WarmupRunOutcome {
                emitted_bars,
                ws_replayed_emitted,
                ws_live_next_emitted,
                http_request_count,
            })
        }

        async fn run_reconnect_and_stale_generation_drop(
            &mut self,
        ) -> HftResult<ReconnectRecoveryOutcome> {
            let (mux, mut stream) = BinanceGenerationStream::channel(4, VenueId::BINANCE_FUTURES);
            let gen1 = mux.current_generation();
            let quotes = self.sample_quotes();
            let stale_event = self.feed_bbo_fixture(quotes[0])?.pop().unwrap();
            mux.try_send(gen1, TrackedMarketEvent::new(stale_event))
                .expect("queue pre-disconnect gen1 quote");

            let gen2 = mux.invalidate("simulated Binance reconnect".to_string(), None, false);
            assert!(gen2 > gen1);

            let fresh_event = self.feed_bbo_fixture(quotes[1])?.pop().unwrap();
            mux.try_send(gen2, TrackedMarketEvent::new(fresh_event))
                .expect("queue post-reconnect gen2 quote");
            drop(mux);

            let mut events = Vec::new();
            while let Some(item) = stream.next().await {
                events.push(item?.event);
            }
            let dropped_stale_confirmed = events.iter().all(|ev| match ev {
                MarketEvent::Quote(q) => q.sequence != quotes[0].seq,
                _ => true,
            });
            Ok(ReconnectRecoveryOutcome {
                events,
                dropped_stale_confirmed,
            })
        }

        fn parse_precision_fixture(&self) -> HftResult<InstrumentPrecision> {
            let parsed = parse_usdm_exchange_info_precisions(
                BINANCE_USDM_PRECISION_FIXTURE,
                &[Symbol::new("BTCUSDT")],
            )?;
            parsed[0]
                .to_instrument_precision()
                .map_err(|err| HftError::Parse(err.to_string()))
        }
    }
}

#[cfg(feature = "adapter-polymarket-data")]
mod polymarket_driver {
    use super::*;
    use adapter_polymarket_data::PolymarketFrameProcessor;
    use hft_core::{HftError, LotQty, LotSize, Symbol, TickPrice, TickSize};

    const POLYMARKET_TOKEN_ID: &str = "12345678901234567890";
    const POLYMARKET_MARKET_HEX: &str =
        "0x0000000000000000000000000000000000000000000000000000000000000000";

    pub(super) struct PolymarketClobQuoteDriver {
        processor: PolymarketFrameProcessor,
    }

    impl PolymarketClobQuoteDriver {
        pub(super) fn new() -> Self {
            Self {
                processor: PolymarketFrameProcessor::new(&[Symbol::new(POLYMARKET_TOKEN_ID)])
                    .expect("valid canonical Polymarket token ID"),
            }
        }

        fn build_book_json(fixture: QuoteFixture<'_>, ts_ms: u64) -> String {
            format!(
                r#"{{"event_type":"book","asset_id":"{POLYMARKET_TOKEN_ID}","market":"{POLYMARKET_MARKET_HEX}","timestamp":"{ts_ms}","hash":"hash-{seq}","bids":[{{"price":"0.10","size":"5"}},{{"price":"{bid}","size":"{bid_qty}"}}],"asks":[{{"price":"0.90","size":"7"}},{{"price":"{ask}","size":"{ask_qty}"}}]}}"#,
                seq = fixture.seq,
                bid = fixture.bid,
                bid_qty = fixture.bid_qty,
                ask = fixture.ask,
                ask_qty = fixture.ask_qty,
            )
        }
    }

    #[async_trait]
    impl VenueQuoteContractDriver for PolymarketClobQuoteDriver {
        fn venue_id(&self) -> VenueId {
            VenueId::POLYMARKET
        }

        fn capabilities(&self) -> VenueQuoteCapabilities {
            VenueQuoteCapabilities {
                supports_top_of_book_quote: false,
                supports_kline_1m_warmup: false,
                supports_static_precision_parser: false,
                price_bounds: Some((Decimal::ZERO, Decimal::ONE)),
            }
        }

        fn sample_quotes(&self) -> [QuoteFixture<'static>; 2] {
            [
                QuoteFixture {
                    bid: "0.48",
                    bid_qty: "125.500000",
                    ask: "0.52",
                    ask_qty: "210.250000",
                    seq: 1,
                    received_at_unix_us: 1_765_152_000_111_000,
                },
                QuoteFixture {
                    bid: "0.49",
                    bid_qty: "140.000000",
                    ask: "0.51",
                    ask_qty: "180.750000",
                    seq: 2,
                    received_at_unix_us: 1_765_152_000_222_000,
                },
            ]
        }

        fn invalid_crossed_quote(&self) -> QuoteFixture<'static> {
            QuoteFixture {
                bid: "0.55",
                bid_qty: "10",
                ask: "0.50",
                ask_qty: "10",
                seq: 3,
                received_at_unix_us: 1_765_152_000_333_000,
            }
        }

        fn invalid_zero_qty_quote(&self) -> QuoteFixture<'static> {
            QuoteFixture {
                bid: "0.48",
                bid_qty: "0",
                ask: "0.52",
                ask_qty: "10",
                seq: 4,
                received_at_unix_us: 1_765_152_000_444_000,
            }
        }

        fn sample_precision_wire_values(&self) -> (&'static str, &'static str, &'static str) {
            ("0.48", "12.345678", "0.485")
        }

        fn expected_warmup_http_requests(&self) -> usize {
            0
        }

        fn feed_bbo_fixture(&mut self, fixture: QuoteFixture<'_>) -> HftResult<Vec<MarketEvent>> {
            let ts_ms = 1_765_152_000_000 + fixture.seq * 1_000;
            let json = Self::build_book_json(fixture, ts_ms);
            self.processor
                .process_text(&json, Some(fixture.received_at_unix_us))
        }

        fn feed_kline_1m_fixture(
            &mut self,
            _open_ms: u64,
            _ohlcv_quote: [&str; 6],
            _confirmed: bool,
            _received_at_unix_us: u64,
        ) -> HftResult<Vec<MarketEvent>> {
            Ok(Vec::new())
        }

        async fn run_warmup_and_tail_catchup_mock(
            &self,
            _total_bars: usize,
            _crossed_minutes: u64,
        ) -> HftResult<WarmupRunOutcome> {
            Err(HftError::Config(
                "Polymarket CLOB does not support 1m kline warmup".to_string(),
            ))
        }

        async fn run_reconnect_and_stale_generation_drop(
            &mut self,
        ) -> HftResult<ReconnectRecoveryOutcome> {
            let mut proc = PolymarketFrameProcessor::new(&[Symbol::new(POLYMARKET_TOKEN_ID)])?;
            let quotes = self.sample_quotes();
            let gen1 = proc.generation();
            let snap1 = Self::build_book_json(quotes[0], 1_765_152_001_000);
            let initial = proc.process_text_for_generation(
                gen1,
                &snap1,
                Some(quotes[0].received_at_unix_us),
            )?;
            assert!(matches!(initial.as_slice(), [MarketEvent::Snapshot(_)]));

            let disconnect = proc.on_disconnect("simulated Polymarket reconnect");
            let gen2 = proc.generation();
            assert!(gen2 > gen1);

            // Stale gen1 frame queued before disconnect is dropped.
            let stale_delta = format!(
                r#"{{"event_type":"price_change","market":"{POLYMARKET_MARKET_HEX}","timestamp":"1765152001500","price_changes":[{{"asset_id":"{POLYMARKET_TOKEN_ID}","price":"0.47","size":"20","side":"BUY","best_bid":"0.48","best_ask":"0.52"}}]}}"#
            );
            let stale_emitted =
                proc.process_text_for_generation(gen1, &stale_delta, Some(1_765_152_001_500_000))?;
            let dropped_stale_confirmed = stale_emitted.is_empty();

            // Fresh gen2 snapshot resumes cleanly.
            let snap2 = Self::build_book_json(quotes[1], 1_765_152_002_000);
            let mut events = vec![disconnect];
            events.extend(proc.process_text_for_generation(
                gen2,
                &snap2,
                Some(quotes[1].received_at_unix_us),
            )?);

            Ok(ReconnectRecoveryOutcome {
                events,
                dropped_stale_confirmed,
            })
        }

        fn parse_precision_fixture(&self) -> HftResult<InstrumentPrecision> {
            // Polymarket binary outcome CLOB precision: 0.01 tick, 1e-6 USDC share lot, [0, 1] bounds.
            let tick_size =
                TickSize::from_str_exact("0.01").map_err(|err| HftError::Parse(err.to_string()))?;
            let lot_size = LotSize::from_str_exact("0.000001")
                .map_err(|err| HftError::Parse(err.to_string()))?;
            InstrumentPrecision::new(
                tick_size,
                lot_size,
                LotQty::ZERO,
                None,
                Decimal::ZERO,
                Some((TickPrice::ZERO, TickPrice::from_ticks(100))),
            )
            .map_err(|err| HftError::Parse(err.to_string()))
        }
    }

    pub(super) fn assert_polymarket_missing_size_invalidation_and_bounds() {
        let mut proc = PolymarketFrameProcessor::new(&[Symbol::new(POLYMARKET_TOKEN_ID)])
            .expect("valid token id");
        let missing_size = format!(
            r#"{{"event_type":"price_change","market":"{POLYMARKET_MARKET_HEX}","timestamp":"1765152001000","price_changes":[{{"asset_id":"{POLYMARKET_TOKEN_ID}","price":"0.48","side":"BUY","best_bid":"0.48","best_ask":"0.52"}}]}}"#
        );
        let events = proc
            .process_text(&missing_size, Some(1_765_152_001_000_000))
            .expect("missing size emits Disconnect");
        assert!(matches!(
            events.as_slice(),
            [MarketEvent::Disconnect {
                source_venue: Some(VenueId::POLYMARKET),
                ..
            }]
        ));

        let out_of_bounds = format!(
            r#"{{"event_type":"book","asset_id":"{POLYMARKET_TOKEN_ID}","market":"{POLYMARKET_MARKET_HEX}","timestamp":"1765152002000","bids":[{{"price":"0.48","size":"10"}}],"asks":[{{"price":"1.05","size":"10"}}]}}"#
        );
        assert!(
            proc.process_text(&out_of_bounds, Some(1_765_152_002_000_000))
                .is_err(),
            "Polymarket ask > 1.00 must be rejected fail-closed"
        );
    }
}

fn enabled_drivers() -> Vec<Box<dyn VenueQuoteContractDriver>> {
    vec![
        #[cfg(feature = "adapter-bybit-data")]
        Box::new(bybit_driver::BybitLinearQuoteDriver::new()),
        #[cfg(feature = "adapter-binance-data")]
        Box::new(binance_driver::BinanceUsdmQuoteDriver::new()),
        #[cfg(feature = "adapter-polymarket-data")]
        Box::new(polymarket_driver::PolymarketClobQuoteDriver::new()),
    ]
}

fn extract_top_of_book(
    event: &MarketEvent,
    expects_quote_event: bool,
) -> (
    BookLevel,
    BookLevel,
    u64,
    Option<VenueId>,
    Option<LocalReceiveTimestamp>,
) {
    if expects_quote_event {
        let MarketEvent::Quote(quote) = event else {
            panic!("expected MarketEvent::Quote, got {event:?}");
        };
        (
            quote.bid.clone(),
            quote.ask.clone(),
            quote.sequence,
            quote.source_venue,
            quote.timestamps.local_receive,
        )
    } else {
        let MarketEvent::Snapshot(snapshot) = event else {
            panic!("expected MarketEvent::Snapshot, got {event:?}");
        };
        assert!(
            snapshot.bids.windows(2).all(|w| w[0].price > w[1].price),
            "snapshot bids must be sorted descending"
        );
        assert!(
            snapshot.asks.windows(2).all(|w| w[0].price < w[1].price),
            "snapshot asks must be sorted ascending"
        );
        assert!(
            snapshot.provider_identity.is_some(),
            "Polymarket snapshot must carry provider_identity"
        );
        (
            snapshot.bids.first().expect("non-empty bids").clone(),
            snapshot.asks.first().expect("non-empty asks").clone(),
            snapshot.sequence,
            snapshot.source_venue,
            snapshot.timestamps.local_receive,
        )
    }
}

fn assert_rejected_or_invalidated(
    result: HftResult<Vec<MarketEvent>>,
    expected_venue: VenueId,
    label: &str,
) {
    match result {
        Err(_) => {}
        Ok(events) => {
            assert!(
                events.iter().any(|ev| matches!(
                    ev,
                    MarketEvent::Disconnect {
                        source_venue: Some(venue),
                        ..
                    } if *venue == expected_venue
                )),
                "{label} for {expected_venue} must either return Err or emit Disconnect, got {events:?}"
            );
        }
    }
}

#[test]
fn contract_1_isomorphic_bbo_and_snapshot_invariant() {
    for mut driver in enabled_drivers() {
        let venue = driver.venue_id();
        let caps = driver.capabilities();
        let [q1, q2] = driver.sample_quotes();

        let events1 = driver
            .feed_bbo_fixture(q1)
            .unwrap_or_else(|err| panic!("{venue} valid quote #1 failed: {err}"));
        assert_eq!(events1.len(), 1, "{venue} quote #1 must emit 1 event");
        let (bid1, ask1, seq1, src1, recv1) =
            extract_top_of_book(&events1[0], caps.supports_top_of_book_quote);

        let events2 = driver
            .feed_bbo_fixture(q2)
            .unwrap_or_else(|err| panic!("{venue} valid quote #2 failed: {err}"));
        assert_eq!(events2.len(), 1, "{venue} quote #2 must emit 1 event");
        let (bid2, ask2, seq2, src2, recv2) =
            extract_top_of_book(&events2[0], caps.supports_top_of_book_quote);

        for (fixture, bid, ask, seq, src, recv) in [
            (q1, bid1, ask1, seq1, src1, recv1),
            (q2, bid2, ask2, seq2, src2, recv2),
        ] {
            assert_eq!(seq, fixture.seq, "{venue}: sequence must match fixture");
            assert!(bid.price < ask.price, "{venue}: bid must be < ask");
            assert!(
                bid.quantity > Quantity::zero(),
                "{venue}: bid qty must be > 0"
            );
            assert!(
                ask.quantity > Quantity::zero(),
                "{venue}: ask qty must be > 0"
            );
            assert_eq!(bid.price, Price::from_str(fixture.bid).unwrap());
            assert_eq!(bid.quantity, Quantity::from_str(fixture.bid_qty).unwrap());
            assert_eq!(ask.price, Price::from_str(fixture.ask).unwrap());
            assert_eq!(ask.quantity, Quantity::from_str(fixture.ask_qty).unwrap());
            assert_eq!(src, Some(venue));
            assert_eq!(
                recv,
                Some(LocalReceiveTimestamp::new(fixture.received_at_unix_us))
            );
            if let Some((min_p, max_p)) = caps.price_bounds {
                assert!(bid.price.0 >= min_p && bid.price.0 <= max_p);
                assert!(ask.price.0 >= min_p && ask.price.0 <= max_p);
            }
        }
        assert!(
            seq2 > seq1,
            "{venue}: sequence must be strictly monotonic ({seq1} -> {seq2})"
        );

        let crossed = driver.invalid_crossed_quote();
        assert_rejected_or_invalidated(driver.feed_bbo_fixture(crossed), venue, "crossed frame");

        let zero_qty = driver.invalid_zero_qty_quote();
        assert_rejected_or_invalidated(driver.feed_bbo_fixture(zero_qty), venue, "zero-qty frame");
    }

    #[cfg(feature = "adapter-polymarket-data")]
    polymarket_driver::assert_polymarket_missing_size_invalidation_and_bounds();
}

#[test]
fn contract_2_confirmed_1m_bar_isomorphism() {
    let open_ms: u64 = 1_765_152_000_000;
    let received_us: u64 = 1_765_152_060_123_456;
    let ohlcv_quote = [
        "95123.1",
        "95200.5",
        "95010.2",
        "95180.7",
        "12.345",
        "1174821.12345",
    ];

    for mut driver in enabled_drivers() {
        let venue = driver.venue_id();
        if !driver.capabilities().supports_kline_1m_warmup {
            continue;
        }

        let unconfirmed = driver
            .feed_kline_1m_fixture(open_ms, ohlcv_quote, false, received_us)
            .unwrap_or_else(|err| panic!("{venue} unconfirmed 1m bar failed: {err}"));
        assert!(
            unconfirmed.is_empty(),
            "{venue}: unconfirmed 1m bar must emit 0 events"
        );

        let confirmed = driver
            .feed_kline_1m_fixture(open_ms, ohlcv_quote, true, received_us)
            .unwrap_or_else(|err| panic!("{venue} confirmed 1m bar failed: {err}"));
        let [MarketEvent::Bar(bar)] = confirmed.as_slice() else {
            panic!("{venue}: confirmed 1m bar must emit exactly 1 MarketEvent::Bar");
        };

        assert_eq!(bar.interval_ms, 60_000);
        assert_eq!(bar.open_time, open_ms * 1_000);
        assert_eq!(bar.close_time, bar.open_time + 60_000_000);
        assert_eq!(bar.open, Price::from_str(ohlcv_quote[0]).unwrap());
        assert_eq!(bar.high, Price::from_str(ohlcv_quote[1]).unwrap());
        assert_eq!(bar.low, Price::from_str(ohlcv_quote[2]).unwrap());
        assert_eq!(bar.close, Price::from_str(ohlcv_quote[3]).unwrap());
        assert_eq!(bar.volume, Quantity::from_str(ohlcv_quote[4]).unwrap());
        let expected_quote_volume = Decimal::from_str(ohlcv_quote[5]).unwrap();
        assert!(expected_quote_volume >= Decimal::ZERO);
        assert_eq!(bar.quote_volume, Some(expected_quote_volume));
        assert_eq!(bar.source_venue, Some(venue));
        assert_eq!(
            bar.timestamps.local_receive,
            Some(LocalReceiveTimestamp::new(received_us))
        );
    }
}

#[tokio::test]
async fn contract_3_warmup_1500_bars_utc_minute_tail_catchup_and_ws_dedup() {
    let total_bars = 1_500usize;
    let crossed_minutes = 2u64;

    for driver in enabled_drivers() {
        let venue = driver.venue_id();
        if !driver.capabilities().supports_kline_1m_warmup {
            continue;
        }

        let outcome = driver
            .run_warmup_and_tail_catchup_mock(total_bars, crossed_minutes)
            .await
            .unwrap_or_else(|err| panic!("{venue} warmup + tail catch-up failed: {err}"));

        assert_eq!(
            outcome.http_request_count,
            driver.expected_warmup_http_requests(),
            "{venue}: unexpected REST pagination request count"
        );
        assert_eq!(
            outcome.emitted_bars.len(),
            total_bars + crossed_minutes as usize,
            "{venue}: must emit exactly 1500 + crossed_minutes bars"
        );
        assert_eq!(
            outcome.ws_replayed_emitted, 0,
            "{venue}: WS replay of warmup/catchup minutes must emit 0 duplicates"
        );
        assert_eq!(
            outcome.ws_live_next_emitted, 1,
            "{venue}: next live WS minute after catch-up must be emitted once"
        );

        for (idx, bar) in outcome.emitted_bars.iter().enumerate() {
            assert_eq!(bar.interval_ms, 60_000);
            assert_eq!(bar.close_time, bar.open_time + 60_000_000);
            assert_eq!(bar.source_venue, Some(venue));
            let qv = bar
                .quote_volume
                .expect("warmup/catchup bar must carry quote_volume");
            assert!(qv >= Decimal::ZERO);
            if idx > 0 {
                let step = bar.open_time - outcome.emitted_bars[idx - 1].open_time;
                assert_eq!(
                    step, 60_000_000,
                    "{venue}: bar #{idx} open_time must advance by exactly 60_000_000 us"
                );
            }
        }
    }
}

#[tokio::test]
async fn contract_4_reconnect_recovery_and_stale_generation_drop() {
    for mut driver in enabled_drivers() {
        let venue = driver.venue_id();
        let caps = driver.capabilities();

        let outcome = driver
            .run_reconnect_and_stale_generation_drop()
            .await
            .unwrap_or_else(|err| panic!("{venue} reconnect recovery failed: {err}"));

        assert!(
            outcome.dropped_stale_confirmed,
            "{venue}: pre-disconnect stale generation frame must be dropped"
        );
        assert_eq!(
            outcome.events.len(),
            2,
            "{venue}: expected Disconnect followed by fresh post-reconnect quote/snapshot"
        );
        assert!(
            matches!(
                &outcome.events[0],
                MarketEvent::Disconnect {
                    source_venue: Some(src),
                    ..
                } if *src == venue
            ),
            "{venue}: first event must be Disconnect for {venue}, got {:?}",
            outcome.events[0]
        );

        let (bid, ask, _seq, src, _recv) =
            extract_top_of_book(&outcome.events[1], caps.supports_top_of_book_quote);
        assert_eq!(src, Some(venue));
        assert!(bid.price < ask.price);
        assert!(bid.quantity > Quantity::zero());
        assert!(ask.quantity > Quantity::zero());
    }
}

#[test]
fn contract_5_instrument_precision_quantization_and_zero_drift() {
    for driver in enabled_drivers() {
        let venue = driver.venue_id();
        let caps = driver.capabilities();
        let precision = driver
            .parse_precision_fixture()
            .unwrap_or_else(|err| panic!("{venue} precision fixture failed: {err}"));
        precision
            .validate()
            .unwrap_or_else(|err| panic!("{venue} InstrumentPrecision invalid: {err}"));

        let (valid_price_str, valid_qty_str, off_tick_price_str) =
            driver.sample_precision_wire_values();

        let ticks = precision
            .parse_price_str(valid_price_str, RoundingMode::Exact)
            .unwrap_or_else(|err| panic!("{venue} on-tick price failed: {err}"));
        let round_trip_price = precision
            .price_to_decimal(ticks)
            .expect("tick price round-trip");
        assert_eq!(
            round_trip_price,
            Decimal::from_str(valid_price_str).unwrap().normalize(),
            "{venue}: zero-drift price round-trip violated"
        );

        let lots = precision
            .parse_qty_str(valid_qty_str, RoundingMode::Exact)
            .unwrap_or_else(|err| panic!("{venue} on-step qty failed: {err}"));
        let round_trip_qty = precision.qty_to_decimal(lots).expect("lot qty round-trip");
        assert_eq!(
            round_trip_qty,
            Decimal::from_str(valid_qty_str).unwrap().normalize(),
            "{venue}: zero-drift qty round-trip violated"
        );

        assert!(
            matches!(
                precision.parse_price_str(off_tick_price_str, RoundingMode::Exact),
                Err(PrecisionError::NotOnStep { .. })
            ),
            "{venue}: off-tick price {off_tick_price_str} must fail under RoundingMode::Exact"
        );

        if let Some((min_bound, max_bound)) = caps.price_bounds {
            assert!(
                precision.price_bounds.is_some(),
                "{venue}: bounded venue precision must enforce price_bounds"
            );
            assert!(precision
                .quantize_price(min_bound, RoundingMode::Exact)
                .is_ok());
            assert!(precision
                .quantize_price(max_bound, RoundingMode::Exact)
                .is_ok());
            assert!(matches!(
                precision
                    .quantize_price(min_bound - precision.tick_size.exact(), RoundingMode::Exact),
                Err(PrecisionError::PriceOutOfBounds { .. })
            ));
            assert!(matches!(
                precision
                    .quantize_price(max_bound + precision.tick_size.exact(), RoundingMode::Exact),
                Err(PrecisionError::PriceOutOfBounds { .. })
            ));
        }
    }
}

#[test]
fn contract_6_feature_gate_isolation_and_driver_inventory() {
    let drivers = enabled_drivers();
    let venues: Vec<VenueId> = drivers.iter().map(|d| d.venue_id()).collect();

    assert_eq!(
        venues.contains(&VenueId::BYBIT_LINEAR),
        cfg!(feature = "adapter-bybit-data")
    );
    assert_eq!(
        venues.contains(&VenueId::BINANCE_FUTURES),
        cfg!(feature = "adapter-binance-data")
    );
    assert_eq!(
        venues.contains(&VenueId::POLYMARKET),
        cfg!(feature = "adapter-polymarket-data")
    );

    for driver in &drivers {
        let caps = driver.capabilities();
        match driver.venue_id() {
            VenueId::BYBIT_LINEAR | VenueId::BINANCE_FUTURES => {
                assert!(caps.supports_top_of_book_quote);
                assert!(caps.supports_kline_1m_warmup);
                assert!(caps.supports_static_precision_parser);
                assert_eq!(caps.price_bounds, None);
            }
            VenueId::POLYMARKET => {
                assert!(!caps.supports_top_of_book_quote);
                assert!(!caps.supports_kline_1m_warmup);
                assert!(!caps.supports_static_precision_parser);
                assert_eq!(caps.price_bounds, Some((Decimal::ZERO, Decimal::ONE)));
            }
            other => panic!("unexpected venue in multi-venue quote contract suite: {other}"),
        }
    }
}
