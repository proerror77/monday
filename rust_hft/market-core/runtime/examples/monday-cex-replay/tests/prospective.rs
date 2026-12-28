use std::io::Read;

use ed25519_dalek::{Signer, SigningKey};
use hft_core::FixedClock;

use super::*;

const START_MS: u64 = 1_798_848_000_000;
const CLOSE_US: u64 = (START_MS + 5_000) * 1_000;

fn file(bytes: &[u8]) -> NamedTempFile {
    let mut file = NamedTempFile::new().unwrap();
    file.write_all(bytes).unwrap();
    file
}

fn forward_spec(data: &[u8]) -> Value {
    let mut request = spec(data);
    request["schema"] = json!("monday.cex_replay.forward_request.v1");
    request["fromUs"] = json!(START_MS * 1_000);
    request["toUs"] = json!(CLOSE_US);
    request
}

fn synthetic_key() -> SigningKey {
    let mut seed = [0; 32];
    std::fs::File::open("/dev/urandom")
        .unwrap()
        .read_exact(&mut seed)
        .unwrap();
    SigningKey::from_bytes(&seed)
}

fn signed(key: &SigningKey, request: &[u8], engine: &str) -> Value {
    let request_hash = hex::encode(Sha256::digest(request));
    let plan = "3".repeat(64);
    let audit = "4".repeat(64);
    let schema = "monday.cex_replay.forward_permit.v1";
    let text = format!("{schema}\n{request_hash}\n{engine}\n{plan}\n{audit}\n");
    json!({
        "schema": schema, "requestSha256": request_hash, "engineSha256": engine,
        "replicationDigest": plan, "auditDigest": audit,
        "signatureHex": hex::encode(key.sign(text.as_bytes()).to_bytes()),
    })
}

fn authority(key: Option<&str>) -> forward::Authority<'_> {
    forward::Authority::for_test(key, FixedClock(CLOSE_US)).with_fixture_engine()
}

#[test]
fn accepts_node_ed25519_vector_and_hashes_original_permit_bytes() {
    // Public interoperability fixture. No production build embeds this key.
    let public = "06204593ab908a0bd935d32f9b5490a32e349a3b287b54b27a66235124cc1be3";
    let request = "1".repeat(64);
    let permit = format!(
        concat!(
            r#"{{"schema":"monday.cex_replay.forward_permit.v1","requestSha256":"{}","#,
            r#""engineSha256":"{}","replicationDigest":"{}","auditDigest":"{}","#,
            r#""signatureHex":"5c2883ad5d04165f27d167ceb9f9a3096b421ab7d0865d6903a898e8056e7b13"#,
            r#"7babe72b8de7d0bb07a4402e28e7dacaf6838eb9570678750e7b0f5f56c35a07"}}"#,
        ),
        request,
        "2".repeat(64),
        "3".repeat(64),
        "4".repeat(64)
    );
    let verify =
        |data: &[u8]| authority(Some(public)).verify(file(data).path(), &request, CLOSE_US);
    assert_eq!(
        verify(permit.as_bytes()).unwrap(),
        "2dd2e0cb1ed9dfc1c824e7c57488291ab3f515f0bd140f8d215941360faf555c"
    );
    let mut padded = permit.into_bytes();
    padded.resize(4096, b' ');
    assert_eq!(
        verify(&padded).unwrap(),
        hex::encode(Sha256::digest(&padded))
    );
    padded.push(b' ');
    assert!(verify(&padded).is_err());
}

#[test]
fn signed_forward_replay_binds_the_permit_to_the_host_receipt() {
    let data = wire(&[
        book(START_MS - T, "9", "1"),
        book(START_MS - T + 1000, "3", "3"),
        book(START_MS - T + 2000, "3", "3"),
    ]);
    let request = serde_json::to_vec(&forward_spec(&data)).unwrap();
    let key = synthetic_key();
    let pin = hex::encode(key.verifying_key().to_bytes());
    let mut permit = serde_json::to_vec(&signed(&key, &request, &"2".repeat(64))).unwrap();
    permit.push(b'\n');
    let receipt = run(
        &request,
        file(&data).path(),
        Some(file(&permit).path()),
        &authority(Some(&pin)),
    )
    .unwrap();
    assert_eq!(receipt.summary.fill_count, 2);
    let receipt = serde_json::to_value(receipt).unwrap();
    assert_eq!(receipt["schema"], "monday.cex_replay.receipt.v1");
    assert_eq!(
        receipt["forwardPermitSha256"],
        hex::encode(Sha256::digest(permit))
    );
    assert_eq!(
        receipt["requestSha256"],
        hex::encode(Sha256::digest(request))
    );
}

