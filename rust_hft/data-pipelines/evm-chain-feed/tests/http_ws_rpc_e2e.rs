//! Real local TCP HTTP & WebSocket mock tests and P1/P2 regression proofs for `hft-evm-chain-feed`.

#![forbid(unsafe_code)]

use alloy_primitives::{address, keccak256, Bloom, Bytes, B256};
use engine::{Engine, EngineConfig, FeedValidityConfig, FeedValidityGate};
use futures_util::{SinkExt, StreamExt};
use hft_core::{
    AssetClass, ComplianceContext, OrderType, Price, ProductType, Quantity, Side, Symbol,
    TimeInForce, VenueId, VenueSymbol,
};
use hft_evm_chain_feed::speculative::receipts_match_header;
use hft_evm_chain_feed::{
    apply_onchain_fault_to_engine, apply_onchain_fault_to_feed_validity,
    clear_onchain_fault_on_engine, clear_onchain_fault_on_feed_validity, compute_logs_bloom,
    compute_receipts_log_digest, decode_erc20_decimals, format_hex_u64, parse_hex_u64,
    AtomicFileBackfillSink, BackfillBatch, BackfillCommitSink, BatchRpcRequest, BatchRpcResponse,
    BlockBackfillCoordinator, BlockTag, ChainFeedEvent, ChainFinalityProfile, EvmBlockHeader,
    EvmFeedError, EvmLog, EvmRpcTransport, EvmTransactionReceipt, HttpEvmRpcClient,
    HttpEvmRpcClientConfig, InMemoryBackfillSink, OnchainFeedFault, OnchainFeedMetricsAtomic,
    PromotedBatchSummary, ReorgCheckOutcome, ReorgRingBuffer, SpeculativeHeadProcessor,
    TrackedBlockEntry, VerifiedBackfillBlock,
};
use ports::{BookLevel, MarketEvent, MarketSnapshot, OrderIntent, TopOfBook};
use rust_decimal::Decimal;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;

async fn spawn_http_json_rpc_mock<F>(
    handler: F,
) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>)
where
    F: Fn(&str, usize) -> String + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind tcp");
    let addr = listener.local_addr().expect("local addr");
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = Arc::clone(&hits);
    let handler = Arc::new(handler);

    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let hit_num = hits_clone.fetch_add(1, Ordering::SeqCst) + 1;
            let handler = Arc::clone(&handler);
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let mut header_end = None;
                let mut content_len = 0usize;
                loop {
                    let Ok(n) = stream.read(&mut tmp).await else {
                        return;
                    };
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if header_end.is_none() {
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            header_end = Some(pos + 4);
                            let headers = String::from_utf8_lossy(&buf[..pos]);
                            for line in headers.lines() {
                                if let Some((k, v)) = line.split_once(':') {
                                    if k.eq_ignore_ascii_case("content-length") {
                                        content_len = v.trim().parse().unwrap_or(0);
                                    }
                                }
                            }
                        }
                    }
                    if let Some(end) = header_end {
                        if buf.len() >= end + content_len {
                            break;
                        }
                    }
                }
                let body = header_end
                    .map(|end| String::from_utf8_lossy(&buf[end..]).into_owned())
                    .unwrap_or_default();
                let resp_body = handler(&body, hit_num);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    resp_body.len(),
                    resp_body
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });

    (format!("http://{addr}"), hits, handle)
}

fn make_real_block_and_receipts(
    number: u64,
    seed: u8,
    parent_hash: B256,
    tx_count: usize,
) -> (EvmBlockHeader, Vec<EvmTransactionReceipt>) {
    let block_hash = keccak256([seed, (number & 0xff) as u8]);
    let mut tx_hashes = Vec::with_capacity(tx_count);
    let mut receipts = Vec::with_capacity(tx_count);
    let mut combined_bloom = Bloom::ZERO;

    for idx in 0..tx_count {
        let tx_hash = keccak256([seed.wrapping_add(1), (number & 0xff) as u8, idx as u8]);
        tx_hashes.push(tx_hash);
        let log = EvmLog {
            address: address!("2222222222222222222222222222222222222222"),
            topics: vec![keccak256([seed, idx as u8, 0x55])],
            data: Bytes::from(vec![seed, idx as u8]),
            block_number: number,
            block_hash,
            transaction_hash: tx_hash,
            transaction_index: idx as u64,
            log_index: idx as u64,
            removed: false,
        };
        let logs = vec![log];
        let logs_bloom = compute_logs_bloom(&logs);
        for (dst, src) in combined_bloom.0.iter_mut().zip(logs_bloom.0.iter()) {
            *dst |= *src;
        }
        receipts.push(EvmTransactionReceipt {
            transaction_hash: tx_hash,
            transaction_index: idx as u64,
            block_hash,
            block_number: number,
            status: true,
            logs_bloom,
            logs,
        });
    }

    let header = EvmBlockHeader {
        number,
        hash: block_hash,
        parent_hash,
        timestamp: 1_765_000_000 + number * 12,
        logs_bloom: combined_bloom,
        transactions: Some(tx_hashes),
    };
    (header, receipts)
}

fn header_to_rpc_json(header: &EvmBlockHeader, include_txs: bool) -> Value {
    let mut obj = serde_json::Map::new();
    obj.insert(
        "number".into(),
        Value::String(format_hex_u64(header.number)),
    );
    obj.insert("hash".into(), Value::String(format!("{:#x}", header.hash)));
    obj.insert(
        "parentHash".into(),
        Value::String(format!("{:#x}", header.parent_hash)),
    );
    obj.insert(
        "timestamp".into(),
        Value::String(format_hex_u64(header.timestamp)),
    );
    obj.insert(
        "logsBloom".into(),
        Value::String(format!("{:#x}", header.logs_bloom)),
    );
    if include_txs {
        if let Some(txs) = &header.transactions {
            obj.insert(
                "transactions".into(),
                Value::Array(
                    txs.iter()
                        .map(|h| Value::String(format!("{h:#x}")))
                        .collect(),
                ),
            );
        }
    }
    Value::Object(obj)
}

fn receipts_to_rpc_json(receipts: &[EvmTransactionReceipt]) -> Value {
    Value::Array(
        receipts
            .iter()
            .map(|r| {
                json!({
                    "transactionHash": format!("{:#x}", r.transaction_hash),
                    "transactionIndex": format_hex_u64(r.transaction_index),
                    "blockHash": format!("{:#x}", r.block_hash),
                    "blockNumber": format_hex_u64(r.block_number),
                    "status": if r.status { "0x1" } else { "0x0" },
                    "logsBloom": format!("{:#x}", r.logs_bloom),
                    "logs": r.logs.iter().map(|l| json!({
                        "address": format!("{:#x}", l.address),
                        "topics": l.topics.iter().map(|t| format!("{t:#x}")).collect::<Vec<_>>(),
                        "data": format!("{:#x}", l.data),
                        "blockNumber": format_hex_u64(l.block_number),
                        "blockHash": format!("{:#x}", l.block_hash),
                        "transactionHash": format!("{:#x}", l.transaction_hash),
                        "transactionIndex": format_hex_u64(l.transaction_index),
                        "logIndex": format_hex_u64(l.log_index),
                        "removed": l.removed,
                    })).collect::<Vec<_>>(),
                })
            })
            .collect(),
    )
}

/// [P1-1] Proves over real local TCP HTTP that explicit `"result": null` decodes as `Ok(None)`,
/// omitted `"result"` fails closed with `RpcProtocol`, and `SpeculativeHeadProcessor` retries all
/// `bloom_retry_max_attempts` on null receipts before emitting `BloomVerificationTimeout` and
/// tripping `FeedValidityGate`.
#[tokio::test]
async fn p1_1_http_null_result_vs_missing_result_and_bloom_retry_timeout() {
    let (url, hits, server) = spawn_http_json_rpc_mock(|body, _| {
        let req: Value = serde_json::from_str(body).expect("parse req");
        let id = req["id"].as_u64().unwrap();
        let method = req["method"].as_str().unwrap_or("");
        if method == "eth_chainId" {
            // Omitted "result" field must still fail closed with RpcProtocol!
            return json!({"jsonrpc": "2.0", "id": id}).to_string();
        }
        json!({"jsonrpc": "2.0", "id": id, "result": null}).to_string()
    })
    .await;

    let client = Arc::new(
        HttpEvmRpcClient::new(HttpEvmRpcClientConfig::new(url).with_timeout_ms(2_000))
            .expect("client"),
    );

    assert_eq!(
        client
            .eth_get_block_by_number(BlockTag::Latest)
            .await
            .expect("explicit null block -> Ok(None)"),
        None
    );
    let probe_hash = keccak256(b"null-receipts-block");
    assert_eq!(
        client
            .eth_get_block_receipts(probe_hash)
            .await
            .expect("explicit null receipts -> Ok(None)"),
        None
    );
    let missing_err = client
        .eth_chain_id()
        .await
        .expect_err("omitted result field must fail closed");
    assert!(
        matches!(missing_err, EvmFeedError::RpcProtocol(ref msg) if msg.contains("missing result")),
        "unexpected error: {missing_err:?}"
    );

    let hits_before_spec = hits.load(Ordering::SeqCst);
    let metrics = Arc::new(OnchainFeedMetricsAtomic::new());
    let profile = ChainFinalityProfile::eth_l1().with_bloom_retry(0, 4);
    let mut processor =
        SpeculativeHeadProcessor::new(profile, Arc::clone(&client), Arc::clone(&metrics))
            .expect("processor");
    let (header, _) = make_real_block_and_receipts(700, 1, B256::ZERO, 1);

    let events = processor
        .process_new_head(header.clone())
        .await
        .expect("null receipts retry must not abort as protocol error");
    assert_eq!(hits.load(Ordering::SeqCst) - hits_before_spec, 4);
    assert_eq!(metrics.bloom_retry_timeouts(), 1);
    assert!(matches!(
        events.as_slice(),
        [ChainFeedEvent::BloomVerificationTimeout {
            chain_id: 1,
            block_number: 700,
            block_hash,
        }] if *block_hash == header.hash
    ));

    let fault = OnchainFeedFault::from_feed_event(&events[0]).expect("fault");
    let mut gate = FeedValidityGate::new(FeedValidityConfig::default());
    let outcome =
        apply_onchain_fault_to_feed_validity(&mut gate, &fault, VenueId::BINANCE, None, 1_000);
    assert!(outcome.entered_gapped);
    assert!(outcome.should_cancel_open_orders);

    server.abort();
}

