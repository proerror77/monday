#![forbid(unsafe_code)]

use super::*;
use alloy_primitives::U256;
use alloy_sol_types::SolEvent;
use hft_evm_chain_feed::{
    compute_receipts_log_digest,
    polymarket::{abi::*, *},
    BackfillBatch, VerifiedBackfillBlock,
};
use serde_json::json;
use std::collections::BTreeMap;

const OWNER: Address = address!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
const ORDER: B256 = B256::repeat_byte(7);
const CONDITION: B256 = B256::repeat_byte(5);
const ID: U256 = U256::MAX;
const NOW: u64 = 2_000_000;

fn amount(n: u64) -> BatchRpcResponse {
    BatchRpcResponse::Bytes(U256::from(n).abi_encode().into())
}

fn expected() -> PolymarketExpectedState {
    PolymarketExpectedState::new(
        OWNER,
        WalletBalances {
            usdc_e: U256::from(10_000_001),
            tokens: BTreeMap::from([(ID, U256::from(42))]),
        },
        BTreeMap::from([(CONDITION, false)]),
    )
}

fn requirements() -> WalletRequirements {
    WalletRequirements {
        wallet: OWNER,
        minimum_allowance: U256::from(50),
        neg_risk_adapter_enabled: true,
    }
}

fn mock() -> Arc<MockEvmRpcTransport> {
    let rpc = Arc::new(MockEvmRpcTransport::new(137));
    let c = PolymarketPolygonContracts::default();
    let mut state = rpc.state.lock().unwrap();
    for role in [
        c.usdc_e,
        c.conditional_tokens,
        c.ctf_exchange,
        c.neg_risk_ctf_exchange,
        c.neg_risk_adapter,
    ] {
        state
            .code_by_addr
            .insert(role.address, Bytes::from_static(&[42]));
    }
    state.call_responses.insert(
        (c.usdc_e.address, encode_erc20_decimals_call()),
        U256::from(6).abi_encode().into(),
    );
    state.call_responses.insert(
        (c.usdc_e.address, encode_erc20_symbol_call()),
        "USDC.e".abi_encode().into(),
    );
    state
        .batch_queue
        .push_back(Ok([50, 51, 52, 1, 1, 1].map(amount).to_vec()));
    drop(state);
    rpc
}

async fn monitor(rpc: &Arc<MockEvmRpcTransport>) -> PolygonMonitor<MockEvmRpcTransport> {
    let proof = verify_polymarket_polygon_startup(
        rpc.clone(),
        &PolymarketPolygonContracts::default(),
        requirements(),
    )
    .await
    .unwrap();
    assert_eq!(proof.contracts().len(), 5);
    PolygonMonitor::new(proof).unwrap()
}

#[tokio::test]
async fn startup_binds_every_role_and_required_approval() {
    for failure in 0..12 {
        let rpc = mock();
        let mut c = PolymarketPolygonContracts::default();
        {
            let mut state = rpc.state.lock().unwrap();
            match failure {
                0 => state.chain_id = 1,
                1 => {
                    state.code_by_addr.remove(&c.neg_risk_adapter.address);
                }
                2 => c.conditional_tokens.expected_code_hash = Some(B256::ZERO),
                3 => {
                    state.call_responses.insert(
                        (c.usdc_e.address, encode_erc20_decimals_call()),
                        U256::from(18).abi_encode().into(),
                    );
                }
                4..=8 => {
                    state.batch_queue[0].as_mut().unwrap()[failure - 4] =
                        amount(if failure <= 6 { 49 } else { 0 })
                }
                9 => std::mem::swap(&mut c.ctf_exchange, &mut c.neg_risk_ctf_exchange),
                10 => {
                    state.call_responses.insert(
                        (c.usdc_e.address, encode_erc20_symbol_call()),
                        "BAD".abi_encode().into(),
                    );
                }
                _ => {
                    state.batch_queue[0].as_mut().unwrap().pop();
                }
            }
        }
        assert!(
            verify_polymarket_polygon_startup(rpc, &c, requirements())
                .await
                .is_err(),
            "case {failure}"
        );
    }
}

