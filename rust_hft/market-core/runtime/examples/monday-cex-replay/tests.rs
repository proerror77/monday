use std::io::Write;

use flate2::{write::GzEncoder, Compression};
use serde_json::{json, Value};
use tempfile::NamedTempFile;

use super::*;

// Entirely synthetic order books, at 2024-01-01T00:00:00Z.
const T: u64 = 1_704_067_200_000;

fn spec(bytes: &[u8]) -> Value {
    json!({
        "schema":"monday.cex_replay.request.v1",
        "studyId":"gov:study:unit", "splitId":"gov:split:unit",
        "venue":"bybit_linear", "symbol":"SOLUSDT",
        "fromUs": T * 1000, "toUs": (T + 5000) * 1000,
        "tapeSha256": hex::encode(Sha256::digest(bytes)),
        "initialCashUsd":"100", "tickSize":"0.01", "lotSize":"0.01",
        "minQty":"0.01", "minNotionalUsd":"5", "maxOrderNotionalUsd":"50",
        "intervalMs":1000, "threshold":0.2, "latencyMs":10,
        "formula":{"Terminal":{"Field":"book_imbalance"}}
    })
}

fn book(ms: u64, bid: &str, ask: &str) -> Value {
    json!({"stream":"bybit_ob1","event":{"r": T+ms,"d":{
        "topic":"orderbook.1.SOLUSDT", "type":"snapshot", "ts":T+ms,
        "data":{"s":"SOLUSDT", "b":[["99",bid]], "a":[["100",ask]],
        "u":ms+1,"seq":ms+1}
    }}})
}

fn wire(rows: &[Value]) -> Vec<u8> {
    rows.iter()
        .map(|s| format!("{s}\n"))
        .collect::<String>()
        .into_bytes()
}

fn replay(bytes: &[u8], request: &Value) -> Result<Receipt> {
    let mut file = NamedTempFile::new()?;
    file.write_all(bytes)?;
    run(
        &serde_json::to_vec(request)?,
        file.path(),
        None,
        &forward::Authority::host(),
    )
}

#[test]
fn enters_and_flattens_via_the_virtual_ledger() {
    let data = wire(&[
        book(0, "9", "1"),
        book(1000, "3", "3"),
        book(2000, "3", "3"),
    ]);
    let req = spec(&data);
    let receipt = replay(&data, &req).unwrap();
    assert!(serde_json::to_value(&receipt)
        .unwrap()
        .get("forwardPermitSha256")
        .is_none());
    let summary = &receipt.summary;
    assert_eq!(
        (
            summary.frame_count,
            summary.event_count,
            summary.packet_end_count
        ),
        (3, 3, 3)
    );
    assert_eq!((summary.order_count, summary.fill_count), (2, 2));
    assert_eq!(summary.fixture_sha256, req["tapeSha256"]);
    assert_eq!(summary.ledger_checkpoint_digest.len(), 64);
    assert_eq!(
        receipt.request_sha256,
        hex::encode(Sha256::digest(serde_json::to_vec(&req).unwrap()))
    );
    // 0.50 SOL at 100 then 99. The existing virtual ledger books both taker fees.
    assert_eq!(receipt.account.position_qty, "0");
    assert_eq!(
        receipt.account.realized_pnl_usd.parse::<Decimal>().unwrap(),
        Decimal::new(-554725, 6)
    );
    assert_eq!(
        receipt.account.total_fees_usd.parse::<Decimal>().unwrap(),
        Decimal::new(54725, 6)
    );
    assert_eq!(
        receipt.account.cash_balance_usd.parse::<Decimal>().unwrap(),
        Decimal::new(99445275, 6)
    );
    let again = replay(&data, &req).unwrap();
    assert_eq!(
        serde_json::to_vec(&receipt).unwrap(),
        serde_json::to_vec(&again).unwrap()
    );
}

#[test]
fn late_packet_cannot_reverse_previous_signal_or_force_terminal_exit() {
    let data = wire(&[
        book(400, "9", "1"),
        book(1010, "1", "9"),
        book(1200, "1", "9"),
    ]);
    let receipt = replay(&data, &spec(&data)).unwrap();
    assert_eq!(receipt.summary.fill_count, 1);
    assert_eq!(
        receipt.account.position_qty.parse::<Decimal>().unwrap(),
        Decimal::new(5, 1)
    );
    let mut request = spec(&data);
    request["latencyMs"] = json!(3990);
    assert_eq!(replay(&data, &request).unwrap().summary.order_count, 0);
}