#[cfg(target_os = "linux")]
#[test]
fn admits_the_running_linux_image_digest() {
    let data = wire(&[book(START_MS - T, "1", "1")]);
    let request = serde_json::to_vec(&forward_spec(&data)).unwrap();
    let key = synthetic_key();
    let pin = hex::encode(key.verifying_key().to_bytes());
    let binary = std::fs::read("/proc/self/exe").unwrap();
    let engine = hex::encode(Sha256::digest(binary));
    let permit = signed(&key, &request, &engine);
    let host = forward::Authority::for_test(Some(&pin), FixedClock(CLOSE_US));
    run(
        &request,
        file(&data).path(),
        Some(file(permit.to_string().as_bytes()).path()),
        &host,
    )
    .unwrap();
}

#[cfg(not(target_os = "linux"))]
#[test]
fn refuses_signed_forward_requests_without_a_trusted_image_handle() {
    let request = serde_json::to_vec(&forward_spec(b"unused")).unwrap();
    let key = synthetic_key();
    let pin = hex::encode(key.verifying_key().to_bytes());
    let permit = signed(&key, &request, &"2".repeat(64));
    let host = forward::Authority::for_test(Some(&pin), FixedClock(CLOSE_US));
    let err = run(
        &request,
        Path::new(""),
        Some(file(permit.to_string().as_bytes()).path()),
        &host,
    )
    .err()
    .unwrap();
    assert_eq!(
        err.to_string(),
        "forward replay requires Linux /proc/self/exe"
    );
}

#[test]
fn checks_permit_and_clock_before_opening_the_tape() {
    let data = wire(&[book(START_MS - T, "1", "1")]);
    let request = serde_json::to_vec(&forward_spec(&data)).unwrap();
    let key = synthetic_key();
    let pin = hex::encode(key.verifying_key().to_bytes());
    let permit = signed(&key, &request, &"2".repeat(64));
    let valid = authority(Some(&pin));
    let err = |raw: &[u8], p: Option<&Value>, auth: &forward::Authority<'_>| {
        let tmp = p.map(|obj| file(&serde_json::to_vec(obj).unwrap()));
        run(raw, Path::new(""), tmp.as_ref().map(|f| f.path()), auth)
            .err()
            .unwrap()
            .to_string()
    };
    assert_eq!(
        err(&request, None, &valid),
        "permit required only for forward replay"
    );
    assert_eq!(
        err(
            &serde_json::to_vec(&spec(&data)).unwrap(),
            Some(&permit),
            &valid
        ),
        "permit required only for forward replay"
    );
    assert_eq!(
        err(&request, Some(&permit), &authority(None)),
        "forward verifier key missing at build"
    );
    assert_eq!(
        err(&request, Some(&permit), &authority(Some("zz"))),
        "invalid lowercase hex field"
    );
    let wrong_pin = hex::encode(synthetic_key().verifying_key().to_bytes());
    assert_eq!(
        err(&request, Some(&permit), &authority(Some(&wrong_pin))),
        "invalid forward permit signature"
    );
    let early = forward::Authority::for_test(Some(&pin), FixedClock(CLOSE_US - 1));
    assert_eq!(
        err(&request, Some(&permit), &early),
        "forward window has not closed"
    );
    let other_engine = signed(&key, &request, &"f".repeat(64));
    assert_eq!(
        err(&request, Some(&other_engine), &valid),
        "forward permit engine mismatch"
    );
    let mut changed = request.clone();
    changed.push(b' ');
    assert_eq!(
        err(&changed, Some(&permit), &valid),
        "forward permit request mismatch"
    );
    for field in ["replicationDigest", "auditDigest", "engineSha256"] {
        let mut changed = permit.clone();
        changed[field] = json!("a".repeat(64));
        assert_eq!(
            err(&request, Some(&changed), &valid),
            "invalid forward permit signature"
        );
    }
}