fn block(seed: u8) -> (EvmBlockHeader, Vec<EvmTransactionReceipt>) {
    let c = PolymarketPolygonContracts::default();
    let (mut h, mut rs) = make_block_with_receipt(100, seed, B256::ZERO, Bloom::ZERO, &[]);
    let base = rs[0].logs.remove(0);
    let mut add = |address, data: alloy_primitives::LogData| {
        let log_index = rs[0].logs.len() as u64;
        rs[0].logs.push(EvmLog {
            address,
            topics: data.topics().to_vec(),
            data: data.data,
            log_index,
            ..base.clone()
        });
    };
    for (contract, order_hash) in [
        (c.ctf_exchange, ORDER),
        (c.neg_risk_ctf_exchange, B256::repeat_byte(8)),
    ] {
        add(
            contract.address,
            OrderFilled {
                order_hash,
                maker: OWNER,
                taker: Address::ZERO,
                maker_asset_id: ID,
                taker_asset_id: U256::ZERO,
                maker_amount_filled: U256::from(42),
                taker_amount_filled: U256::from(1234567),
                fee: U256::ONE,
            }
            .encode_log_data(),
        );
    }
    add(
        c.ctf_exchange.address,
        OrdersMatched {
            taker_order_hash: ORDER,
            taker_order_maker: OWNER,
            maker_asset_id: ID,
            taker_asset_id: U256::ZERO,
            maker_amount_filled: U256::from(42),
            taker_amount_filled: U256::from(1234567),
        }
        .encode_log_data(),
    );
    add(
        c.conditional_tokens.address,
        ConditionResolution {
            condition_id: CONDITION,
            oracle: OWNER,
            question_id: ORDER,
            outcome_slot_count: U256::from(2),
            payout_numerators: vec![U256::ONE, U256::ZERO],
        }
        .encode_log_data(),
    );
    add(
        c.conditional_tokens.address,
        TransferSingle {
            operator: OWNER,
            from: OWNER,
            to: Address::ZERO,
            id: ID,
            value: U256::from(42),
        }
        .encode_log_data(),
    );
    add(
        c.conditional_tokens.address,
        TransferBatch {
            operator: OWNER,
            from: Address::ZERO,
            to: OWNER,
            ids: vec![ID],
            values: vec![U256::from(42)],
        }
        .encode_log_data(),
    );
    h.logs_bloom = compute_logs_bloom(&rs[0].logs);
    rs[0].logs_bloom = h.logs_bloom;
    (h, rs)
}

fn seed(rpc: &MockEvmRpcTransport, seed: u8) -> EvmBlockHeader {
    let (header, receipts) = block(seed);
    rpc.insert_block(header.clone(), receipts);
    rpc.set_tag_block(BlockTag::Finalized, header.clone());
    rpc.set_tag_block(BlockTag::Latest, header.clone());
    header
}

fn batch(rpc: &MockEvmRpcTransport, cash: u64, token: u64, approved: u64, denominator: u64) {
    rpc.state.lock().unwrap().batch_queue.push_back(Ok(vec![
        amount(cash),
        BatchRpcResponse::Bytes(vec![U256::from(token)].abi_encode().into()),
        amount(approved),
        amount(1),
        amount(1),
        amount(denominator),
    ]));
}

fn snapshot(engine: &mut Engine, sequence: u64, time: u64) {
    engine.feed_validity_mut().on_market_event(
        &MarketEvent::Snapshot(MarketSnapshot {
            symbol: Symbol::new("YES"),
            timestamp: time,
            bids: vec![BookLevel::new_unchecked(0.4, 10.0)],
            asks: vec![BookLevel::new_unchecked(0.5, 10.0)],
            sequence,
            source_venue: Some(VenueId::POLYMARKET),
            timestamps: Default::default(),
            provider_identity: None,
            is_synthetic: false,
        }),
        time,
        false,
    );
}

