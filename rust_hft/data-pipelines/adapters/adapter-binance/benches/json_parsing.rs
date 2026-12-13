//! JSON 解析性能基準測試
//!
//! 比較 serde_json 和 simd-json 的解析性能
//!
//! 運行方式：
//! ```bash
//! # 測試默認 (serde_json)
//! cargo bench --bench json_parsing
//!
//! # 測試 SIMD (simd-json)
//! cargo bench --bench json_parsing --features json-simd
//! ```

use criterion::{black_box, criterion_group, criterion_main, BatchSize, Criterion, Throughput};
use data_adapter_binance::MessageConverter;
use hft_core::VenueId;

const SPOT_VENUE: VenueId = VenueId::BINANCE;

/// 真實的 Binance 深度更新消息樣本
const DEPTH_UPDATE_JSON: &str = r#"{
    "e": "depthUpdate",
    "E": 1721810005123,
    "s": "BTCUSDT",
    "U": 1000000,
    "u": 1000001,
    "b": [
        ["67188.10", "0.12345"],
        ["67187.50", "0.23456"],
        ["67187.00", "0.34567"],
        ["67186.50", "0.45678"],
        ["67186.00", "0.56789"]
    ],
    "a": [
        ["67189.50", "0.25000"],
        ["67190.00", "0.35000"],
        ["67190.50", "0.45000"],
        ["67191.00", "0.55000"],
        ["67191.50", "0.65000"]
    ]
}"#;

/// 真實的 Binance 交易事件樣本
const TRADE_EVENT_JSON: &str = r#"{
    "e": "trade",
    "E": 1721810005321,
    "s": "BTCUSDT",
    "t": 12345678,
    "p": "67188.40",
    "q": "0.02134",
    "b": 1111111,
    "a": 2222222,
    "T": 1721810005345,
    "m": false,
    "M": false
}"#;

/// 真實的 Binance K線事件樣本
const KLINE_EVENT_JSON: &str = r#"{
    "e": "kline",
    "E": 1721810005567,
    "s": "ETHUSDT",
    "k": {
        "t": 1721810000000,
        "T": 1721810059999,
        "s": "ETHUSDT",
        "i": "1m",
        "f": 100000,
        "L": 100099,
        "o": "3456.78",
        "c": "3457.89",
        "h": "3458.90",
        "l": "3455.67",
        "v": "123.456",
        "n": 100,
        "x": false,
        "q": "427890.12",
        "V": "61.728",
        "Q": "213445.06",
        "B": "0"
    }
}"#;

const BOOK_TICKER_COMBINED_JSON: &[u8] = br#"{"stream":"btcusdt@bookTicker","data":{"u":400900217,"s":"BTCUSDT","b":"67188.10","B":"31.21000000","a":"67188.20","A":"40.66000000"}}"#;

/// 基準測試：解析深度更新消息
fn bench_parse_depth_update(c: &mut Criterion) {
    let mut group = c.benchmark_group("parse_depth_update");
    group.throughput(Throughput::Bytes(DEPTH_UPDATE_JSON.len() as u64));

    group.bench_function("parse", |b| {
        b.iter(|| {
            let result =
                MessageConverter::parse_stream_message(black_box(DEPTH_UPDATE_JSON), SPOT_VENUE);
            black_box(result)
        })
    });

    group.finish();
}

/// 基準測試：解析交易事件消息
fn bench_parse_trade_event(c: &mut Criterion) {
    let mut group = c.benchmark_group("parse_trade_event");
    group.throughput(Throughput::Bytes(TRADE_EVENT_JSON.len() as u64));

    group.bench_function("parse", |b| {
        b.iter(|| {
            let result =
                MessageConverter::parse_stream_message(black_box(TRADE_EVENT_JSON), SPOT_VENUE);
            black_box(result)
        })
    });

    group.finish();
}

/// 基準測試：解析 K線事件消息
fn bench_parse_kline_event(c: &mut Criterion) {
    let mut group = c.benchmark_group("parse_kline_event");
    group.throughput(Throughput::Bytes(KLINE_EVENT_JSON.len() as u64));

    group.bench_function("parse", |b| {
        b.iter(|| {
            let result =
                MessageConverter::parse_stream_message(black_box(KLINE_EVENT_JSON), SPOT_VENUE);
            black_box(result)
        })
    });

    group.finish();
}

