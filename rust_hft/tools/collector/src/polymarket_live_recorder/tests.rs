use std::fs::{self, File};
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Duration, TimeZone, Utc};
use polymarket_tape_contract::{
    tape_seal_path, POLYMARKET_MARKET_TAPE_DATASET, POLYMARKET_MARKET_TAPE_QUOTE_DEPTH_LEVELS,
    POLYMARKET_MARKET_TAPE_QUOTE_SAMPLE_MS,
};
use rust_decimal::Decimal;
use serde_json::{json, Value};
use tokio::sync::broadcast;

use super::binance::{market_updates_from_canonical_book, market_updates_from_canonical_trade};
use super::config::{MarketDataSource, RecorderConfig};
use super::reference_prices::{
    infer_pyth_asset_class, market_symbol_to_binance_symbol, market_symbol_to_chainlink_symbol,
    market_symbol_to_polybolt_crypto_symbol, new_reference_price_registry,
    parse_chainlink_twap_price, polybolt_crypto_symbol_to_chainlink_symbol, upsert_reference_price,
    ReferenceAssetClass, ReferencePriceKey, ReferencePriceSnapshot, ReferencePriceSource,
};
use super::rtds::{
    crypto_twap_subscription, equity_price_subscription, parse_crypto_twap_envelope,
    parse_equity_price_envelope, parse_polybolt_frames, polybolt_auth_payload, PolyBoltCredentials,
    PolyBoltFrame,
};
use super::scanner::{discover_crypto_markets, infer_crypto_strategy_symbol, GammaMarket};
use super::tape::{
    LagPolicy, LiveFeed, RecordedFeed, RecordedFeedError, RecordedGap, RecordedTapeRecord,
    RecordingFeed, RecordingKind, RecordingLimits, RecordingPolicy,
};
use super::types::{is_valid_u256_decimal, normalize_token_id, BookLevel, Feed, MarketUpdate};
use crate::polymarket_upload::{
    matching_tape_seal_manifest_for_test, scan_market_tape_manifest_for_test,
};

fn rotated_tapes_for(active: &Path) -> Vec<PathBuf> {
    let parent = active.parent().expect("active tape parent");
    let stem = active
        .file_stem()
        .and_then(|value| value.to_str())
        .expect("active tape stem");
    let prefix = format!("{stem}.");
    let mut rotated = fs::read_dir(parent)
        .expect("read spool dir")
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| {
            path != active
                && path
                    .file_name()
                    .and_then(|value| value.to_str())
                    .is_some_and(|name| name.starts_with(&prefix) && name.ends_with(".ndjson"))
        })
        .collect::<Vec<_>>();
    rotated.sort();
    rotated
}

fn dec(value: &str) -> Decimal {
    value.parse().expect("valid decimal literal")
}

struct VecFeed(std::collections::VecDeque<MarketUpdate>);

impl VecFeed {
    fn new(updates: Vec<MarketUpdate>) -> Self {
        Self(updates.into())
    }
}

#[async_trait]
impl Feed for VecFeed {
    async fn next(&mut self) -> Option<MarketUpdate> {
        self.0.pop_front()
    }
}

#[test]
fn parses_production_polymarket_market_tape_toml() {
    let manifest_dir = PathBuf::from(
        std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR set by cargo test"),
    );
    let prod_config_path =
        manifest_dir.join("../../../deployment/aliyun/polymarket-market-tape.toml");
    let config = RecorderConfig::from_file(&prod_config_path).expect("load production TOML");
    config
        .validate(true)
        .expect("production config must validate with --dry-run");
    assert!(
        config.validate(false).is_err(),
        "recorder must fail closed without --dry-run"
    );
    assert_eq!(
        config.runtime.market_data_source,
        MarketDataSource::ExternalDirect
    );
    assert_eq!(config.feed_broadcast_capacity(), 32_768);
    assert_eq!(config.feed_lag_policy(), LagPolicy::SkipAndContinue);
    assert_eq!(
        config.record_market_updates_path(),
        Some(Path::new(
            "/data/monday/spool/polymarket/market-updates.ndjson"
        ))
    );
    let policy = config.recording_policy();
    assert_eq!(policy.rotate_seconds, Some(3600));
    assert_eq!(policy.limits.max_bytes, Some(4_294_967_296));
    assert!(policy.rotate_on_limit);
    assert!(policy.event_scoped_quotes);
    assert_eq!(policy.quote_sample_ms, Some(0));
    assert_eq!(config.normalized_symbols().len(), 7);
}