#[tokio::test]
async fn drift_cancels_and_only_finalized_recheck_then_fresh_snapshot_recovers() {
    for (cash, token, approved, denominator, field) in [
        (10_000_000, 42, 1, 0, "usdc_e"),
        (10_000_001, 43, 1, 0, "ctf."),
        (10_000_001, 42, 0, 0, "approval."),
        (10_000_001, 42, 1, 2, "payoutDenominator."),
    ] {
        let rpc = mock();
        let mut monitor = monitor(&rpc).await;
        let (mut engine, mut commands) =
            build_seeded_engine_with_resting_order(VenueId::POLYMARKET, "YES");
        let before = engine.account_ledger().account().cash_balance;
        let key = VenueSymbol::new(VenueId::POLYMARKET, Symbol::new("YES"));
        monitor
            .process_head(seed(&rpc, 2), &mut engine, NOW)
            .await
            .unwrap();
        batch(&rpc, cash, token, approved, denominator);
        let check = monitor
            .check_window(&mut engine, &expected(), None, NOW)
            .await
            .unwrap();
        let StateCheckOutcome::DriftDetected { reason, .. } = check.outcome() else {
            panic!()
        };
        let diff: serde_json::Value = serde_json::from_str(&reason).unwrap();
        assert!(diff[0]["field"].as_str().unwrap().starts_with(field));
        assert_eq!(check.metrics().window_drift_count, 1);
        assert_eq!(check.metrics().last_verified_block, 0);
        assert_eq!(engine.account_ledger().account().cash_balance, before);
        assert!(matches!(
            commands.try_recv().unwrap(),
            engine::execution_worker::ControlCommand::CancelOrders { .. }
        ));
        assert!(matches!(
            engine.feed_validity().state(&key),
            FeedValidity::Gapped { .. }
        ));
        snapshot(&mut engine, 2, NOW + 25_000_000);
        batch(&rpc, 10_000_001, 42, 1, 0);
        let verified = monitor
            .check_window(&mut engine, &expected(), None, NOW + 26_000_000)
            .await
            .unwrap();
        assert_eq!(verified.metrics().last_verified_block, 100);
        assert!(engine.feed_validity().is_external_fault_latched(&key));
        let mut incomplete = expected();
        incomplete.balances.tokens.clear();
        assert!(monitor
            .resync(&mut engine, &incomplete, NOW + 26_000_001)
            .await
            .is_err());
        assert!(engine.feed_validity().is_external_fault_latched(&key));
        batch(&rpc, cash, token, approved, denominator);
        monitor
            .resync(&mut engine, &expected(), NOW + 27_000_000)
            .await
            .unwrap();
        assert!(engine.feed_validity().is_external_fault_latched(&key));
        batch(&rpc, 10_000_001, 42, 1, 0);
        batch(&rpc, 10_000_001, 42, 1, 0);
        monitor
            .resync(&mut engine, &expected(), NOW + 28_000_000)
            .await
            .unwrap();
        assert!(!engine.feed_validity().is_external_fault_latched(&key));
        assert!(!engine.feed_validity().is_valid(&key));
        snapshot(&mut engine, 3, NOW + 29_000_000);
        assert!(!engine.feed_validity().is_valid(&key));
        snapshot(&mut engine, 4, NOW + 50_000_000);
        assert!(engine.feed_validity().is_valid(&key));
    }
}

#[test]
fn backfill_rejects_unbound_removed_wrong_role_and_noncanonical_abi() {
    for change in 0..7 {
        let (mut header, mut receipts) = block(2);
        let log = &mut receipts[0].logs[0];
        match change {
            0 => log.removed = true,
            1 => log.address = PolymarketPolygonContracts::default().usdc_e.address,
            2 => log.transaction_hash = B256::ZERO,
            3 => header.transactions = None,
            4 => {
                log.address = PolymarketPolygonContracts::default()
                    .conditional_tokens
                    .address
            }
            5 => log.data = [log.data.as_ref(), &[0; 32]].concat().into(),
            _ => receipts[0].status = false,
        }
        header.logs_bloom = compute_logs_bloom(&receipts[0].logs);
        receipts[0].logs_bloom = header.logs_bloom;
        let events_digest = compute_receipts_log_digest(&receipts);
        let batch = BackfillBatch {
            chain_id: 137,
            from_block: 100,
            to_block: 100,
            blocks: vec![VerifiedBackfillBlock {
                header,
                receipts,
                events_digest,
            }],
        };
        assert!(decode_polygon_backfill(&batch).is_err(), "case {change}");
    }
}

#[test]
fn ledger_and_abi_amounts_are_exact() {
    let ledger = AccountLedger::with_cash_balance(Decimal::new(1_234_567, 6));
    let projected =
        WalletBalances::from_ledger(&ledger, &BTreeMap::from([(ID, Symbol::new("YES"))])).unwrap();
    assert_eq!(projected.usdc_e, U256::from(1_234_567));
    assert_eq!(projected.tokens[&ID], U256::ZERO);
    assert_eq!(
        usdc_decimal(projected.usdc_e),
        Some(ledger.account().cash_balance)
    );
    assert!(usdc_decimal(ID).is_none());
    assert!(WalletBalances::from_ledger(
        &AccountLedger::with_cash_balance(Decimal::new(1, 7)),
        &BTreeMap::new()
    )
    .is_err());
}