/// [P1-2] Proves `receipts_match_header` rejects every duplicate, gapped, truncated, dropped-log,
/// forged-log, `removed: true`, and tx-hash-mismatched payload, and proves WS `newHeads` headers
/// lacking `transactions` fetch and bind the full tx-hash list over real HTTP before accepting.
#[tokio::test]
async fn p1_2_receipt_completeness_log_bloom_recomputation_and_ws_header_tx_binding() {
    let (header, receipts) = make_real_block_and_receipts(800, 7, B256::ZERO, 2);
    assert!(receipts_match_header(&header, &receipts));

    // 1. Duplicate receipt [tx0, tx0].
    assert!(!receipts_match_header(
        &header,
        &[receipts[0].clone(), receipts[0].clone()]
    ));

    // 2. Gapped indices [tx0(idx=0), tx2(idx=2)].
    let mut gapped = receipts.clone();
    gapped[1].transaction_index = 2;
    gapped[1].logs[0].transaction_index = 2;
    assert!(!receipts_match_header(&header, &gapped));

    // 3. Missing index 0 [tx1(idx=1)].
    let mut single_header = header.clone();
    single_header.transactions = None;
    single_header.logs_bloom = receipts[1].logs_bloom;
    assert!(!receipts_match_header(
        &single_header,
        &[receipts[1].clone()]
    ));

    // 4. Non-zero receipt.logs_bloom == header.logs_bloom with empty logs array!
    let mut dropped_logs = receipts.clone();
    dropped_logs[0].logs.clear();
    assert!(!receipts_match_header(&header, &dropped_logs));

    // 5. Log with removed: true.
    let mut removed_log = receipts.clone();
    removed_log[0].logs[0].removed = true;
    assert!(!receipts_match_header(&header, &removed_log));

    // 6. Log with forged block_hash / transaction_hash / duplicate log_index.
    let mut forged_log_block = receipts.clone();
    forged_log_block[0].logs[0].block_hash = keccak256(b"forged-block");
    assert!(!receipts_match_header(&header, &forged_log_block));

    let mut forged_log_tx = receipts.clone();
    forged_log_tx[0].logs[0].transaction_hash = keccak256(b"forged-tx");
    assert!(!receipts_match_header(&header, &forged_log_tx));

    let mut dup_log_idx = receipts.clone();
    dup_log_idx[1].logs[0].log_index = dup_log_idx[0].logs[0].log_index;
    assert!(!receipts_match_header(&header, &dup_log_idx));

    // 7. Trailing zero-bloom tx omitted when header.transactions has 2 txs!
    let mut header_with_extra_zero_tx = header.clone();
    let extra_tx = keccak256(b"zero-bloom-transfer-tx");
    header_with_extra_zero_tx.transactions = Some(vec![
        receipts[0].transaction_hash,
        receipts[1].transaction_hash,
        extra_tx,
    ]);
    assert!(!receipts_match_header(
        &header_with_extra_zero_tx,
        &receipts
    ));

    // 8. Wrong tx hash at index 1.
    let mut wrong_tx_hash_header = header.clone();
    wrong_tx_hash_header.transactions = Some(vec![receipts[0].transaction_hash, extra_tx]);
    assert!(!receipts_match_header(&wrong_tx_hash_header, &receipts));

    // 9. WS newHeads header (transactions == None) fetches full block by number over HTTP & verifies!
    let hdr_for_srv = header.clone();
    let rcp_for_srv = receipts.clone();
    let (url, _, server) = spawn_http_json_rpc_mock(move |body, _| {
        let req: Value = serde_json::from_str(body).expect("req");
        let id = req["id"].as_u64().unwrap();
        match req["method"].as_str().unwrap_or("") {
            "eth_getBlockByNumber" => json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": header_to_rpc_json(&hdr_for_srv, true)
            })
            .to_string(),
            "eth_getBlockReceipts" => json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": receipts_to_rpc_json(&rcp_for_srv)
            })
            .to_string(),
            other => panic!("unexpected RPC method {other}"),
        }
    })
    .await;

    let client = Arc::new(
        HttpEvmRpcClient::new(HttpEvmRpcClientConfig::new(url).with_timeout_ms(2_000))
            .expect("client"),
    );
    let metrics = Arc::new(OnchainFeedMetricsAtomic::new());
    let mut processor = SpeculativeHeadProcessor::new(
        ChainFinalityProfile::eth_l1().with_bloom_retry(0, 2),
        client,
        metrics,
    )
    .expect("processor");

    let mut ws_header_without_txs = header.clone();
    ws_header_without_txs.transactions = None;
    let events = processor
        .process_new_head(ws_header_without_txs)
        .await
        .expect("ws header resolves tx list");
    assert!(matches!(
        events.as_slice(),
        [ChainFeedEvent::SpeculativeBlock { header: emitted, .. }]
            if emitted.transactions == header.transactions
    ));
    server.abort();
}

/// [P1-3] Proves `AtomicFileBackfillSink::promote` is content-addressed and strictly no-clobber:
/// re-promoting identical bytes is idempotent, promoting a conflicting reorg batch for the same
/// block range preserves prior evidence untouched, and content collision at the same path fails closed.
#[test]
fn p1_3_atomic_backfill_sink_is_content_addressed_and_never_clobbers() {
    let dir = TempDir::new().expect("tempdir");
    let sink = AtomicFileBackfillSink::new(dir.path()).expect("sink");

    let (h1, r1) = make_real_block_and_receipts(1000, 1, B256::ZERO, 1);
    let b1 = BackfillBatch {
        chain_id: 8453,
        from_block: 1000,
        to_block: 1000,
        blocks: vec![VerifiedBackfillBlock {
            events_digest: compute_receipts_log_digest(&r1),
            header: h1,
            receipts: r1,
        }],
    };
    let (h2, r2) = make_real_block_and_receipts(1000, 2, B256::ZERO, 1);
    let b2 = BackfillBatch {
        chain_id: 8453,
        from_block: 1000,
        to_block: 1000,
        blocks: vec![VerifiedBackfillBlock {
            events_digest: compute_receipts_log_digest(&r2),
            header: h2,
            receipts: r2,
        }],
    };

    let (name1, bytes1, _) = AtomicFileBackfillSink::serialize_batch(&b1).expect("ser b1");
    let (name2, bytes2, _) = AtomicFileBackfillSink::serialize_batch(&b2).expect("ser b2");
    assert_ne!(name1, name2);

    sink.promote(b1.clone()).expect("promote b1");
    // Re-promoting identical batch is an idempotent no-op.
    sink.promote(b1.clone()).expect("idempotent re-promote b1");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);

    // Promoting conflicting batch B2 preserves B1 intact alongside B2 (content-addressed)!
    sink.promote(b2).expect("promote conflicting b2");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    assert_eq!(std::fs::read(dir.path().join(&name1)).unwrap(), bytes1);
    assert_eq!(std::fs::read(dir.path().join(&name2)).unwrap(), bytes2);

    // Tampered file at the exact content-addressed path fails closed (never overwrites).
    let dir2 = TempDir::new().expect("tempdir2");
    let sink2 = AtomicFileBackfillSink::new(dir2.path()).expect("sink2");
    std::fs::write(dir2.path().join(&name1), b"corrupted-prior-evidence\n").unwrap();
    let err = sink2
        .promote(b1)
        .expect_err("must refuse to clobber mismatched content at same target");
    assert!(matches!(err, EvmFeedError::Io(ref msg) if msg.contains("refusing to clobber")));
    assert_eq!(
        std::fs::read(dir2.path().join(&name1)).unwrap(),
        b"corrupted-prior-evidence\n"
    );
}