#[test]
fn rejects_non_recorder_runtime_configurations() {
    let base = r#"
[runtime]
mode = "live"
strategy_variant = "noop"
market_data_source = "external_direct"
record_market_updates_to = "/tmp/market-updates.ndjson"

[strategy]
symbols = ["BTCUSDT"]
"#;
    let live_cfg = RecorderConfig::parse_toml(base).expect("parse");
    assert!(live_cfg.validate(true).is_err());

    let trading_cfg = RecorderConfig::parse_toml(
        &base
            .replace("mode = \"live\"", "mode = \"dryrun\"")
            .replace(
                "strategy_variant = \"noop\"",
                "strategy_variant = \"directional\"",
            ),
    )
    .expect("parse");
    assert!(trading_cfg.validate(true).is_err());

    let local_db_cfg = RecorderConfig::parse_toml(
        &base
            .replace("mode = \"live\"", "mode = \"dryrun\"")
            .replace("external_direct", "local_db"),
    )
    .expect("parse");
    assert!(local_db_cfg.validate(true).is_err());
}

#[tokio::test]
async fn clean_recording_and_rotation_emit_seal_verified_by_polymarket_upload() {
    let now = DateTime::from_timestamp(1_740_000_000, 0).expect("fixed test timestamp");
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("market-updates.ndjson");

    let discovered = MarketUpdate::EventDiscovered {
        event_id: Arc::from("evt-1"),
        symbol: Arc::from("BTCUSDT"),
        up_token: Arc::from("1001"),
        down_token: Arc::from("1002"),
        end_time: now + Duration::minutes(5),
        window_secs: 300,
        price_to_beat: Some(dec("100000")),
        resolved_up_won: None,
    };
    let quote_up = MarketUpdate::Quote {
        token_id: Arc::from("1001"),
        bid: Some(dec("0.49")),
        ask: Some(dec("0.51")),
        bid_size: Some(dec("12")),
        ask_size: Some(dec("11")),
        bid_levels: vec![BookLevel {
            price: dec("0.49"),
            size: dec("12"),
        }],
        ask_levels: vec![BookLevel {
            price: dec("0.51"),
            size: dec("11"),
        }],
        ts: now,
    };
    let quote_down = MarketUpdate::Quote {
        token_id: Arc::from("1002"),
        bid: Some(dec("0.48")),
        ask: Some(dec("0.52")),
        bid_size: Some(dec("10")),
        ask_size: Some(dec("9")),
        bid_levels: vec![BookLevel {
            price: dec("0.48"),
            size: dec("10"),
        }],
        ask_levels: vec![BookLevel {
            price: dec("0.52"),
            size: dec("9"),
        }],
        ts: now,
    };
    let spot = MarketUpdate::SpotPrice {
        symbol: Arc::from("BTCUSDT"),
        price: dec("100010"),
        ts: now,
    };
    let after_rotation_quote = MarketUpdate::Quote {
        token_id: Arc::from("1001"),
        bid: Some(dec("0.50")),
        ask: Some(dec("0.52")),
        bid_size: Some(dec("15")),
        ask_size: Some(dec("14")),
        bid_levels: vec![BookLevel {
            price: dec("0.50"),
            size: dec("15"),
        }],
        ask_levels: vec![BookLevel {
            price: dec("0.52"),
            size: dec("14"),
        }],
        ts: now + Duration::seconds(1),
    };

    let mut feed = RecordingFeed::with_policy(
        VecFeed::new(vec![
            discovered.clone(),
            quote_up,
            quote_down,
            spot,
            after_rotation_quote,
        ]),
        &path,
        RecordingPolicy {
            rotate_seconds: Some(3600),
            rotate_on_limit: true,
            include_kinds: vec![
                RecordingKind::Quote,
                RecordingKind::EventDiscovered,
                RecordingKind::EventExpired,
                RecordingKind::SpotPrice,
            ],
            quote_sample_ms: Some(0),
            event_scoped_quotes: true,
            ..RecordingPolicy::default()
        },
    )
    .expect("create recording feed");

    // Process first 4 updates into segment 0.
    for _ in 0..4 {
        assert!(feed.next().await.is_some());
    }
    // Force time-bucket rotation before the 5th update.
    let writer = feed.writer.as_mut().expect("active writer");
    writer.rotation_bucket = writer.rotation_bucket.map(|bucket| bucket - 1);
    assert!(feed.next().await.is_some());
    assert!(feed.next().await.is_none());
    drop(feed);

    let rotated = rotated_tapes_for(&path);
    assert_eq!(rotated.len(), 1, "expected exactly one rotated segment");
    let seal_path = tape_seal_path(&rotated[0]).expect("seal path");
    assert!(seal_path.exists(), "clean rotated tape must emit seal");

    // Direct round-trip through polymarket_upload.rs seal matcher + full scan.
    let seal_manifest = matching_tape_seal_manifest_for_test(
        &rotated[0],
        POLYMARKET_MARKET_TAPE_DATASET,
        POLYMARKET_MARKET_TAPE_QUOTE_DEPTH_LEVELS,
        POLYMARKET_MARKET_TAPE_QUOTE_SAMPLE_MS,
    )
    .expect("seal validation")
    .expect("polymarket_upload must accept recorder seal");
    let scanned_manifest = scan_market_tape_manifest_for_test(
        &rotated[0],
        POLYMARKET_MARKET_TAPE_DATASET,
        POLYMARKET_MARKET_TAPE_QUOTE_DEPTH_LEVELS,
        POLYMARKET_MARKET_TAPE_QUOTE_SAMPLE_MS,
    )
    .expect("full scan of rotated tape");
    assert_eq!(seal_manifest["events"], json!(4));
    assert_eq!(seal_manifest["lifecycle_integrity_complete"], json!(true));
    assert_eq!(scanned_manifest["events"], json!(4));
    assert_eq!(
        scanned_manifest["lifecycle_integrity_complete"],
        json!(true)
    );
    assert!(scanned_manifest.get("source_broadcast_gaps").is_none());

    // The active segment after rotation must replay the active event checkpoint first.
    let active_records: Vec<RecordedTapeRecord> = fs::read_to_string(&path)
        .expect("read active tape")
        .lines()
        .map(|line| serde_json::from_str(line).expect("parse line"))
        .collect();
    assert_eq!(active_records.len(), 2);
    assert!(
        matches!(&active_records[0], RecordedTapeRecord::Update(record) if record.sequence == 0 && record.update == discovered)
    );
}