#[tokio::test]
async fn fork_latches_and_sidecar_retains_both_histories() {
    let rpc = mock();
    let mut monitor = monitor(&rpc).await;
    let (mut engine, mut commands) =
        build_seeded_engine_with_resting_order(VenueId::POLYMARKET, "YES");
    let PolygonHead::Block(first) = monitor
        .process_head(seed(&rpc, 1), &mut engine, NOW)
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(first.logs().len(), 6);
    for log in &first.logs()[..2] {
        let PolygonEvent::OrderFilled(fill) = &log.event else {
            panic!()
        };
        assert_eq!(fill.maker_asset_id, ID);
        assert_eq!(
            usdc_decimal(fill.taker_amount_filled),
            Some(Decimal::new(1234567, 6))
        );
    }
    assert!(matches!(
        first.logs()[2].event,
        PolygonEvent::OrdersMatched(_)
    ));
    assert!(matches!(
        first.logs()[3].event,
        PolygonEvent::ConditionResolution(_)
    ));
    assert!(matches!(
        first.logs()[4].event,
        PolygonEvent::TransferSingle(_)
    ));
    assert!(matches!(
        first.logs()[5].event,
        PolygonEvent::TransferBatch(_)
    ));
    batch(&rpc, 10_000_001, 42, 1, 0);
    let window = monitor
        .check_window(&mut engine, &expected(), None, NOW)
        .await
        .unwrap();
    assert_eq!(window.metrics().window_drift_count, 0);
    assert_eq!(window.metrics().last_verified_block, 100);
    let dir = TempDir::new().unwrap();
    let writer = PolymarketPolygonTapeVerifier::new(dir.path());
    let raw = json!({"sequence":1,"recorded_at":"2026-12-09T04:00:00Z","update":{
        "kind":"event_discovered","event_id":"market","up_token":ID.to_string(),"down_token":"7",
        "symbol":"ETH","window_secs":300,"end_time":"2026-12-09T04:05:00Z","resolved_up_won":null
    }})
    .to_string();
    let fill = ClobFill {
        fill_id: "a".into(),
        market_id: "market".into(),
        order_hash: ORDER,
        maker: OWNER,
        taker: Some(Address::ZERO),
        fee: Some(U256::ONE),
        token_id: ID,
        maker_sells_token: true,
        maker_amount: U256::from(42),
        taker_amount: U256::from(1234567),
    };
    let fills = [
        fill.clone(),
        ClobFill {
            fill_id: "b".into(),
            order_hash: B256::repeat_byte(8),
            maker_amount: U256::from(43),
            ..fill.clone()
        },
        ClobFill {
            fill_id: "c".into(),
            order_hash: B256::repeat_byte(99),
            ..fill.clone()
        },
        ClobFill {
            fill_id: "d".into(),
            ..fill
        },
    ];
    let conditions = BTreeMap::from([(
        "market".to_string(),
        MarketCondition {
            condition_id: CONDITION,
            up_outcome_index: 0,
            down_outcome_index: 1,
        },
    )]);
    let record = |block: &PolygonBlock, check: &PolygonWindow| {
        writer.record(
            raw.as_bytes(),
            &fills,
            &conditions,
            std::slice::from_ref(block),
            check,
        )
    };
    let original = record(&first, &window).unwrap();
    assert!(matches!(
        original.result.fills["a"],
        FillStatus::Matched { .. }
    ));
    assert_eq!(original.result.fills["b"], FillStatus::Drifted);
    assert_eq!(original.result.fills["c"], FillStatus::Unconfirmed);
    assert_eq!(original.result.fills["d"], FillStatus::Unconfirmed);
    assert_eq!(original.result.orphaned.len(), 1);
    assert!(original.result.unexpected_resolution.contains("market"));
    let bytes = std::fs::read(&original.path).unwrap();
    assert_eq!(
        original.path.file_stem().unwrap().to_str().unwrap(),
        hft_fs_safety::sha256_bytes(&bytes)
    );
    assert_eq!(record(&first, &window).unwrap().path, original.path);
    assert!(matches!(
        monitor
            .process_head(seed(&rpc, 2), &mut engine, NOW + 1)
            .await
            .unwrap(),
        PolygonHead::Fault(ChainFeedEvent::ReorgDetected {
            requires_resync: true,
            ..
        })
    ));
    assert!(matches!(
        commands.try_recv().unwrap(),
        engine::execution_worker::ControlCommand::CancelOrders { .. }
    ));
    let key = VenueSymbol::new(VenueId::POLYMARKET, Symbol::new("YES"));
    assert!(engine.feed_validity().is_external_fault_latched(&key));
    assert_eq!(monitor.snapshot().reorg_resync_count, 1);
    batch(&rpc, 10_000_001, 42, 1, 0);
    batch(&rpc, 10_000_001, 42, 1, 0);
    let (second, new_check) = monitor
        .resync(&mut engine, &expected(), NOW + 2)
        .await
        .unwrap();
    assert!(record(&second, &window).is_err());
    let replacement = record(&second, &new_check).unwrap();
    assert_ne!(original.path, replacement.path);
    assert_eq!(std::fs::read(&original.path).unwrap(), bytes);
    std::fs::write(&replacement.path, b"conflict").unwrap();
    assert!(record(&second, &new_check).is_err());
    assert_eq!(std::fs::read(&replacement.path).unwrap(), b"conflict");
}