/// [P1-4] Proves `ReorgRingBuffer::verify_canonical` and `SpeculativeHeadProcessor::verify_canonical_head`
/// fail closed when a canonical block was evicted from the ring or the ring is empty (never
/// silently emitting `CanonicalBlockVerified`), increment `reorg_resync_count`, and trip `FeedValidityGate`.
#[tokio::test]
async fn p1_4_evicted_and_empty_ring_canonical_verification_fails_closed() {
    let mut ring = ReorgRingBuffer::new(2).expect("ring");
    let (b100, r100) = make_real_block_and_receipts(100, 1, B256::ZERO, 1);
    let (b101, r101) = make_real_block_and_receipts(101, 2, b100.hash, 1);
    let (b102, r102) = make_real_block_and_receipts(102, 3, b101.hash, 1);
    let (b100_forged, r100_forged) = make_real_block_and_receipts(100, 99, B256::ZERO, 1);

    // Empty ring MUST fail closed (never Ok(())).
    let empty_err = ring
        .verify_canonical(&b100_forged, compute_receipts_log_digest(&r100_forged))
        .expect_err("empty ring must fail closed");
    assert!(matches!(
        empty_err,
        ReorgCheckOutcome::HistoryEvicted {
            block_number: 100,
            requires_resync: true,
            ..
        }
    ));

    // Ingest 100, 101, 102 into capacity=2 ring -> evicts unverified 100!
    for (hdr, rcp) in [(&b100, &r100), (&b101, &r101), (&b102, &r102)] {
        assert_eq!(
            ring.ingest_speculative(TrackedBlockEntry {
                number: hdr.number,
                hash: hdr.hash,
                parent_hash: hdr.parent_hash,
                logs_bloom: hdr.logs_bloom,
                events_digest: compute_receipts_log_digest(rcp),
                finalized: false,
            }),
            ReorgCheckOutcome::Appended
        );
    }
    assert_eq!(ring.lowest_tracked_block(), Some(101));
    assert_eq!(ring.highest_evicted_unverified_block(), Some(100));

    assert!(matches!(
        ring.verify_canonical(&b102, compute_receipts_log_digest(&r102)),
        Err(ReorgCheckOutcome::HistoryEvicted {
            requires_resync: true,
            ..
        })
    ));
    assert!(!ring.get_by_number(102).unwrap().finalized);

    let evicted_err = ring
        .verify_canonical(&b100_forged, compute_receipts_log_digest(&r100_forged))
        .expect_err("evicted unverified block must fail closed");
    assert!(matches!(
        evicted_err,
        ReorgCheckOutcome::HistoryEvicted {
            block_number: 100,
            lowest_tracked_block: Some(101),
            highest_evicted_unverified_block: Some(100),
            requires_resync: true,
            ..
        }
    ));

    // End-to-end via SpeculativeHeadProcessor + HTTP mock -> emits ReorgDetected, NOT CanonicalBlockVerified!
    let b100_c = b100.clone();
    let r100_c = r100.clone();
    let b101_c = b101.clone();
    let r101_c = r101.clone();
    let b102_c = b102.clone();
    let r102_c = r102.clone();
    let forged_c = b100_forged.clone();
    let forged_rcp_c = r100_forged.clone();
    let (url, _, server) = spawn_http_json_rpc_mock(move |body, _| {
        let req: Value = serde_json::from_str(body).expect("req");
        let id = req["id"].as_u64().unwrap();
        match req["method"].as_str().unwrap_or("") {
            "eth_getBlockByNumber" => {
                let tag = req["params"][0].as_str().unwrap_or("");
                let hdr = if tag == "finalized" {
                    &forged_c
                } else {
                    &b100_c
                };
                json!({"jsonrpc": "2.0", "id": id, "result": header_to_rpc_json(hdr, true)})
                    .to_string()
            }
            "eth_getBlockReceipts" => {
                let h = req["params"][0].as_str().unwrap_or("");
                let rcp = if h == format!("{:#x}", b100_c.hash) {
                    &r100_c
                } else if h == format!("{:#x}", b101_c.hash) {
                    &r101_c
                } else if h == format!("{:#x}", b102_c.hash) {
                    &r102_c
                } else {
                    &forged_rcp_c
                };
                json!({"jsonrpc": "2.0", "id": id, "result": receipts_to_rpc_json(rcp)}).to_string()
            }
            other => panic!("unexpected {other}"),
        }
    })
    .await;

    let client = Arc::new(HttpEvmRpcClient::new(HttpEvmRpcClientConfig::new(url)).expect("client"));
    let metrics = Arc::new(OnchainFeedMetricsAtomic::new());
    let profile = ChainFinalityProfile::eth_l1()
        .with_reorg_ring_capacity(2)
        .with_bloom_retry(0, 2);
    let mut processor =
        SpeculativeHeadProcessor::new(profile, client, Arc::clone(&metrics)).expect("proc");
    processor.process_new_head(b100).await.unwrap();
    processor.process_new_head(b101).await.unwrap();
    processor.process_new_head(b102).await.unwrap();

    let canon_events = processor.verify_canonical_head().await.unwrap();
    assert_eq!(metrics.reorg_resync_count(), 1);
    assert!(matches!(
        canon_events.as_slice(),
        [ChainFeedEvent::ReorgDetected {
            chain_id: 1,
            requires_resync: true,
            new_tip_hash,
            ..
        }] if *new_tip_hash == b100_forged.hash
    ));
    let fault = OnchainFeedFault::from_feed_event(&canon_events[0]).expect("fault");
    let mut gate = FeedValidityGate::new(FeedValidityConfig::default());
    let outcome =
        apply_onchain_fault_to_feed_validity(&mut gate, &fault, VenueId::BINANCE, None, 2_000);
    assert!(outcome.entered_gapped);
    assert!(outcome.should_cancel_open_orders);
    server.abort();
}

/// [P1-5] Proves `HttpEvmRpcClient::batch_state_queries` rejects duplicate IDs (preventing RPC
/// error masking), mismatched envelope counts, and non-u64/unexpected IDs, while accepting valid
/// out-of-order batch responses in exact query order.
#[tokio::test]
async fn p1_5_batch_state_queries_rejects_duplicate_ids_and_malformed_envelopes() {
    let target = address!("3333333333333333333333333333333333333333");
    let slot = keccak256(b"slot0");

    // 1. Duplicate ID masking an earlier RPC error (exact review reproducer!).
    let (url_dup, _, srv_dup) = spawn_http_json_rpc_mock(|body, _| {
        let reqs: Vec<Value> = serde_json::from_str(body).expect("batch req");
        let id0 = reqs[0]["id"].as_u64().unwrap();
        json!([
            {"jsonrpc": "2.0", "id": id0, "error": {"code": -32000, "message": "execution reverted"}},
            {"jsonrpc": "2.0", "id": id0, "result": "0xdeadbeef"}
        ])
        .to_string()
    })
    .await;
    let client_dup = HttpEvmRpcClient::new(HttpEvmRpcClientConfig::new(url_dup)).unwrap();
    let err = client_dup
        .batch_state_queries(&[BatchRpcRequest::EthCall {
            to: target,
            data: Bytes::from_static(&[0x01]),
            block: BlockTag::Latest,
        }])
        .await
        .expect_err("duplicate ID / count mismatch must fail closed");
    assert!(matches!(err, EvmFeedError::RpcProtocol(_)));

    // Same length (2 queries, 2 responses) but duplicate ID [id0, id0] masking error!
    let err2 = client_dup
        .batch_state_queries(&[
            BatchRpcRequest::EthCall {
                to: target,
                data: Bytes::from_static(&[0x01]),
                block: BlockTag::Latest,
            },
            BatchRpcRequest::EthGetStorageAt {
                address: target,
                slot,
                block: BlockTag::Latest,
            },
        ])
        .await
        .expect_err("same-len duplicate ID must fail closed");
    assert!(
        matches!(err2, EvmFeedError::RpcProtocol(ref msg) if msg.contains("duplicate response id")),
        "unexpected error: {err2:?}"
    );
    srv_dup.abort();

    // 2. Non-u64 ID rejected fail-closed.
    let (url_bad_id, _, srv_bad_id) = spawn_http_json_rpc_mock(|_, _| {
        json!([{"jsonrpc": "2.0", "id": "1", "result": "0xdeadbeef"}]).to_string()
    })
    .await;
    let client_bad_id = HttpEvmRpcClient::new(HttpEvmRpcClientConfig::new(url_bad_id)).unwrap();
    let err_bad_id = client_bad_id
        .batch_state_queries(&[BatchRpcRequest::EthCall {
            to: target,
            data: Bytes::from_static(&[0x01]),
            block: BlockTag::Latest,
        }])
        .await
        .expect_err("non-u64 ID must fail closed");
    assert!(matches!(err_bad_id, EvmFeedError::RpcProtocol(_)));
    srv_bad_id.abort();

    // 3. Valid out-of-order batch response reassembles in exact query order.
    let expected_storage = keccak256(b"storage-val");
    let (url_ok, _, srv_ok) = spawn_http_json_rpc_mock(move |body, _| {
        let reqs: Vec<Value> = serde_json::from_str(body).expect("batch req");
        let id0 = reqs[0]["id"].as_u64().unwrap();
        let id1 = reqs[1]["id"].as_u64().unwrap();
        json!([
            {"jsonrpc": "2.0", "id": id1, "result": format!("{expected_storage:#x}")},
            {"jsonrpc": "2.0", "id": id0, "result": "0xdeadbeef"}
        ])
        .to_string()
    })
    .await;
    let client_ok = HttpEvmRpcClient::new(HttpEvmRpcClientConfig::new(url_ok)).unwrap();
    let out = client_ok
        .batch_state_queries(&[
            BatchRpcRequest::EthCall {
                to: target,
                data: Bytes::from_static(&[0x01]),
                block: BlockTag::Latest,
            },
            BatchRpcRequest::EthGetStorageAt {
                address: target,
                slot,
                block: BlockTag::Latest,
            },
        ])
        .await
        .expect("out-of-order valid batch succeeds");
    assert_eq!(
        out,
        vec![
            BatchRpcResponse::Bytes(Bytes::from_static(&[0xde, 0xad, 0xbe, 0xef])),
            BatchRpcResponse::Storage(expected_storage),
        ]
    );
    srv_ok.abort();
}