#[tokio::test]
async fn lag_spanning_event_discovered_writes_gap_marker_and_round_trips_upload() {
    let now = DateTime::from_timestamp(1_740_000_000, 0).expect("fixed test timestamp");
    let (tx, rx) = broadcast::channel(1);
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("market-updates.ndjson");
    let mut feed = RecordingFeed::with_policy(
        Box::new(LiveFeed::with_lag_policy(rx, LagPolicy::SkipAndContinue)) as Box<dyn Feed>,
        &path,
        RecordingPolicy {
            include_kinds: vec![RecordingKind::EventDiscovered, RecordingKind::Quote],
            event_scoped_quotes: true,
            ..RecordingPolicy::default()
        },
    )
    .expect("recording feed");

    // Overwrite discovery before the recorder polls the broadcast ring.
    tx.send(MarketUpdate::EventDiscovered {
        event_id: Arc::from("missed"),
        symbol: Arc::from("BTCUSDT"),
        up_token: Arc::from("missed-up"),
        down_token: Arc::from("missed-down"),
        end_time: now + Duration::minutes(5),
        window_secs: 300,
        price_to_beat: Some(dec("100000")),
        resolved_up_won: None,
    })
    .unwrap();
    let quote = MarketUpdate::Quote {
        token_id: Arc::from("missed-up"),
        bid: Some(dec("0.49")),
        ask: Some(dec("0.51")),
        bid_size: Some(dec("10")),
        ask_size: Some(dec("11")),
        bid_levels: Vec::new(),
        ask_levels: Vec::new(),
        ts: now + Duration::seconds(1),
    };
    tx.send(quote.clone()).unwrap();
    assert_eq!(feed.next().await, Some(quote));
    assert!(feed.active_event_updates.is_empty());
    assert!(feed.event_tokens.is_empty());
    assert!(feed.quote_token_end_times.is_empty());

    let tape = fs::read_to_string(&path).expect("read tape");
    let records: Vec<Value> = tape
        .lines()
        .map(|line| serde_json::from_str(line).expect("json line"))
        .collect();
    assert_eq!(records.len(), 1, "lag must leave an explicit tape marker");
    assert_eq!(records[0]["sequence"], 0);
    assert!(
        records[0].get("update").is_none(),
        "gap line must have no update key"
    );
    assert_eq!(records[0]["gap"]["kind"], "broadcast_lag");
    assert_eq!(records[0]["gap"]["skipped_updates"], 1);

    // Repeated lag must not grow an otherwise filtered tape without bound.
    for _ in 0..3 {
        for _ in 0..2 {
            tx.send(MarketUpdate::Quote {
                token_id: Arc::from("missed-up"),
                bid: None,
                ask: None,
                bid_size: None,
                ask_size: None,
                bid_levels: Vec::new(),
                ask_levels: Vec::new(),
                ts: now + Duration::seconds(2),
            })
            .unwrap();
        }
        assert!(feed.next().await.is_some());
    }
    assert_eq!(fs::read_to_string(&path).unwrap(), tape);
    assert_eq!(feed.writer.as_ref().unwrap().skipped_updates, 4);
    assert!(feed.writer.as_ref().unwrap().seal_builder.is_none());

    assert!(matches!(
        RecordedFeed::from_path(&path),
        Err(RecordedFeedError::Gap {
            sequence: 0,
            skipped_updates: 1,
            ..
        })
    ));

    // Direct round-trip through polymarket_upload.rs scanner.
    let manifest = scan_market_tape_manifest_for_test(
        &path,
        POLYMARKET_MARKET_TAPE_DATASET,
        POLYMARKET_MARKET_TAPE_QUOTE_DEPTH_LEVELS,
        POLYMARKET_MARKET_TAPE_QUOTE_SAMPLE_MS,
    )
    .expect("polymarket_upload must parse broadcast-lag tape");
    assert_eq!(manifest["canonical"], json!(false));
    assert_eq!(manifest["segment_complete"], json!(false));
    assert_eq!(manifest["lifecycle_integrity_complete"], json!(false));
    assert_eq!(
        manifest["replay_scope"],
        json!("incomplete_normalized_hour_segment_broadcast_lag")
    );
    assert_eq!(manifest["source_broadcast_gaps"], json!(records));
}