/// 基準測試：批量解析混合消息
fn bench_parse_mixed_batch(c: &mut Criterion) {
    let messages = vec![DEPTH_UPDATE_JSON, TRADE_EVENT_JSON, KLINE_EVENT_JSON];
    let total_bytes: usize = messages.iter().map(|m| m.len()).sum();

    let mut group = c.benchmark_group("parse_mixed_batch");
    group.throughput(Throughput::Bytes(total_bytes as u64));

    group.bench_function("parse_all", |b| {
        b.iter(|| {
            for msg in &messages {
                let result = MessageConverter::parse_stream_message(black_box(msg), SPOT_VENUE);
                let _ = black_box(result);
            }
        })
    });

    group.finish();
}

fn bench_parse_realtime_book_ticker(c: &mut Criterion) {
    let mut group = c.benchmark_group("parse_realtime_book_ticker");
    group.throughput(Throughput::Bytes(BOOK_TICKER_COMBINED_JSON.len() as u64));

    group.bench_function("mutable_combined_frame", |b| {
        b.iter_batched_ref(
            || BOOK_TICKER_COMBINED_JSON.to_vec(),
            |frame| {
                let result =
                    MessageConverter::parse_stream_message_bytes(black_box(frame), SPOT_VENUE);
                let _ = black_box(result);
            },
            BatchSize::SmallInput,
        )
    });

    group.finish();
}

fn bench_parse_sbe_streams(c: &mut Criterion) {
    use data_adapter_binance::sbe::{decode_sbe_frame_into, wire_codec};

    let bba_frame = wire_codec::encode_best_bid_ask(&wire_codec::BestBidAskSbeFrame {
        event_time_us: 1_721_810_005_331_000,
        book_update_id: 400_900_217,
        price_exp: -2,
        qty_exp: -8,
        bid_price_m: 6_718_810,
        bid_qty_m: 3_121_000_000,
        ask_price_m: 6_718_820,
        ask_qty_m: 4_066_000_000,
        symbol: "BTCUSDT",
    });
    let depth_diff_frame = wire_codec::encode_depth_diff(&wire_codec::DepthDiffSbeFrame {
        event_time_us: 1_721_810_005_123_000,
        first_update_id: 1_000_000,
        last_update_id: 1_000_001,
        price_exp: -2,
        qty_exp: -5,
        bids: &[
            (6_718_810, 12_345),
            (6_718_750, 23_456),
            (6_718_700, 34_567),
            (6_718_650, 45_678),
            (6_718_600, 56_789),
        ],
        asks: &[
            (6_718_950, 25_000),
            (6_719_000, 35_000),
            (6_719_050, 45_000),
            (6_719_100, 55_000),
            (6_719_150, 65_000),
        ],
        symbol: "BTCUSDT",
    });
    let trade_frame = wire_codec::encode_trades(
        1_721_810_005_321_000,
        1_721_810_005_345_000,
        -2,
        -5,
        &[(12_345_678, 6_718_840, 2_134, false)],
        "BTCUSDT",
    );

    let mut group = c.benchmark_group("parse_sbe_binary");
    let mut out = Vec::with_capacity(4);

    group.throughput(Throughput::Bytes(bba_frame.len() as u64));
    group.bench_function("best_bid_ask", |b| {
        b.iter(|| {
            out.clear();
            let res = decode_sbe_frame_into(
                black_box(&bba_frame),
                SPOT_VENUE,
                Some(1_721_810_005_331_050),
                &mut out,
            );
            let _ = black_box(res);
            black_box(out.len());
        })
    });

    group.throughput(Throughput::Bytes(depth_diff_frame.len() as u64));
    group.bench_function("depth_diff_5x5", |b| {
        b.iter(|| {
            out.clear();
            let res = decode_sbe_frame_into(
                black_box(&depth_diff_frame),
                SPOT_VENUE,
                Some(1_721_810_005_123_050),
                &mut out,
            );
            let _ = black_box(res);
            black_box(out.len());
        })
    });

    group.throughput(Throughput::Bytes(trade_frame.len() as u64));
    group.bench_function("trade_single", |b| {
        b.iter(|| {
            out.clear();
            let res = decode_sbe_frame_into(
                black_box(&trade_frame),
                SPOT_VENUE,
                Some(1_721_810_005_345_050),
                &mut out,
            );
            let _ = black_box(res);
            black_box(out.len());
        })
    });

    group.finish();
}

criterion_group!(
    benches,
    bench_parse_depth_update,
    bench_parse_trade_event,
    bench_parse_kline_event,
    bench_parse_mixed_batch,
    bench_parse_realtime_book_ticker,
    bench_parse_sbe_streams
);
criterion_main!(benches);