/// [P2-2] Proves `HttpEvmRpcClient::subscribe_new_heads` awaits and validates the `eth_subscribe`
/// handshake response (failing immediately on RPC error) and closes cleanly on malformed frames.
#[tokio::test]
async fn p2_2_ws_subscribe_new_heads_validates_handshake_and_malformed_frames() {
    // 1. WS server rejects eth_subscribe with JSON-RPC error -> fails immediately!
    let err_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let err_addr = err_listener.local_addr().unwrap();
    let err_srv = tokio::spawn(async move {
        let (stream, _) = err_listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        if let Some(Ok(Message::Text(req))) = ws.next().await {
            let v: Value = serde_json::from_str(req.as_str()).unwrap();
            let id = v["id"].as_u64().unwrap();
            let reply = json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {"code": -32601, "message": "eth_subscribe not supported"}
            })
            .to_string();
            let _ = ws.send(Message::Text(reply.into())).await;
        }
    });

    let err_client = HttpEvmRpcClient::new(
        HttpEvmRpcClientConfig::new("http://127.0.0.1:1")
            .with_ws_url(format!("ws://{err_addr}"))
            .with_timeout_ms(2_000),
    )
    .unwrap();
    let err = err_client
        .subscribe_new_heads(8)
        .await
        .expect_err("WS eth_subscribe RPC error must fail immediately");
    assert!(matches!(err, EvmFeedError::RpcRemote { code: -32601, .. }));
    err_srv.abort();

    // 2. Valid ack -> delivers newHeads header, then closes cleanly on malformed eth_subscription frame!
    let (sample_hdr, _) = make_real_block_and_receipts(901, 4, B256::ZERO, 1);
    let sample_hdr_srv = sample_hdr.clone();
    let ok_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ok_addr = ok_listener.local_addr().unwrap();
    let ok_srv = tokio::spawn(async move {
        let (stream, _) = ok_listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        if let Some(Ok(Message::Text(req))) = ws.next().await {
            let v: Value = serde_json::from_str(req.as_str()).unwrap();
            let id = v["id"].as_u64().unwrap();
            let ack = json!({"jsonrpc": "2.0", "id": id, "result": "0xsub99"}).to_string();
            ws.send(Message::Text(ack.into())).await.unwrap();
            let valid_notif = json!({
                "jsonrpc": "2.0",
                "method": "eth_subscription",
                "params": {
                    "subscription": "0xsub99",
                    "result": header_to_rpc_json(&sample_hdr_srv, false)
                }
            })
            .to_string();
            ws.send(Message::Text(valid_notif.into())).await.unwrap();
            // Send a malformed eth_subscription notification -> client must close stream fail-closed!
            let bad_notif = json!({
                "jsonrpc": "2.0",
                "method": "eth_subscription",
                "params": {"subscription": "0xsub99", "result": {"number": "not-hex"}}
            })
            .to_string();
            ws.send(Message::Text(bad_notif.into())).await.unwrap();
        }
    });

    let ok_client = HttpEvmRpcClient::new(
        HttpEvmRpcClientConfig::new("http://127.0.0.1:1")
            .with_ws_url(format!("ws://{ok_addr}"))
            .with_timeout_ms(2_000),
    )
    .unwrap();
    let (mut rx, handle) = ok_client
        .subscribe_new_heads(8)
        .await
        .expect("valid WS subscribe handshake");
    let got = rx.recv().await.expect("valid newHeads header");
    assert_eq!(got.number, 901);
    assert_eq!(got.hash, sample_hdr.hash);
    assert_eq!(got.transactions, None);
    // Malformed frame terminates reader loop cleanly (rx yields None rather than hanging).
    assert_eq!(rx.recv().await, None);
    let _ = handle.await;
    ok_srv.abort();
}

/// [P2-3, P2-5, P2-6] Proves direct `decode_erc20_decimals` ceiling (`<= 36`), strict hex parsing
/// rejecting `"0x+1"`, checked backfill arithmetic on `0..=u64::MAX`, and `Acquire`-first metrics.
#[tokio::test]
async fn p2_3_p2_5_p2_6_decoder_hex_checked_backfill_and_metrics_hardening() {
    // [P2-3] decode_erc20_decimals rejects 37..=255 directly.
    let mut word_37 = [0u8; 32];
    word_37[31] = 37;
    assert!(matches!(
        decode_erc20_decimals(&word_37),
        Err(EvmFeedError::AbiDecode(_))
    ));
    let mut word_36 = [0u8; 32];
    word_36[31] = 36;
    assert_eq!(decode_erc20_decimals(&word_36).unwrap(), 36);

    // [P2-5] parse_hex_u64 rejects leading '+' / '-' / non-hex chars.
    assert!(matches!(
        parse_hex_u64("0x+1"),
        Err(EvmFeedError::RpcProtocol(_))
    ));
    assert!(matches!(
        parse_hex_u64("0x-1"),
        Err(EvmFeedError::RpcProtocol(_))
    ));
    assert_eq!(parse_hex_u64("0x0").unwrap(), 0);
    assert_eq!(parse_hex_u64("0x2a").unwrap(), 42);

    // [P2-5] checked arithmetic and chunk cap in backfill prevent u64 overflow and OOM on (0..=u64::MAX).
    assert!(matches!(
        hft_evm_chain_feed::backfill::checked_block_span(0, u64::MAX),
        Err(EvmFeedError::InvalidConfig(_))
    ));
    let dummy_client =
        Arc::new(HttpEvmRpcClient::new(HttpEvmRpcClientConfig::new("http://127.0.0.1:1")).unwrap());
    let cap_err =
        BlockBackfillCoordinator::new(ChainFinalityProfile::base_l2(), dummy_client, u64::MAX)
            .err()
            .expect("oversized max_chunk_blocks must fail closed");
    assert!(matches!(cap_err, EvmFeedError::InvalidConfig(_)));

    // [P2-6] OnchainFeedMetricsAtomic::snapshot captures consistent Acquire-ordered counters.
    let metrics = OnchainFeedMetricsAtomic::new();
    metrics.record_reorg_resync();
    metrics.record_window_drift();
    metrics.record_bloom_retry_timeout();
    metrics.record_verified_block(123_456);
    let snap = metrics.snapshot(1, "eth_l1");
    assert_eq!(snap.last_verified_block, 123_456);
    assert_eq!(snap.reorg_resync_count, 1);
    assert_eq!(snap.window_drift_count, 1);
    assert_eq!(snap.bloom_retry_timeouts, 1);
}