#[tokio::test]
async fn lag_gap_marker_survives_time_and_size_rotation_and_withholds_seal() {
    for rotate_on_limit in [false, true] {
        let now = DateTime::from_timestamp(1_740_000_000, 0).expect("fixed test timestamp");
        let (tx, rx) = broadcast::channel(1);
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("market-updates.ndjson");
        let mut feed = RecordingFeed::with_policy(
            LiveFeed::with_lag_policy(rx, LagPolicy::SkipAndContinue),
            &path,
            RecordingPolicy {
                rotate_seconds: Some(3600),
                rotate_on_limit,
                limits: RecordingLimits {
                    max_records: rotate_on_limit.then_some(2),
                    max_bytes: None,
                },
                event_scoped_quotes: true,
                ..RecordingPolicy::default()
            },
        )
        .expect("recording feed");
        tx.send(MarketUpdate::EventDiscovered {
            event_id: Arc::from("missed"),
            symbol: Arc::from("BTCUSDT"),
            up_token: Arc::from("missed-up"),
            down_token: Arc::from("missed-down"),
            end_time: now + Duration::minutes(5),
            window_secs: 300,
            price_to_beat: None,
            resolved_up_won: None,
        })
        .unwrap();
        let resumed = MarketUpdate::SpotPrice {
            symbol: Arc::from("BTCUSDT"),
            price: dec("100000"),
            ts: now,
        };
        tx.send(resumed.clone()).unwrap();
        assert_eq!(feed.next().await, Some(resumed.clone()));
        if !rotate_on_limit {
            let writer = feed.writer.as_mut().unwrap();
            writer.rotation_bucket = writer.rotation_bucket.map(|bucket| bucket - 1);
        }
        tx.send(resumed.clone()).unwrap();
        assert_eq!(feed.next().await, Some(resumed.clone()));
        assert!(feed.writer.as_ref().unwrap().seal_builder.is_none());
        drop(feed);

        let rotated = rotated_tapes_for(&path);
        assert_eq!(rotated.len(), 1);
        assert!(!tape_seal_path(&rotated[0]).unwrap().exists());
        assert!(matching_tape_seal_manifest_for_test(
            &rotated[0],
            POLYMARKET_MARKET_TAPE_DATASET,
            POLYMARKET_MARKET_TAPE_QUOTE_DEPTH_LEVELS,
            POLYMARKET_MARKET_TAPE_QUOTE_SAMPLE_MS,
        )
        .unwrap()
        .is_none());
        for tape in [&rotated[0], &path] {
            let records: Vec<RecordedTapeRecord> = fs::read_to_string(tape)
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            assert_eq!(records.len(), 2);
            assert!(matches!(
                records[0],
                RecordedTapeRecord::Gap {
                    sequence: 0,
                    gap: RecordedGap::BroadcastLag { skipped_updates: 1 },
                    ..
                }
            ));
            assert!(
                matches!(&records[1], RecordedTapeRecord::Update(record) if record.sequence == 1 && record.update == resumed)
            );
            assert!(matches!(
                RecordedFeed::from_path(tape),
                Err(RecordedFeedError::Gap { .. })
            ));
            let manifest = scan_market_tape_manifest_for_test(
                tape,
                POLYMARKET_MARKET_TAPE_DATASET,
                POLYMARKET_MARKET_TAPE_QUOTE_DEPTH_LEVELS,
                POLYMARKET_MARKET_TAPE_QUOTE_SAMPLE_MS,
            )
            .expect("upload scanner parses lagged rotated segment");
            assert_eq!(manifest["canonical"], json!(false));
            assert_eq!(manifest["lifecycle_integrity_complete"], json!(false));
            assert_eq!(
                manifest["replay_scope"],
                json!("incomplete_normalized_hour_segment_broadcast_lag")
            );
        }
    }
}