#[test]
fn binance_uses_the_same_driver() {
    let data = wire(&[json!({"stream":"binance_depth20","event":{"r":T,"d":{
        "stream":"solusdt@depth20@100ms","data":{
            "e":"depthUpdate","E":T,"T":T,"s":"SOLUSDT","U":10,"u":11,"pu":9,
            "b":[["99","1"]],"a":[["100","9"]]
        }
    }}})]);
    let mut req = spec(&data);
    req["venue"] = json!("binance_usdm");
    let receipt = replay(&data, &req).unwrap();
    assert_eq!(receipt.summary.fill_count, 1);
    assert!(receipt.account.position_qty.parse::<Decimal>().unwrap() < Decimal::ZERO);
}

#[test]
fn bytes_are_bound_to_the_compressed_input_and_trailing_members_are_rejected() {
    let data = wire(&[book(0, "1", "1")]);
    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    enc.write_all(&data).unwrap();
    let mut gz = enc.finish().unwrap();
    let req = spec(&gz);
    assert_eq!(
        replay(&gz, &req).unwrap().summary.fixture_sha256,
        req["tapeSha256"]
    );
    assert!(replay(&data, &req).is_err());
    gz.extend_from_within(..);
    assert!(replay(&gz, &spec(&gz)).is_err());
}

#[test]
fn rejects_invalid_tapes_even_when_the_digest_matches() {
    let first = book(0, "1", "1");
    let modified = |path: &str, val: Value| {
        let mut row = book(500, "3", "2");
        *row.pointer_mut(path).unwrap() = val;
        row
    };
    let mut early_event = book(500, "1", "1");
    early_event["event"]["d"]["cts"] = json!(T - 1);
    let mut future_publish = book(500, "1", "1");
    future_publish["event"]["d"]["cts"] = json!(T);
    future_publish["event"]["d"]["ts"] = json!(T + 5000);
    for row in [
        modified("/stream", json!("binance_depth20")),
        modified("/event/d/data/s", json!("ETHUSDT")),
        modified("/event/d/topic", json!("orderbook.1.ETHUSDT")),
        modified("/stream", json!("bybit_ob50")),
        modified("/event/d/data/b/0/0", json!("99.001")),
        modified("/event/d/data/b/0/1", json!("0")),
        modified("/event/d/data/b", json!([])),
        modified("/event/d/data/b/0/0", json!("101")),
        modified("/event/d/ts", json!(T + 501)),
        modified("/event/r", json!(T + 5000)),
        modified("/event/r", json!(T - 1)),
        early_event,
        future_publish,
    ] {
        let data = wire(&[first.clone(), row]);
        assert!(replay(&data, &spec(&data)).is_err());
    }
    for data in [vec![], vec![b'\n'], wire(&[book(500, "1", "2"), first])] {
        assert!(replay(&data, &spec(&data)).is_err());
    }
}

#[test]
fn rejects_bad_parameters_before_decoding() {
    let data = wire(&[book(0, "1", "1")]);
    for (key, val) in [
        ("live", json!(true)),
        ("venue", json!("spot")),
        ("symbol", json!("SOLUSD")),
        ("studyId", json!("")),
        ("splitId", json!("../../bad")),
        ("initialCashUsd", json!(100)),
        ("maxOrderNotionalUsd", json!("101")),
        ("minQty", json!("0.015")),
        ("minNotionalUsd", json!("1e1")),
        ("lotSize", json!("0.000000001")),
        ("tickSize", json!("0")),
        ("latencyMs", json!(60_001)),
        ("intervalMs", json!(0)),
        ("threshold", json!(-0.1)),
        ("toUs", json!(T * 1000)),
        ("toUs", json!((T + DAY_MS + 1) * 1000)),
        ("formula", json!({"Terminal":{"Field":"close"}})),
        ("formula", json!({"Call":{"operator":"Add","args":[]}})),
    ] {
        let mut req = spec(&data);
        req[key] = val;
        assert!(
            !serde_json::from_value::<Request>(req).is_ok_and(|r| r.configure().is_ok()),
            "accepted {key}"
        );
    }
    let mut req = spec(&data);
    req["formula"] = json!({"Call":{
        "operator":"Abs", "args":[{"Terminal":{"Field":"book_imbalance"}}], "extra":0
    }});
    assert!(replay(&data, &req).is_err());
    let mut req = spec(&data);
    req["fromUs"] = json!(NONSEALED_END_US - 1_000_000);
    req["toUs"] = json!(NONSEALED_END_US + 1);
    assert!(serde_json::from_value::<Request>(req)
        .unwrap()
        .configure()
        .is_err());
}