/// [P1 — Fix Round 2] Proves that on-chain faults (`WindowStateDrift`, `ReorgResyncRequired`,
/// `BloomVerificationTimeout`) latch `FeedValidityGate` fail-closed so normal `Snapshot`/`Quote`
/// traffic past `gap_hold_us` CANNOT auto-recover the symbol until explicit post-resync clear
/// (`clear_onchain_fault_on_feed_validity` / `clear_onchain_fault_on_engine`) + fresh valid seed.
#[test]
fn p1_r2_onchain_fault_latches_feed_validity_until_explicit_resync_clear() {
    let make_snap = |venue: VenueId, sym: &str, ts_us: u64, seq: u64| {
        MarketEvent::Snapshot(MarketSnapshot {
            symbol: Symbol::new(sym),
            timestamp: ts_us,
            bids: vec![BookLevel {
                price: Price(Decimal::from(100)),
                quantity: Quantity(Decimal::from(5)),
            }],
            asks: vec![BookLevel {
                price: Price(Decimal::from(101)),
                quantity: Quantity(Decimal::from(5)),
            }],
            sequence: seq,
            source_venue: Some(venue),
            provider_identity: None,
            timestamps: Default::default(),
            is_synthetic: false,
        })
    };
    let make_quote = |venue: VenueId, sym: &str, ts_us: u64, seq: u64| {
        MarketEvent::Quote(TopOfBook {
            symbol: Symbol::new(sym),
            timestamp: ts_us,
            bid: BookLevel {
                price: Price(Decimal::from(50)),
                quantity: Quantity(Decimal::from(10)),
            },
            ask: BookLevel {
                price: Price(Decimal::from(51)),
                quantity: Quantity(Decimal::from(10)),
            },
            sequence: seq,
            source_venue: Some(venue),
            timestamps: Default::default(),
        })
    };

    let cfg = FeedValidityConfig {
        gap_hold_us: 10_000_000,
        stale_age_us: 30_000_000,
        fresh_age_us: 2_000_000,
        silence_limit_us: 60_000_000,
        ..Default::default()
    };

    // 1. Test all 3 on-chain faults across L2 Snapshot and quote-only symbols.
    let faults = [
        OnchainFeedFault::WindowStateDrift {
            chain_id: 137,
            block_number: 50_000,
            reason: "collateral mismatch".to_string(),
        },
        OnchainFeedFault::ReorgResyncRequired {
            chain_id: 1,
            common_ancestor_block: Some(99),
            old_tip_hash: B256::repeat_byte(0x11),
            new_tip_hash: B256::repeat_byte(0xAA),
        },
        OnchainFeedFault::BloomVerificationTimeout {
            chain_id: 42161,
            block_number: 200,
            block_hash: B256::repeat_byte(0x22),
        },
    ];

    for (idx, fault) in faults.iter().enumerate() {
        let mut gate = FeedValidityGate::new(cfg);
        let sym_l2 = Symbol::new("BTCUSDT");
        let sym_q = Symbol::new("TOKEN-YES");
        let key_l2 = VenueSymbol::new(VenueId::POLYMARKET, sym_l2.clone());
        let key_q = VenueSymbol::new(VenueId::POLYMARKET, sym_q.clone());

        let t0 = 1_000_000_000_u64;
        gate.on_market_event(&make_snap(VenueId::POLYMARKET, "BTCUSDT", t0, 1), t0, false);
        gate.on_market_event(
            &make_quote(VenueId::POLYMARKET, "TOKEN-YES", t0, 1),
            t0,
            false,
        );
        assert!(gate.is_valid(&key_l2));
        assert!(gate.is_valid(&key_q));

        // Venue-wide fault for idx == 0, symbol-scoped for idx > 0.
        let target_sym = if idx == 0 { None } else { Some(&sym_l2) };
        let fault_ts = t0 + 1_000_000;
        let out = apply_onchain_fault_to_feed_validity(
            &mut gate,
            fault,
            VenueId::POLYMARKET,
            target_sym,
            fault_ts,
        );
        assert!(out.entered_gapped);
        assert!(out.should_cancel_open_orders);
        assert!(gate.is_faulted(&key_l2));
        assert!(gate.is_external_fault_latched(&key_l2));

        // Feed valid Snapshot & Quote STRICTLY AFTER gap_hold_us (fault_ts + 20s) without clearing!
        let post_hold_ts = fault_ts + 20_000_000;
        let blocked_out = gate.on_market_event(
            &make_snap(VenueId::POLYMARKET, "BTCUSDT", post_hold_ts, 2),
            post_hold_ts,
            false,
        );
        assert!(
            !blocked_out.recovered_valid,
            "fault #{idx}: normal Snapshot past gap_hold_us must NOT auto-clear latched fault"
        );
        assert!(!gate.is_valid(&key_l2));
        assert!(gate.is_faulted(&key_l2));
        assert!(gate.is_external_fault_latched(&key_l2));

        let mut newly_stale = Vec::new();
        gate.evaluate_silence(post_hold_ts + 1_000_000, &mut newly_stale);
        assert!(
            !gate.is_valid(&key_l2),
            "fault #{idx}: evaluate_silence must NOT auto-recover latched fault"
        );

        if idx == 0 {
            let blocked_q = gate.on_market_event(
                &make_quote(VenueId::POLYMARKET, "TOKEN-YES", post_hold_ts, 2),
                post_hold_ts,
                false,
            );
            assert!(!blocked_q.recovered_valid);
            assert!(!gate.is_valid(&key_q));
            assert!(gate.is_external_fault_latched(&key_q));
        }

        // Explicit clear after resync: clears latch, but symbol stays Gapped until post-resync seed!
        let clear_ts = post_hold_ts + 2_000_000;
        let cleared = clear_onchain_fault_on_feed_validity(
            &mut gate,
            VenueId::POLYMARKET,
            target_sym,
            clear_ts,
        );
        assert!(cleared >= 1);
        assert!(!gate.is_external_fault_latched(&key_l2));
        assert!(
            !gate.is_valid(&key_l2),
            "fault #{idx}: pre-clear snapshot must not satisfy post-resync reseed requirement"
        );

        // Fresh valid post-resync Snapshot recovers cleanly to Valid!
        let resync_ts = clear_ts + 1_000_000;
        let recovered = gate.on_market_event(
            &make_snap(VenueId::POLYMARKET, "BTCUSDT", resync_ts, 3),
            resync_ts,
            false,
        );
        assert!(recovered.recovered_valid);
        assert!(gate.is_valid(&key_l2));
        if idx == 0 {
            let recovered_q = gate.on_market_event(
                &make_quote(VenueId::POLYMARKET, "TOKEN-YES", resync_ts, 3),
                resync_ts,
                false,
            );
            assert!(recovered_q.recovered_valid);
            assert!(gate.is_valid(&key_q));
        }
    }

    // 2. End-to-end Engine bridge: apply_onchain_fault_to_engine latches and clear_onchain_fault_on_engine unlocks.
    let eng_cfg = EngineConfig {
        feed_validity: cfg,
        ..Default::default()
    };
    let mut engine = Engine::new(eng_cfg);
    let sym = Symbol::new("BTCUSDT");
    let key = VenueSymbol::new(VenueId::POLYMARKET, sym.clone());
    let t0 = 2_000_000_000_u64;
    engine.feed_validity_mut().on_market_event(
        &make_snap(VenueId::POLYMARKET, "BTCUSDT", t0, 1),
        t0,
        false,
    );
    assert!(engine.feed_validity().is_valid(&key));

    let fault_out = apply_onchain_fault_to_engine(
        &mut engine,
        &faults[0],
        VenueId::POLYMARKET,
        Some(&sym),
        t0 + 1_000_000,
    );
    assert!(fault_out.should_cancel_open_orders);
    assert!(engine.feed_validity().is_external_fault_latched(&key));

    let t_after_hold = t0 + 25_000_000;
    engine.feed_validity_mut().on_market_event(
        &make_snap(VenueId::POLYMARKET, "BTCUSDT", t_after_hold, 2),
        t_after_hold,
        false,
    );
    assert!(
        !engine.feed_validity().is_valid(&key),
        "Engine latched fault must remain blocked after Snapshot past gap_hold_us"
    );

    assert_eq!(
        clear_onchain_fault_on_engine(
            &mut engine,
            VenueId::POLYMARKET,
            Some(&sym),
            t_after_hold + 1_000_000
        ),
        1
    );
    assert!(!engine.feed_validity().is_valid(&key));
    let t_resync = t_after_hold + 2_000_000;
    engine.feed_validity_mut().on_market_event(
        &make_snap(VenueId::POLYMARKET, "BTCUSDT", t_resync, 3),
        t_resync,
        false,
    );
    assert!(engine.feed_validity().is_valid(&key));
}

/// [P1 — Fix Round 3] Proves a venue-wide on-chain external fault latch blocks untracked symbols
/// even when those symbols subsequently enter via `on_crossed_quote`, symbol-level `on_disconnect`,
/// or `register_symbol`, and blocks recovery + order admission until venue-wide `clear_external_fault`.
#[test]
fn p1_r3_venue_wide_external_fault_blocks_untracked_crossed_quote_and_symbol_gap_bypass() {
    let mut gate = FeedValidityGate::new(FeedValidityConfig {
        gap_hold_us: 10_000_000,
        stale_age_us: 30_000_000,
        fresh_age_us: 2_000_000,
        silence_limit_us: 60_000_000,
        ..Default::default()
    });
    let fault = OnchainFeedFault::WindowStateDrift {
        chain_id: 137,
        block_number: 99_999,
        reason: "venue-wide collateral drift".to_string(),
    };
    let t0 = 5_000_000_000_u64;
    let out =
        apply_onchain_fault_to_feed_validity(&mut gate, &fault, VenueId::POLYMARKET, None, t0);
    assert!(out.entered_gapped);
    assert!(out.should_cancel_open_orders);

    // Three brand-new untracked symbols enter via on_crossed_quote, symbol-level on_disconnect,
    // and register_symbol BEFORE any market data arrives!
    let sym_cross = Symbol::new("NEW-CROSS");
    let sym_gap = Symbol::new("NEW-GAP");
    let sym_reg = Symbol::new("NEW-REG");
    let key_cross = VenueSymbol::new(VenueId::POLYMARKET, sym_cross.clone());
    let key_gap = VenueSymbol::new(VenueId::POLYMARKET, sym_gap.clone());
    let key_reg = VenueSymbol::new(VenueId::POLYMARKET, sym_reg.clone());

    gate.on_crossed_quote(key_cross.clone(), t0 + 1_000_000);
    gate.on_disconnect(Some(VenueId::POLYMARKET), Some(&sym_gap), t0 + 1_000_000);
    gate.register_symbol(key_reg.clone());

    for (key, sym) in [
        (&key_cross, &sym_cross),
        (&key_gap, &sym_gap),
        (&key_reg, &sym_reg),
    ] {
        assert!(gate.is_external_fault_latched(key));
        assert!(gate.is_faulted(key));
        assert!(!gate.is_valid(key));
        assert!(gate.is_faulted_for_order(Some(VenueId::POLYMARKET), sym));
        assert!(gate.should_suppress_intent(&make_intent(VenueId::POLYMARKET, sym.as_str())));
    }

    // Valid Quote & Snapshot strictly past gap_hold_us MUST NOT recover any of the 3 symbols!
    let t_after_hold = t0 + 25_000_000;
    let q_out = gate.on_market_event(
        &make_quote(VenueId::POLYMARKET, "NEW-CROSS", t_after_hold, 2),
        t_after_hold,
        false,
    );
    assert!(!q_out.recovered_valid);
    let g_out = gate.on_market_event(
        &make_snap(VenueId::POLYMARKET, "NEW-GAP", t_after_hold, 2),
        t_after_hold,
        false,
    );
    assert!(!g_out.recovered_valid);
    let r_out = gate.on_market_event(
        &make_snap(VenueId::POLYMARKET, "NEW-REG", t_after_hold, 2),
        t_after_hold,
        false,
    );
    assert!(!r_out.recovered_valid);
    for (key, sym) in [
        (&key_cross, &sym_cross),
        (&key_gap, &sym_gap),
        (&key_reg, &sym_reg),
    ] {
        assert!(
            !gate.is_valid(key),
            "untracked symbol {} bypassed venue latch",
            sym.as_str()
        );
        assert!(gate.should_suppress_intent(&make_intent(VenueId::POLYMARKET, sym.as_str())));
    }

    // Symbol-only clear while venue-wide latch is still active MUST STILL keep orders blocked!
    clear_onchain_fault_on_feed_validity(
        &mut gate,
        VenueId::POLYMARKET,
        Some(&sym_cross),
        t_after_hold + 1_000_000,
    );
    gate.on_market_event(
        &make_quote(
            VenueId::POLYMARKET,
            "NEW-CROSS",
            t_after_hold + 2_000_000,
            3,
        ),
        t_after_hold + 2_000_000,
        false,
    );
    assert!(!gate.is_valid(&key_cross));
    assert!(gate.is_external_fault_latched(&key_cross));
    assert!(gate.should_suppress_intent(&make_intent(VenueId::POLYMARKET, "NEW-CROSS")));

    // Explicit venue-wide clear unlocks recovery ONLY upon fresh post-resync valid seed!
    let cleared = clear_onchain_fault_on_feed_validity(
        &mut gate,
        VenueId::POLYMARKET,
        None,
        t_after_hold + 3_000_000,
    );
    assert!(cleared >= 1);
    assert!(!gate.is_valid(&key_cross));
    assert!(!gate.is_valid(&key_gap));
    assert!(!gate.is_valid(&key_reg));

    let t_resync = t_after_hold + 4_000_000;
    assert!(
        gate.on_market_event(
            &make_quote(VenueId::POLYMARKET, "NEW-CROSS", t_resync, 4),
            t_resync,
            false
        )
        .recovered_valid
    );
    assert!(
        gate.on_market_event(
            &make_snap(VenueId::POLYMARKET, "NEW-GAP", t_resync, 4),
            t_resync,
            false
        )
        .recovered_valid
    );
    assert!(
        gate.on_market_event(
            &make_snap(VenueId::POLYMARKET, "NEW-REG", t_resync, 4),
            t_resync,
            false
        )
        .recovered_valid
    );
    for (key, sym) in [
        (&key_cross, &sym_cross),
        (&key_gap, &sym_gap),
        (&key_reg, &sym_reg),
    ] {
        assert!(gate.is_valid(key));
        assert!(!gate.should_suppress_intent(&make_intent(VenueId::POLYMARKET, sym.as_str())));
    }
}