#[tokio::test]
async fn gap_marker_write_failure_closes_recorder() {
    let (tx, rx) = broadcast::channel(1);
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("tape.ndjson");
    let mut feed = RecordingFeed::new(
        LiveFeed::with_lag_policy(rx, LagPolicy::SkipAndContinue),
        &path,
    )
    .expect("recording feed");
    // A read-only handle forces the mandatory gap marker write to fail on every host.
    feed.writer.as_mut().unwrap().writer = BufWriter::new(File::open(&path).unwrap());
    let ts = DateTime::from_timestamp(1_740_000_000, 0).expect("fixed test timestamp");
    for price in [dec("100000"), dec("100001")] {
        tx.send(MarketUpdate::SpotPrice {
            symbol: Arc::from("BTCUSDT"),
            price,
            ts,
        })
        .unwrap();
    }
    assert!(feed.next().await.is_none());
    assert!(feed.writer.is_none());
}

#[tokio::test]
async fn cancelled_lagged_poll_persists_gap_marker_on_graceful_shutdown_and_drop() {
    struct PendingAfterLive(LiveFeed);
    #[async_trait]
    impl Feed for PendingAfterLive {
        async fn next(&mut self) -> Option<MarketUpdate> {
            let _ = self.0.next().await;
            std::future::pending().await
        }
    }

    for graceful in [true, false] {
        let (tx, rx) = broadcast::channel(1);
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("market-updates.ndjson");
        let mut feed = RecordingFeed::new(
            PendingAfterLive(LiveFeed::with_lag_policy(rx, LagPolicy::SkipAndContinue)),
            &path,
        )
        .expect("recording feed");
        let ts = DateTime::from_timestamp(1_740_000_000, 0).expect("fixed test timestamp");
        for price in [dec("100000"), dec("100001")] {
            tx.send(MarketUpdate::SpotPrice {
                symbol: Arc::from("BTCUSDT"),
                price,
                ts,
            })
            .unwrap();
        }
        {
            let mut next = Box::pin(feed.next());
            std::future::poll_fn(|cx| {
                assert!(std::future::Future::poll(next.as_mut(), cx).is_pending());
                std::task::Poll::Ready(())
            })
            .await;
        }
        assert_eq!(feed.pending_skipped_updates.load(Ordering::Relaxed), 1);
        if graceful {
            feed.finish_graceful_shutdown().expect("graceful flush");
            assert_eq!(feed.pending_skipped_updates.load(Ordering::Relaxed), 0);
        }
        drop(feed);
        let tape = fs::read_to_string(&path).unwrap();
        let record: RecordedTapeRecord = serde_json::from_str(tape.trim()).unwrap();
        assert!(matches!(
            record,
            RecordedTapeRecord::Gap {
                gap: RecordedGap::BroadcastLag { skipped_updates: 1 },
                ..
            }
        ));
        let manifest = scan_market_tape_manifest_for_test(
            &path,
            POLYMARKET_MARKET_TAPE_DATASET,
            POLYMARKET_MARKET_TAPE_QUOTE_DEPTH_LEVELS,
            POLYMARKET_MARKET_TAPE_QUOTE_SAMPLE_MS,
        )
        .expect("upload scanner parses shutdown gap tape");
        assert_eq!(manifest["canonical"], json!(false));
        assert_eq!(
            manifest["replay_scope"],
            json!("incomplete_normalized_hour_segment_broadcast_lag")
        );
    }
}