#[test]
fn rejects_unknown_or_ambiguous_permit_fields() {
    let key = synthetic_key();
    let pin = hex::encode(key.verifying_key().to_bytes());
    let input = signed(&key, b"request", &"2".repeat(64));
    let digest = hex::encode(Sha256::digest(b"request"));
    let verify = |bytes: &[u8]| authority(Some(&pin)).verify(file(bytes).path(), &digest, CLOSE_US);
    let mut malformed = input.clone();
    malformed["extra"] = json!(true);
    assert!(verify(malformed.to_string().as_bytes()).is_err());
    let duplicate = format!(
        r#"{{"auditDigest":"{}",{}"#,
        "4".repeat(64),
        &input.to_string()[1..]
    );
    assert!(verify(duplicate.as_bytes()).is_err());
    let array = json!([
        input["schema"],
        input["requestSha256"],
        input["engineSha256"],
        input["replicationDigest"],
        input["auditDigest"],
        input["signatureHex"]
    ]);
    assert!(verify(array.to_string().as_bytes()).is_err());
    for (field, value) in [
        (
            "signatureHex",
            input["signatureHex"].as_str().unwrap().to_uppercase(),
        ),
        ("signatureHex", "a".repeat(126)),
        ("auditDigest", "G".repeat(64)),
        ("replicationDigest", "b".repeat(62)),
        ("schema", "monday.cex_replay.request.v1".into()),
    ] {
        let mut changed = input.clone();
        changed[field] = json!(value);
        assert!(verify(changed.to_string().as_bytes()).is_err(), "{field}");
    }
}

#[test]
fn keeps_historical_ceiling_and_forward_floor_disjoint() {
    let request = forward_spec(b"unused");
    for (field, value) in [
        ("schema", json!("monday.cex_replay.request.v1")),
        ("schema", json!("unknown")),
        ("fromUs", json!(START_MS * 1000 - 1000)),
        ("fromUs", json!(START_MS * 1000 + 1)),
        ("toUs", json!(CLOSE_US - 1)),
        ("toUs", json!((START_MS + DAY_MS + 1) * 1000)),
        ("latencyMs", json!(30001)),
    ] {
        let mut changed = request.clone();
        changed[field] = value;
        assert!(
            serde_json::from_value::<Request>(changed)
                .unwrap()
                .configure()
                .is_err(),
            "{field}"
        );
    }
    let mut history = spec(b"unused");
    history["toUs"] = json!(NONSEALED_END_US);
    history["fromUs"] = json!(NONSEALED_END_US - DAY_MS * 1000);
    assert!(serde_json::from_value::<Request>(history)
        .unwrap()
        .configure()
        .is_ok());
}

#[test]
fn both_exchange_and_receive_clocks_must_be_inside_the_forward_window() {
    let key = synthetic_key();
    let pin = hex::encode(key.verifying_key().to_bytes());
    let check = |row: Value| {
        let data = wire(&[row]);
        let request = serde_json::to_vec(&forward_spec(&data)).unwrap();
        let permit = signed(&key, &request, &"2".repeat(64));
        run(
            &request,
            file(&data).path(),
            Some(file(permit.to_string().as_bytes()).path()),
            &authority(Some(&pin)),
        )
    };
    let start = book(START_MS - T, "1", "1");
    assert!(check(start.clone()).is_ok());
    for field in ["/event/r", "/event/d/ts", "/event/d/cts"] {
        for ms in [START_MS - 1, CLOSE_US / 1000] {
            let mut row = start.clone();
            row["event"]["d"]["cts"] = json!(START_MS);
            *row.pointer_mut(field).unwrap() = json!(ms);
            assert!(check(row).is_err(), "{field} at {ms}");
        }
    }
}