#[test]
fn a_gap_resets_history_before_the_next_sample() {
    let first = book(0, "9", "1");
    let exact = wire(&[first.clone(), book(2000, "3", "3")]);
    let receipt = replay(&exact, &spec(&exact)).unwrap();
    assert_eq!(receipt.summary.fill_count, 2);
    assert_eq!(receipt.account.position_qty, "0");

    // A late neutral sample belongs to the next decision, not the missed one.
    let late = book(2010, "3", "3");
    let data = wire(&[first.clone(), late.clone()]);
    let open = replay(&data, &spec(&data)).unwrap();
    assert_eq!(open.summary.fill_count, 1);
    let data = wire(&[first, late, book(3010, "1", "9")]);
    let closed = replay(&data, &spec(&data)).unwrap();
    assert_eq!(closed.summary.fill_count, 2);
    assert_eq!(closed.account.position_qty, "0");
}

#[test]
fn rejects_silence_between_packets_and_before_the_final_fill() {
    for (data, latency) in [
        (wire(&[book(0, "9", "1"), book(40_000, "3", "3")]), 10),
        (wire(&[book(0, "9", "1")]), 35_000),
    ] {
        let mut req = spec(&data);
        req["toUs"] = json!((T + 60_000) * 1000);
        req["latencyMs"] = json!(latency);
        assert_eq!(
            replay(&data, &req).err().unwrap().to_string(),
            "replay gap or latency exceeds feed silence limit"
        );
    }
}

#[test]
fn nested_depth_fields_require_an_assembled_five_level_book() {
    let shallow = wire(&[book(0, "1", "1")]);
    for field in [
        "bid_depth_top5",
        "ask_depth_top5",
        "book_imbalance_top5",
        "weighted_book_imbalance_top5",
        "near_depth_concentration_skew_top5",
        "vwap_center_deviation_top5_bps",
    ] {
        let mut req = spec(&shallow);
        req["formula"] = json!({"Call":{"operator":"Abs","args":[{"Terminal":{"Field":field}}]}});
        assert_eq!(
            replay(&shallow, &req).err().unwrap().to_string(),
            "formula requires five levels on each side"
        );
    }

    let mut snapshot = book(0, "1", "1");
    snapshot["stream"] = json!("bybit_ob50");
    snapshot["event"]["d"]["topic"] = json!("orderbook.50.SOLUSDT");
    let data = &mut snapshot["event"]["d"]["data"];
    data["b"] = json!([99, 98, 97, 96, 95].map(|p| [p.to_string(), "1".into()]));
    data["a"] = json!([100, 101, 102, 103, 104].map(|p| [p.to_string(), "1".into()]));
    let top5_spec = |bytes: &[u8]| {
        let mut req = spec(bytes);
        req["formula"] = json!({"Terminal":{"Field":"book_imbalance_top5"}});
        req
    };
    let bytes = wire(std::slice::from_ref(&snapshot));
    let flat = replay(&bytes, &top5_spec(&bytes)).unwrap();
    assert_eq!(flat.summary.fill_count, 0);
    assert_eq!(flat.account.position_qty, "0");

    let mut delta = snapshot.clone();
    delta["event"]["r"] = json!(T + 1000);
    let payload = &mut delta["event"]["d"];
    payload["ts"] = json!(T + 1000);
    payload["type"] = json!("delta");
    payload["data"] = json!({"s":"SOLUSDT","b":[["95","0"]],"a":[],"u":2,"seq":2});
    let bytes = wire(&[snapshot, delta]);
    assert_eq!(
        replay(&bytes, &top5_spec(&bytes))
            .err()
            .unwrap()
            .to_string(),
        "formula requires five levels on each side"
    );
}

mod prospective;