#[test]
fn reference_price_and_token_normalization_contracts_hold() {
    assert_eq!(market_symbol_to_binance_symbol("BTCUSDT"), "btcusdt");
    assert_eq!(market_symbol_to_chainlink_symbol("BTCUSDT"), "btc/usd");
    assert_eq!(market_symbol_to_polybolt_crypto_symbol("BTCUSDT"), "btcusd");
    assert_eq!(
        polybolt_crypto_symbol_to_chainlink_symbol("btcusd"),
        "btc/usd"
    );
    assert_eq!(infer_pyth_asset_class("SPY"), ReferenceAssetClass::Etf);
    assert_eq!(infer_pyth_asset_class("EURUSD"), ReferenceAssetClass::Forex);
    assert_eq!(
        infer_pyth_asset_class("XAUUSD"),
        ReferenceAssetClass::PreciousMetal
    );
    assert_eq!(
        infer_pyth_asset_class("WTI"),
        ReferenceAssetClass::Commodity
    );
    assert_eq!(infer_pyth_asset_class("AAPL"), ReferenceAssetClass::Equity);

    let payload = json!({
        "symbol": "btcusd",
        "timestamp": 1_786_868_400_000_i64,
        "value": 65000.5,
        "full_accuracy_value": "65000.501234",
        "window_seconds": 60,
        "source": "chainlink"
    });
    let parsed = parse_chainlink_twap_price(&payload).expect("valid PolyBolt TWAP point");
    assert_eq!(parsed.value, dec("65000.501234"));
    let mut wrong_window = payload;
    wrong_window["window_seconds"] = json!(30);
    assert!(parse_chainlink_twap_price(&wrong_window).is_none());

    let raw_hex = "\"0x3c38c18444ab803acea0d4de7bcdecae7f0f8ddbcd0466e3323d1cb9e04b6f5d\"";
    let decimal = normalize_token_id(raw_hex);
    assert_eq!(
        decimal,
        "27239049953613250678046988034203198692578441444398010699401021233149338414941"
    );
    assert!(is_valid_u256_decimal(&decimal));
    assert!(!is_valid_u256_decimal("not-a-token"));
    assert!(!is_valid_u256_decimal(""));
}