#[tokio::test]
async fn grace_requires_whole_before_vector_and_expires_on_finality() {
    let rpc = mock();
    let mut monitor = monitor(&rpc).await;
    let (mut engine, _) = build_seeded_engine_with_resting_order(VenueId::POLYMARKET, "YES");
    monitor
        .process_head(seed(&rpc, 1), &mut engine, NOW)
        .await
        .unwrap();
    let mut earlier = block(3).0;
    earlier.number = 99;
    rpc.set_tag_block(BlockTag::Finalized, earlier);
    let pending = PendingSettlement {
        submitted_at_block: 100,
        grace_blocks: 2,
        before: WalletBalances {
            usdc_e: U256::from(12),
            tokens: BTreeMap::from([(ID, U256::from(22))]),
        },
    };
    for (cash, tokens, approval, denominator, pass) in [
        (12, 22, 1, 0, true),
        (12, 42, 1, 0, false),
        (12, 22, 0, 0, false),
        (12, 22, 1, 1, false),
    ] {
        batch(&rpc, cash, tokens, approval, denominator);
        let check = monitor
            .check_window(&mut engine, &expected(), Some(&pending), NOW)
            .await
            .unwrap();
        assert_eq!(
            matches!(check.outcome(), StateCheckOutcome::Verified { .. }),
            pass
        );
    }
    rpc.set_tag_block(BlockTag::Finalized, block(1).0);
    batch(&rpc, 12, 22, 1, 0);
    let check = monitor
        .check_window(&mut engine, &expected(), Some(&pending), NOW)
        .await
        .unwrap();
    assert!(matches!(
        check.outcome(),
        StateCheckOutcome::DriftDetected { .. }
    ));
    assert_eq!(monitor.snapshot().window_drift_count, 4);
}

#[tokio::test]
async fn polygon_rollup_with_counters() {
    let rpc = mock();
    let mut monitor = monitor(&rpc).await;
    let (mut engine, _) = build_seeded_engine_with_resting_order(VenueId::POLYMARKET, "YES");
    monitor
        .process_head(seed(&rpc, 1), &mut engine, NOW)
        .await
        .unwrap();
    batch(&rpc, 10_000_001, 42, 1, 0);
    monitor
        .check_window(&mut engine, &expected(), None, NOW)
        .await
        .unwrap();
    batch(&rpc, 10_000_001, 42, 0, 0);
    monitor
        .check_window(&mut engine, &expected(), None, NOW)
        .await
        .unwrap();
    monitor
        .process_head(seed(&rpc, 2), &mut engine, NOW)
        .await
        .unwrap();
    let missing = block(3).0;
    let outcome = monitor
        .process_head(missing, &mut engine, NOW)
        .await
        .unwrap();
    assert!(matches!(
        outcome,
        PolygonHead::Fault(ChainFeedEvent::BloomVerificationTimeout { .. })
    ));
    let rollup = monitor.finalize_rollup(serde_json::from_value(json!({
        "schema_version":"monday.execution_quality_rollup.v1","generated_at":"2026-12-09T04:00:00Z",
        "strategy_version_id":"sv:paper","account_id":"acct:paper","venue_id":"polymarket","environment":"paper",
        "window_from":"2026-12-09T03:00:00Z","window_to":"2026-12-09T04:00:00Z",
        "trade_count":0,"tp_hits":0,"sl_hits":0,"ttl_exits":0,
        "selectivity_counters":{"post_only_reject_count":0,"cancel_race_fill_count":0,"partial_fill_count":0,
            "burst_latency_applied_count":0,"missed_touch_queue_count":0},
        "realized_half_spread_p50_bps":0,"realized_half_spread_p90_bps":0,"mean_net_bps":0,"max_drawdown_pct":0,"payload_digest":""
    })).unwrap()).unwrap();
    rollup.validate().unwrap();
    assert_eq!(
        serde_json::to_value(&rollup.onchain_state_checks).unwrap(),
        json!([{
            "chain_id":137,"venue":"polymarket","reorg_resync_count":1,"window_drift_count":1,
            "bloom_retry_timeouts":1,"last_verified_block":100
        }])
    );
    println!("POLYGON_ROLLUP={}", serde_json::to_string(&rollup).unwrap());
}

#[path = "reconciliation.rs"]
mod reconciliation;
#[path = "recovery.rs"]
mod recovery;