/// [P2 — Fix Round 3] Proves `BlockBackfillCoordinator::backfill_range` drops promoted batch
/// payloads immediately after `sink.promote(batch)` and returns lightweight `PromotedBatchSummary`
/// values across multi-chunk ranges for both `AtomicFileBackfillSink` and `InMemoryBackfillSink`.
#[tokio::test]
async fn p2_r3_backfill_range_returns_lightweight_summaries_across_multi_chunk_file_and_memory_sinks(
) {
    let anchor = keccak256(b"p2-r3-anchor");
    let mut blocks = Vec::new();
    let mut parent = anchor;
    for idx in 0..5_u64 {
        let num = 200 + idx;
        let (hdr, rcp) = make_real_block_and_receipts(num, (idx + 1) as u8, parent, 1);
        parent = hdr.hash;
        blocks.push((hdr, rcp));
    }
    let blocks_arc = Arc::new(blocks);
    let blocks_srv = Arc::clone(&blocks_arc);
    let (url, _, server) = spawn_http_json_rpc_mock(move |body, _| {
        let req: Value = serde_json::from_str(body).expect("req");
        let id = req["id"].as_u64().unwrap();
        match req["method"].as_str().unwrap_or("") {
            "eth_getBlockByNumber" => {
                let tag = req["params"][0].as_str().unwrap_or("");
                let num = parse_hex_u64(tag).expect("hex num");
                let (hdr, _) = blocks_srv
                    .iter()
                    .find(|(h, _)| h.number == num)
                    .expect("block exists");
                json!({"jsonrpc": "2.0", "id": id, "result": header_to_rpc_json(hdr, true)})
                    .to_string()
            }
            "eth_getBlockReceipts" => {
                let hash_hex = req["params"][0].as_str().unwrap_or("");
                let (_, rcp) = blocks_srv
                    .iter()
                    .find(|(h, _)| format!("{:#x}", h.hash) == hash_hex)
                    .expect("receipts exist");
                json!({"jsonrpc": "2.0", "id": id, "result": receipts_to_rpc_json(rcp)}).to_string()
            }
            other => panic!("unexpected rpc method {other}"),
        }
    })
    .await;

    let client = Arc::new(HttpEvmRpcClient::new(HttpEvmRpcClientConfig::new(url)).expect("client"));
    let coordinator = BlockBackfillCoordinator::new(ChainFinalityProfile::base_l2(), client, 2)
        .expect("coordinator with max_chunk_blocks=2");

    let dir = TempDir::new().expect("tempdir");
    let file_sink = AtomicFileBackfillSink::new(dir.path()).expect("file sink");
    let file_summaries: Vec<PromotedBatchSummary> = coordinator
        .backfill_range(200, 204, Some(anchor), &file_sink, |_| Ok(()))
        .await
        .expect("multi-chunk file backfill succeeds");

    assert_eq!(file_summaries.len(), 3);
    assert_eq!(
        (
            file_summaries[0].from_block,
            file_summaries[0].to_block,
            file_summaries[0].block_count
        ),
        (200, 201, 2)
    );
    assert_eq!(
        (
            file_summaries[1].from_block,
            file_summaries[1].to_block,
            file_summaries[1].block_count
        ),
        (202, 203, 2)
    );
    assert_eq!(
        (
            file_summaries[2].from_block,
            file_summaries[2].to_block,
            file_summaries[2].block_count
        ),
        (204, 204, 1)
    );
    assert_eq!(file_summaries[0].tip_hash, blocks_arc[1].0.hash);
    assert_eq!(file_summaries[1].tip_hash, blocks_arc[3].0.hash);
    assert_eq!(file_summaries[2].tip_hash, blocks_arc[4].0.hash);
    assert_ne!(file_summaries[0].events_digest, B256::ZERO);
    assert_ne!(
        file_summaries[0].events_digest,
        file_summaries[1].events_digest
    );
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 3);

    // InMemoryBackfillSink receives all 3 full owned BackfillBatch payloads while backfill_range
    // returns identical lightweight PromotedBatchSummary metadata.
    let mem_sink = InMemoryBackfillSink::new();
    let mem_summaries = coordinator
        .backfill_range(200, 204, Some(anchor), &mem_sink, |_| Ok(()))
        .await
        .expect("multi-chunk in-memory backfill succeeds");
    assert_eq!(mem_summaries, file_summaries);
    assert_eq!(mem_sink.committed_batches().len(), 3);
    assert_eq!(mem_sink.committed_block_count(), 5);
    server.abort();
}

fn make_quote(venue: VenueId, sym: &str, ts_us: u64, seq: u64) -> MarketEvent {
    MarketEvent::Quote(TopOfBook {
        symbol: Symbol::new(sym),
        timestamp: ts_us,
        bid: BookLevel {
            price: Price(Decimal::from(50)),
            quantity: Quantity(Decimal::from(10)),
        },
        ask: BookLevel {
            price: Price(Decimal::from(51)),
            quantity: Quantity(Decimal::from(10)),
        },
        sequence: seq,
        source_venue: Some(venue),
        timestamps: Default::default(),
    })
}

fn make_snap(venue: VenueId, sym: &str, ts_us: u64, seq: u64) -> MarketEvent {
    MarketEvent::Snapshot(MarketSnapshot {
        symbol: Symbol::new(sym),
        timestamp: ts_us,
        bids: vec![BookLevel {
            price: Price(Decimal::from(100)),
            quantity: Quantity(Decimal::from(5)),
        }],
        asks: vec![BookLevel {
            price: Price(Decimal::from(101)),
            quantity: Quantity(Decimal::from(5)),
        }],
        sequence: seq,
        source_venue: Some(venue),
        provider_identity: None,
        timestamps: Default::default(),
        is_synthetic: false,
    })
}

fn make_intent(venue: VenueId, sym: &str) -> OrderIntent {
    OrderIntent {
        symbol: Symbol::new(sym),
        asset_class: AssetClass::PredictionMarket,
        product_type: ProductType::PredictionMarket,
        compliance_context: ComplianceContext::default(),
        side: Side::Buy,
        quantity: Quantity(Decimal::from(1)),
        order_type: OrderType::Limit,
        price: Some(Price(Decimal::from(50))),
        time_in_force: TimeInForce::GTC,
        strategy_id: "strat-p1-r3".to_string(),
        target_venue: Some(venue),
    }
}

#[test]
fn p1_r4_queued_pre_clear_seed_cannot_reopen_slot_venue_or_global() {
    let v = VenueId::BINANCE;
    let b = Symbol::new("B");
    let key = VenueSymbol::new(v, b.clone());
    let clear = 120_000_000;
    let mut cold = FeedValidityGate::default();
    cold.trip_external_fault(None, None, 100_000_000);
    cold.clear_external_fault(None, None, clear);
    assert!(cold.should_suppress_intent(&make_intent(v, "B")));
    assert!(cold.is_faulted_for_order(Some(v), &b));
    for (venue, symbol) in [(Some(v), Some(&b)), (Some(v), None), (None, None)] {
        let mut gate = FeedValidityGate::default();
        gate.register_symbol(key.clone());
        gate.trip_external_fault(venue, symbol, 100_000_000);
        let queued = make_snap(v, "B", 119_999_900, 1);
        assert!(gate.clear_external_fault(venue, symbol, clear) > 0);
        for recv in [119_999_900, clear + 1] {
            assert!(!gate.on_market_event(&queued, recv, false).recovered_valid);
            gate.evaluate_silence(clear + 1, &mut Vec::new());
            assert!(!gate.is_valid(&key));
            assert!(gate.should_suppress_dispatch(&queued));
            assert!(gate.should_suppress_intent(&make_intent(v, "B")));
        }
        assert!(
            gate.on_market_event(&make_snap(v, "B", clear, 2), clear, false)
                .recovered_valid
        );
        assert!(gate.is_valid(&key));
        assert!(!gate.should_suppress_intent(&make_intent(v, "B")));
        if symbol.is_none() {
            // Recovery of B must not discard the boundary for a newly discovered C.
            let c = VenueSymbol::new(v, Symbol::new("C"));
            assert!(gate.is_faulted_for_order(Some(v), &c.symbol));
            assert!(gate.should_suppress_intent(&make_intent(v, "C")));
            gate.on_market_event(&make_quote(v, "C", clear - 1, 1), clear - 1, false);
            assert!(!gate.is_valid(&c));
            assert!(
                gate.on_market_event(&make_quote(v, "C", clear, 2), clear, false)
                    .recovered_valid
            );
        }
    }
}