#[test]
fn polybolt_auth_subscriptions_and_envelope_parsing_hold() {
    let creds = PolyBoltCredentials {
        api_key: "key-123".to_owned(),
        secret: "secret-xyz".to_owned(),
        passphrase: "pass-abc".to_owned(),
        chainlink_api_key: Some("11111111-2222-3333-4444-555555555555".to_owned()),
    };
    let debug = format!("{creds:?}");
    assert!(!debug.contains("secret-xyz") && !debug.contains("key-123"));
    let auth_json: Value =
        serde_json::from_str(&polybolt_auth_payload(&creds, "auth-1").unwrap()).unwrap();
    assert_eq!(auth_json["op"], "auth");
    assert_eq!(auth_json["auth"]["apiKey"], "key-123");
    assert_eq!(
        auth_json["chainlink_api_key"],
        "11111111-2222-3333-4444-555555555555"
    );

    let twap_sub = serde_json::to_value(crypto_twap_subscription("BTCUSDT")).unwrap();
    assert_eq!(twap_sub["channel"], "price.crypto.twap");
    assert_eq!(twap_sub["filter"]["symbol"], "btcusd");
    assert_eq!(twap_sub["filter"]["window_seconds"], 60);
    assert_eq!(twap_sub["filter"]["provider"], "chainlink");

    let equity_sub = serde_json::to_value(equity_price_subscription("AAPL")).unwrap();
    assert_eq!(equity_sub["channel"], "price.equity");
    assert_eq!(equity_sub["filter"]["symbol"], "aapl");
    assert_eq!(equity_sub["filter"]["provider"], "pyth");

    let twap_snapshot_frames = parse_polybolt_frames(
        r#"{"v":1,"channel":"price.crypto.twap","seq":1,"ts":1786868400000,"snapshot":true,"payload":{"symbol":"btcusd","source":"chainlink","window_seconds":60,"data":[{"value":65000.5,"full_accuracy_value":"65000.5001","timestamp":1786868400000}]}}"#,
    );
    assert_eq!(twap_snapshot_frames.len(), 1);
    let PolyBoltFrame::Data(twap_env) = &twap_snapshot_frames[0] else {
        panic!("expected PolyBolt data envelope");
    };
    let twap_points = parse_crypto_twap_envelope(twap_env).expect("twap snapshot");
    assert_eq!(twap_points.len(), 1);
    assert_eq!(twap_points[0].symbol, "btcusd");
    assert_eq!(twap_points[0].value, dec("65000.5001"));

    let equity_frames = parse_polybolt_frames(
        r#"{"v":1,"channel":"price.equity","seq":2,"ts":1711382400000,"payload":{"symbol":"aapl","value":198.45,"full_accuracy_value":"198.4523","timestamp":1711382400000,"received_at":1711382400005,"source":"pyth","market_status":"open","is_carried_forward":false}}"#,
    );
    assert_eq!(equity_frames.len(), 1);
    let PolyBoltFrame::Data(equity_env) = &equity_frames[0] else {
        panic!("expected PolyBolt equity envelope");
    };
    let equity_ticks = parse_equity_price_envelope(equity_env).expect("equity live point");
    assert_eq!(equity_ticks.len(), 1);
    assert_eq!(equity_ticks[0].symbol, "aapl");
    assert_eq!(equity_ticks[0].value, dec("198.4523"));
    assert_eq!(equity_ticks[0].market_status.as_deref(), Some("open"));

    let error_frames = parse_polybolt_frames(
        r#"{"op":"error","code":"chainlink_key_required","status":4010,"channel":"price.crypto.twap","rid":"sub-1"}"#,
    );
    assert_eq!(error_frames.len(), 1);
    assert!(matches!(
        &error_frames[0],
        PolyBoltFrame::Control(control)
            if control.op == "error"
                && control.code.as_deref() == Some("chainlink_key_required")
                && control.status == Some(4010)
    ));
}

#[tokio::test]
async fn crypto_market_discovery_maps_outcomes_and_requires_opening_reference() {
    for (question, symbol) in [
        ("Bitcoin Up or Down 5m", "BTCUSDT"),
        ("Ethereum Up or Down 5m", "ETHUSDT"),
        ("Solana Up or Down 5m", "SOLUSDT"),
        ("XRP Up or Down 5m", "XRPUSDT"),
        ("Dogecoin Up or Down 5m", "DOGEUSDT"),
        ("Hyperliquid Up or Down 5m", "HYPEUSDT"),
        ("BNB Up or Down 5m", "BNBUSDT"),
    ] {
        assert_eq!(infer_crypto_strategy_symbol(question), Some(symbol));
    }

    let registry = new_reference_price_registry();
    upsert_reference_price(
        &registry,
        ReferencePriceSnapshot {
            key: ReferencePriceKey {
                source: ReferencePriceSource::Chainlink,
                symbol: "btc/usd".to_owned(),
            },
            asset_class: ReferenceAssetClass::Crypto,
            value: dec("67234.50"),
            full_accuracy_value: None,
            source_timestamp: Utc.with_ymd_and_hms(2026, 4, 6, 0, 0, 0).unwrap(),
            received_at: Utc.with_ymd_and_hms(2026, 4, 6, 0, 0, 1).unwrap(),
            is_carried_forward: false,
        },
    )
    .await;

    let market: GammaMarket = serde_json::from_value(json!({
        "id": "market-reversed",
        "question": "Will Bitcoin be up or down in 5 minutes?",
        "endDate": "2026-04-06T00:05:00Z",
        "startDate": "2026-04-06T00:00:00Z",
        "groupItemThreshold": "0",
        "outcomes": "[\"Down\",\"Up\"]",
        "clobTokenIds": "[\"111\",\"222\"]"
    }))
    .unwrap();

    let discovered = discover_crypto_markets(
        &[market],
        &["BTCUSDT".to_owned()],
        &registry,
        Utc.with_ymd_and_hms(2026, 4, 6, 0, 0, 30).unwrap(),
    )
    .await;
    assert_eq!(discovered.len(), 1);
    assert_eq!(discovered[0].up_token, "222");
    assert_eq!(discovered[0].down_token, "111");
    assert_eq!(discovered[0].price_to_beat, Some(dec("67234.50")));

    // Protocol V2 markets select positionIds and fail closed if positionIds is absent.
    let v2_market: GammaMarket = serde_json::from_value(json!({
        "id": "market-v2",
        "version": "v2",
        "question": "Will Bitcoin be up or down in 5 minutes?",
        "endDate": "2026-04-06T00:05:00Z",
        "startDate": "2026-04-06T00:00:00Z",
        "outcomes": ["Up", "Down"],
        "positionIds": ["333", "444"]
    }))
    .unwrap();
    let v2_missing_positions: GammaMarket = serde_json::from_value(json!({
        "id": "market-v2-missing",
        "version": "v2",
        "question": "Will Bitcoin be up or down in 5 minutes?",
        "endDate": "2026-04-06T00:05:00Z",
        "startDate": "2026-04-06T00:00:00Z",
        "outcomes": ["Up", "Down"],
        "clobTokenIds": ["555", "666"]
    }))
    .unwrap();
    let discovered_v2 = discover_crypto_markets(
        &[v2_market, v2_missing_positions],
        &["BTCUSDT".to_owned()],
        &registry,
        Utc.with_ymd_and_hms(2026, 4, 6, 0, 0, 30).unwrap(),
    )
    .await;
    assert_eq!(discovered_v2.len(), 1);
    assert_eq!(discovered_v2[0].compatibility_event_id, "market-v2");
    assert_eq!(discovered_v2[0].up_token, "333");
    assert_eq!(discovered_v2[0].down_token, "444");
}

#[test]
fn binance_canonical_trade_and_book_project_cleanly() {
    let timestamps = adapter_binance_data::MarketDataTimestamps {
        exchange_event: Some(adapter_binance_data::ExchangeEventTimestamp::new(1_000_100)),
        exchange_publish: None,
        exchange_trade: Some(adapter_binance_data::ExchangeTradeTimestamp::new(1_000_000)),
        local_receive: Some(adapter_binance_data::LocalReceiveTimestamp::new(1_000_200)),
    };
    let trade = adapter_binance_data::Trade {
        symbol: adapter_binance_data::Symbol::new("BTCUSDT"),
        timestamp: 1_000_000,
        price: adapter_binance_data::Price(dec("100")),
        quantity: adapter_binance_data::Quantity(dec("1")),
        side: adapter_binance_data::Side::Buy,
        trade_id: "7".to_owned(),
        source_venue: Some(adapter_binance_data::VenueId::BINANCE),
        timestamps,
        aggregate: None,
    };
    let (update, _) = market_updates_from_canonical_trade(&trade).expect("spot update");
    assert!(matches!(update, MarketUpdate::SpotPrice { .. }));

    let snapshot = adapter_binance_data::MarketSnapshot {
        symbol: adapter_binance_data::Symbol::new("BTCUSDT"),
        timestamp: 1_000_000,
        bids: vec![adapter_binance_data::BookLevel {
            price: adapter_binance_data::Price(dec("99")),
            quantity: adapter_binance_data::Quantity(dec("2")),
        }],
        asks: vec![adapter_binance_data::BookLevel {
            price: adapter_binance_data::Price(dec("101")),
            quantity: adapter_binance_data::Quantity(dec("3")),
        }],
        sequence: 1,
        source_venue: Some(adapter_binance_data::VenueId::BINANCE),
        timestamps: adapter_binance_data::MarketDataTimestamps {
            exchange_event: None,
            exchange_publish: None,
            exchange_trade: None,
            local_receive: Some(adapter_binance_data::LocalReceiveTimestamp::new(1_000_000)),
        },
        provider_identity: None,
        is_synthetic: false,
    };
    let updates = market_updates_from_canonical_book(&snapshot).expect("l2 updates");
    assert_eq!(updates.len(), 2);
}