#[test]
fn p1_r4_symbol_clear_preserves_parent_latches_and_other_venues() {
    let mut gate = FeedValidityGate::default();
    let v = VenueId::BINANCE;
    let w = VenueId::BYBIT;
    let a = Symbol::new("A");
    let b = Symbol::new("B");
    let key = VenueSymbol::new(v, b.clone());
    let clear = 120_000_000;
    gate.trip_external_fault(Some(v), None, 100_000_000);
    assert!(gate.is_faulted_for_order(Some(v), &b));
    assert_eq!(gate.clear_external_fault(None, Some(&a), clear), 0);
    gate.on_market_event(&make_quote(v, "B", clear, 1), clear, false);
    assert!(gate.is_external_fault_latched(&key));
    assert!(gate.should_suppress_intent(&make_intent(v, "B")));
    assert!(
        gate.on_market_event(&make_quote(w, "B", clear, 1), clear, false)
            .recovered_valid
    );
    gate.trip_external_fault(Some(w), None, clear);
    gate.clear_external_fault(Some(v), Some(&b), clear + 1);
    gate.clear_external_fault(None, Some(&b), clear + 2);
    for venue in [v, w] {
        gate.on_market_event(&make_quote(venue, "B", clear + 3, 2), clear + 3, false);
        assert!(gate.is_faulted_for_order(Some(venue), &b));
        assert!(gate.should_suppress_intent(&make_intent(venue, "C")));
    }
    gate.clear_external_fault(Some(v), None, clear + 4);
    gate.on_market_event(&make_quote(v, "B", clear + 3, 3), clear + 3, false);
    assert!(!gate.is_valid(&key));
    assert!(
        gate.on_market_event(&make_quote(v, "B", clear + 4, 4), clear + 4, false)
            .recovered_valid
    );
    assert!(gate.is_faulted_for_order(Some(w), &b));
    gate.trip_external_fault(None, None, clear + 5);
    gate.clear_external_fault(Some(w), None, clear + 6);
    assert!(gate.is_faulted_for_order(Some(w), &a));
    assert!(gate.is_faulted_for_order(Some(v), &b));
    gate.clear_external_fault(None, None, clear + 7);
    gate.on_market_event(&make_quote(v, "B", clear + 8, 5), clear + 8, false);
    assert!(!gate.is_valid(&key));
    assert!(
        gate.on_market_event(
            &make_quote(v, "B", clear + 10_000_005, 6),
            clear + 10_000_005,
            false
        )
        .recovered_valid
    );
}

#[test]
fn p1_r4_receipts_reject_missing_middle_log_with_unchanged_blooms() {
    let (header, mut receipts) = make_real_block_and_receipts(100, 1, B256::ZERO, 2);
    let mut extra = receipts[0].logs[0].clone();
    extra.log_index = 1;
    extra.data = Bytes::from_static(b"other data");
    receipts[0].logs.push(extra);
    receipts[1].logs[0].log_index = 2;
    assert!(receipts_match_header(&header, &receipts));
    receipts.reverse();
    assert!(receipts_match_header(&header, &receipts));
    receipts[1].logs.pop();
    assert_eq!(
        compute_logs_bloom(&receipts[1].logs),
        receipts[1].logs_bloom
    );
    assert!(!receipts_match_header(&header, &receipts));
}

#[tokio::test]
async fn p1_r4_evicted_verified_anchor_rejects_changed_digest_over_http() {
    let (h0, r0) = make_real_block_and_receipts(100, 1, B256::ZERO, 1);
    let (h1, r1) = make_real_block_and_receipts(101, 2, h0.hash, 1);
    let (h2, r2) = make_real_block_and_receipts(102, 3, h1.hash, 1);
    let header = header_to_rpc_json(&h0, true);
    let replies = [r0, r1, r2];
    let calls = AtomicUsize::new(0);
    let (url, _, server) = spawn_http_json_rpc_mock(move |body, _| {
        let req: Value = serde_json::from_str(body).unwrap();
        let result = if req["method"] == "eth_getBlockByNumber" {
            header.clone()
        } else {
            let mut r = replies
                .iter()
                .find(|r| req["params"][0] == format!("{:#x}", r[0].block_hash))
                .unwrap()
                .clone();
            if r[0].block_number == 100 && calls.fetch_add(1, Ordering::SeqCst) == 3 {
                r[0].logs[0].data = Bytes::from_static(b"changed");
            }
            receipts_to_rpc_json(&r)
        };
        json!({"jsonrpc":"2.0","id":req["id"],"result":result}).to_string()
    })
    .await;
    let client = Arc::new(HttpEvmRpcClient::new(HttpEvmRpcClientConfig::new(url)).unwrap());
    let profile = ChainFinalityProfile::eth_l1().with_reorg_ring_capacity(2);
    let mut proc =
        SpeculativeHeadProcessor::new(profile, client, Arc::new(OnchainFeedMetricsAtomic::new()))
            .unwrap();
    proc.process_new_head(h0).await.unwrap();
    for more in [vec![], vec![h1, h2]] {
        for h in more {
            proc.process_new_head(h).await.unwrap();
        }
        assert!(matches!(
            proc.verify_canonical_head().await.unwrap().as_slice(),
            [ChainFeedEvent::CanonicalBlockVerified {
                block_number: 100,
                ..
            }]
        ));
    }
    assert_eq!(proc.reorg_ring().lowest_tracked_block(), Some(101));
    assert!(matches!(
        proc.verify_canonical_head().await.unwrap().as_slice(),
        [ChainFeedEvent::ReorgDetected {
            requires_resync: true,
            ..
        }]
    ));
    assert_eq!(proc.metrics().reorg_resync_count(), 1);
    server.abort();
}

#[tokio::test]
async fn p2_r4_http_rejects_non_boolean_removed_but_allows_omission() {
    let (h, r) = make_real_block_and_receipts(100, 1, B256::ZERO, 1);
    let (url, _, server) = spawn_http_json_rpc_mock(move |body, hit| {
        let req: Value = serde_json::from_str(body).unwrap();
        let mut result = receipts_to_rpc_json(&r);
        let log = &mut result[0]["logs"][0];
        if hit <= 3 {
            log["removed"] = [json!("true"), json!(1), Value::Null][hit - 1].clone();
        } else {
            log.as_object_mut().unwrap().remove("removed");
        }
        json!({"jsonrpc":"2.0","id":req["id"],"result":result}).to_string()
    })
    .await;
    let client = HttpEvmRpcClient::new(HttpEvmRpcClientConfig::new(url)).unwrap();
    for _ in 0..3 {
        assert!(matches!(
            client.eth_get_block_receipts(h.hash).await,
            Err(EvmFeedError::RpcProtocol(_))
        ));
    }
    assert!(
        !client
            .eth_get_block_receipts(h.hash)
            .await
            .unwrap()
            .unwrap()[0]
            .logs[0]
            .removed
    );
    server.abort();
}

fn jump_blocks() -> [(EvmBlockHeader, Vec<EvmTransactionReceipt>); 3] {
    let first = make_real_block_and_receipts(100, 1, B256::ZERO, 1);
    let second = make_real_block_and_receipts(101, 2, first.0.hash, 1);
    let last = make_real_block_and_receipts(102, 3, second.0.hash, 1);
    [first, second, last]
}

#[test]
fn canonical_jump_ring_only_finalizes_the_verified_digest() {
    let blocks = jump_blocks();
    let mut ring = ReorgRingBuffer::new(3).unwrap();
    for (header, receipts) in &blocks {
        let mut speculative = receipts.clone();
        if header.number == 100 {
            speculative[0].logs[0].data = Bytes::from_static(b"altered");
        }
        assert!(receipts_match_header(header, &speculative));
        ring.ingest_speculative(TrackedBlockEntry {
            number: header.number,
            hash: header.hash,
            parent_hash: header.parent_hash,
            logs_bloom: header.logs_bloom,
            events_digest: compute_receipts_log_digest(&speculative),
            finalized: header.number == 101, // Callers cannot confer finality.
        });
    }
    assert!(!ring.get_by_number(101).unwrap().finalized);
    ring.verify_canonical(&blocks[2].0, compute_receipts_log_digest(&blocks[2].1))
        .unwrap();
    assert!(!ring.get_by_number(100).unwrap().finalized);
    assert!(!ring.get_by_number(101).unwrap().finalized);
    assert!(ring.get_by_number(102).unwrap().finalized);
    assert!(matches!(
        ring.verify_canonical(&blocks[0].0, compute_receipts_log_digest(&blocks[0].1)),
        Err(ReorgCheckOutcome::Reorg {
            requires_resync: true,
            ..
        })
    ));
}

#[test]
fn canonical_anchor_revalidation_rejects_an_unverified_eviction_gap() {
    let mut blocks = Vec::from(jump_blocks());
    for number in [103, 104] {
        let parent = blocks.last().unwrap().0.hash;
        blocks.push(make_real_block_and_receipts(number, 4, parent, 1));
    }
    let ingest = |ring: &mut ReorgRingBuffer, index: usize| {
        let (header, receipts) = &blocks[index];
        let outcome = ring.ingest_speculative(TrackedBlockEntry {
            number: header.number,
            hash: header.hash,
            parent_hash: header.parent_hash,
            logs_bloom: header.logs_bloom,
            events_digest: compute_receipts_log_digest(receipts),
            finalized: false,
        });
        assert_eq!(outcome, ReorgCheckOutcome::Appended);
    };
    let (anchor, receipts) = &blocks[1];
    let digest = compute_receipts_log_digest(receipts);
    let mut ring = ReorgRingBuffer::new(2).unwrap();
    ingest(&mut ring, 0);
    ingest(&mut ring, 1);
    ring.verify_canonical(anchor, digest).unwrap();
    ingest(&mut ring, 2);
    assert_eq!(ring.highest_evicted_unverified_block(), Some(100));
    assert!(matches!(
        ring.verify_canonical(anchor, digest),
        Err(ReorgCheckOutcome::HistoryEvicted {
            block_number: 101,
            highest_evicted_unverified_block: Some(100),
            requires_resync: true,
            ..
        })
    ));

    // Evicting 102 moves the high watermark past the anchor, but 100 is still missing.
    ingest(&mut ring, 3);
    ingest(&mut ring, 4);
    assert_eq!(ring.highest_evicted_unverified_block(), Some(102));
    assert!(matches!(
        ring.verify_canonical(anchor, digest),
        Err(ReorgCheckOutcome::HistoryEvicted {
            block_number: 101,
            requires_resync: true,
            ..
        })
    ));

    // A verified eviction alone still permits revalidation outside the ring.
    let mut contiguous = ReorgRingBuffer::new(1).unwrap();
    ingest(&mut contiguous, 1);
    contiguous.verify_canonical(anchor, digest).unwrap();
    ingest(&mut contiguous, 2);
    assert_eq!(contiguous.highest_evicted_unverified_block(), None);
    assert_eq!(contiguous.verify_canonical(anchor, digest), Ok(()));
}

#[tokio::test]
async fn canonical_number_requires_the_requested_height_over_http() {
    let (header, receipts) = make_real_block_and_receipts(101, 2, B256::ZERO, 1);
    for (number, param) in [(100, "0x64"), (101, "0x65")] {
        let rpc_header = header_to_rpc_json(&header, true);
        let rpc_receipts = receipts_to_rpc_json(&receipts);
        let hash = format!("{:#x}", header.hash);
        let (url, hits, server) = spawn_http_json_rpc_mock(move |body, hit| {
            let req: Value = serde_json::from_str(body).unwrap();
            let result = match hit {
                1 | 3 => {
                    assert_eq!(req["method"], "eth_getBlockReceipts");
                    assert_eq!(req["params"][0], hash);
                    &rpc_receipts
                }
                2 => {
                    assert_eq!(req["method"], "eth_getBlockByNumber");
                    assert_eq!(req["params"][0], param);
                    &rpc_header
                }
                _ => panic!("unexpected RPC {req}"),
            };
            json!({"jsonrpc":"2.0","id":req["id"],"result":result}).to_string()
        })
        .await;
        let client = Arc::new(HttpEvmRpcClient::new(HttpEvmRpcClientConfig::new(url)).unwrap());
        let profile = ChainFinalityProfile::eth_l1().with_canonical_tag(BlockTag::Number(number));
        let mut proc = SpeculativeHeadProcessor::new(
            profile,
            client,
            Arc::new(OnchainFeedMetricsAtomic::new()),
        )
        .unwrap();
        proc.process_new_head(header.clone()).await.unwrap();
        assert_eq!(proc.reorg_ring().tip().unwrap().number, 101);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        let events = proc.verify_canonical_head().await.unwrap();
        server.abort();
        if number == 100 {
            assert!(
                matches!(
                    events.as_slice(),
                    [ChainFeedEvent::ReorgDetected {
                        requires_resync: true,
                        ..
                    }]
                ),
                "{events:?}"
            );
            assert_eq!(proc.metrics().reorg_resync_count(), 1);
            assert!(proc.reorg_ring().is_empty());
            assert_eq!(hits.load(Ordering::SeqCst), 2);
        } else {
            assert!(matches!(
                events.as_slice(),
                [ChainFeedEvent::CanonicalBlockVerified {
                    block_number: 101,
                    ..
                }]
            ));
            assert_eq!(proc.metrics().reorg_resync_count(), 0);
            assert_eq!(hits.load(Ordering::SeqCst), 3);
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum JumpCase {
    Valid,
    AlteredData,
    WrongHeight,
    RpcFailure,
    BadTargetReceipt,
}

async fn check_canonical_jump(case: JumpCase) {
    let blocks = jump_blocks();
    let rpc_blocks = blocks.clone();
    let (url, hits, server) = spawn_http_json_rpc_mock(move |body, hit| {
        let req: Value = serde_json::from_str(body).unwrap();
        let param = &req["params"][0];
        // First three calls admit speculative receipts. Each canonical block then
        // needs one header and one receipt request, including the tagged tip.
        let result = match hit {
            4 | 5 | 7 => {
                assert_eq!(req["method"], "eth_getBlockByNumber");
                let index = match hit {
                    4 => { assert_eq!(param, "finalized"); 2 }
                    5 => { assert_eq!(param, "0x64"); 0 }
                    _ => { assert_eq!(param, "0x65"); 1 }
                };
                let mut header = rpc_blocks[index].0.clone();
                if case == JumpCase::WrongHeight && hit == 5 {
                    header.number = 101;
                }
                header_to_rpc_json(&header, true)
            }
            1..=3 | 6 | 8 | 9 => {
                assert_eq!(req["method"], "eth_getBlockReceipts");
                let index = match hit { 6 => 0, 8 => 1, 9 => 2, _ => hit - 1 };
                let (header, receipts) = &rpc_blocks[index];
                assert_eq!(param, &format!("{:#x}", header.hash));
                let mut receipts = receipts.clone();
                if case == JumpCase::AlteredData && hit == 1 {
                    receipts[0].logs[0].data = Bytes::from_static(b"altered");
                    assert!(receipts_match_header(header, &receipts));
                }
                if case == JumpCase::RpcFailure && hit == 8 {
                    return json!({"jsonrpc":"2.0","id":req["id"],"error":{"code":-32000,"message":"offline"}}).to_string();
                }
                if case == JumpCase::BadTargetReceipt && hit == 9 {
                    receipts.clear();
                }
                receipts_to_rpc_json(&receipts)
            }
            _ => panic!("unexpected RPC {req}"),
        };
        json!({"jsonrpc":"2.0","id":req["id"],"result":result}).to_string()
    }).await;
    let client = Arc::new(HttpEvmRpcClient::new(HttpEvmRpcClientConfig::new(url)).unwrap());
    let mut proc = SpeculativeHeadProcessor::new(
        ChainFinalityProfile::eth_l1(),
        client,
        Arc::new(OnchainFeedMetricsAtomic::new()),
    )
    .unwrap();
    for (header, _) in &blocks {
        assert!(matches!(
            proc.process_new_head(header.clone())
                .await
                .unwrap()
                .as_slice(),
            [ChainFeedEvent::SpeculativeBlock { .. }]
        ));
    }
    let result = proc.verify_canonical_head().await;
    server.abort();
    let ring = proc.reorg_ring();
    match case {
        JumpCase::Valid => {
            assert!(matches!(
                result.unwrap().as_slice(),
                [ChainFeedEvent::CanonicalBlockVerified {
                    block_number: 102,
                    ..
                }]
            ));
            assert_eq!(hits.load(Ordering::SeqCst), 9);
            for n in 100..=102 {
                assert!(ring.get_by_number(n).unwrap().finalized);
            }
            assert_eq!(ring.last_verified_canonical_block(), Some(102));
            assert_eq!(proc.metrics().reorg_resync_count(), 0);
        }
        JumpCase::RpcFailure => {
            assert!(matches!(
                result,
                Err(EvmFeedError::RpcRemote { code: -32000, .. })
            ));
            assert_eq!(ring.last_verified_canonical_block(), Some(100));
            assert!(ring.get_by_number(100).unwrap().finalized);
            for n in 101..=102 {
                assert!(!ring.get_by_number(n).unwrap().finalized);
            }
        }
        _ => {
            let events = result.unwrap();
            assert!(matches!(
                events.as_slice(),
                [ChainFeedEvent::ReorgDetected {
                    requires_resync: true,
                    ..
                }]
            ));
            assert_eq!(proc.metrics().reorg_resync_count(), 1);
            let fault = OnchainFeedFault::from_feed_event(&events[0]).unwrap();
            let mut gate = FeedValidityGate::default();
            let outcome = apply_onchain_fault_to_feed_validity(
                &mut gate,
                &fault,
                VenueId::BINANCE,
                None,
                2_000,
            );
            assert!(outcome.entered_gapped && outcome.should_cancel_open_orders);
            let (calls, failed) = match case {
                JumpCase::WrongHeight => (5, 100),
                JumpCase::AlteredData => (6, 100),
                _ => (9, 102),
            };
            assert_eq!(hits.load(Ordering::SeqCst), calls);
            for n in failed..=102 {
                assert!(!ring.get_by_number(n).is_some_and(|entry| entry.finalized));
            }
            assert!(ring
                .last_verified_canonical_block()
                .is_none_or(|n| n < failed));
        }
    }
}

#[tokio::test]
async fn canonical_jump_detects_altered_intermediate_data_over_http() {
    check_canonical_jump(JumpCase::AlteredData).await;
}

#[tokio::test]
async fn canonical_jump_verifies_each_block_once_in_order_over_http() {
    check_canonical_jump(JumpCase::Valid).await;
}

#[tokio::test]
async fn canonical_jump_stops_on_wrong_height_rpc_error_or_bad_target_receipts() {
    for case in [
        JumpCase::WrongHeight,
        JumpCase::RpcFailure,
        JumpCase::BadTargetReceipt,
    ] {
        check_canonical_jump(case).await;
    }
}

#[path = "polygon/http.rs"]
mod polygon_http;
