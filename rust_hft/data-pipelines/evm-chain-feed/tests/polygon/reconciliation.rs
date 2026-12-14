#![forbid(unsafe_code)]

use super::*;

#[test]
fn rejects_every_unmapped_open_position_and_invalid_mapped_amounts() {
    let symbol = Symbol::new("YES");
    let mapping = BTreeMap::from([(ID, symbol.clone())]);
    for qty in [Decimal::ONE, -Decimal::ONE, Decimal::new(1, 7)] {
        let mut ledger = AccountLedger::with_account(
            AccountId("polygon".into()),
            VenueId::POLYMARKET,
            Decimal::ONE,
            NOW,
        );
        let mut checkpoint = ledger.export_checkpoint();
        checkpoint.positions.insert(
            symbol.clone(),
            engine::LedgerPosition {
                symbol: symbol.clone(),
                venue_symbol: "YES".into(),
                quantity: qty,
                lot_qty: None,
                vwap_price: Decimal::ONE,
                realized_pnl: Decimal::ZERO,
                unrealized_pnl: Decimal::ZERO,
                updated_at_us: NOW,
            },
        );
        ledger.import_checkpoint(checkpoint.seal()).unwrap();
        assert!(
            matches!(WalletBalances::from_ledger(&ledger, &BTreeMap::new()),
            Err(EvmFeedError::UnmappedPolymarketPosition { symbol: s, qty: q }) if s == symbol && q == qty)
        );
        let projected = WalletBalances::from_ledger(&ledger, &mapping);
        if qty == Decimal::ONE {
            assert_eq!(projected.unwrap().tokens[&ID], U256::from(1_000_000));
        } else {
            assert!(projected.is_err());
        }
    }
}

fn tape(up: bool) -> String {
    json!({"sequence":1,"update":{"kind":"event_discovered","event_id":"market",
        "up_token":ID.to_string(),"down_token":"7","resolved_up_won":up}})
    .to_string()
}

fn mapping() -> BTreeMap<String, MarketCondition> {
    BTreeMap::from([(
        "market".into(),
        MarketCondition {
            condition_id: CONDITION,
            up_outcome_index: 0,
            down_outcome_index: 1,
        },
    )])
}

async fn evidence(payouts: [u64; 2]) -> (PolygonBlock, PolygonWindow) {
    fill_evidence(payouts, false).await
}

async fn fill_evidence(payouts: [u64; 2], same_order: bool) -> (PolygonBlock, PolygonWindow) {
    let rpc = mock();
    let mut monitor = monitor(&rpc).await;
    let (mut engine, _commands) =
        build_seeded_engine_with_resting_order(VenueId::POLYMARKET, "YES");
    let (mut h, mut receipts) = block(1);
    if same_order {
        let logs = &mut receipts[0].logs;
        logs[1].address = logs[0].address;
        logs[1].topics[1] = ORDER;
        logs[1].topics[3] = OWNER.into_word();
    }
    let log = &mut receipts[0].logs[3];
    let event = ConditionResolution {
        condition_id: CONDITION,
        oracle: OWNER,
        question_id: ORDER,
        outcome_slot_count: U256::from(2),
        payout_numerators: payouts.map(U256::from).to_vec(),
    }
    .encode_log_data();
    log.data = event.data;
    h.logs_bloom = compute_logs_bloom(&receipts[0].logs);
    receipts[0].logs_bloom = h.logs_bloom;
    rpc.insert_block(h.clone(), receipts);
    rpc.set_tag_block(BlockTag::Finalized, h.clone());
    let PolygonHead::Block(block) = monitor.process_head(h, &mut engine, NOW).await.unwrap() else {
        panic!()
    };
    let mut state = expected();
    state.resolved.insert(CONDITION, true);
    batch(&rpc, 10_000_001, 42, 1, payouts.iter().sum());
    let window = monitor
        .check_window(&mut engine, &state, None, NOW)
        .await
        .unwrap();
    assert!(matches!(
        window.outcome(),
        StateCheckOutcome::Verified { .. }
    ));
    (block, window)
}

fn read_sidecar(commit: &SidecarCommit) -> serde_json::Value {
    let bytes = std::fs::read(&commit.path).unwrap();
    assert_eq!(
        commit.path.file_stem().unwrap().to_str().unwrap(),
        hft_fs_safety::sha256_bytes(&bytes)
    );
    let sidecar: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        sidecar["reconciliation"],
        serde_json::to_value(&commit.result).unwrap()
    );
    sidecar
}

#[tokio::test]
async fn settlement_direction_conflicts_ambiguous_payouts_and_unmapped_markets() {
    let dir = TempDir::new().unwrap();
    let writer = PolymarketPolygonTapeVerifier::new(dir.path());
    let (block, window) = evidence([1, 0]).await;
    let record = |raw: &str, conditions: &BTreeMap<String, MarketCondition>| {
        writer.record(
            raw.as_bytes(),
            &[],
            conditions,
            std::slice::from_ref(&block),
            &window,
        )
    };
    let correct = record(&tape(true), &mapping()).unwrap();
    assert!(correct.result.resolution_outcome_mismatches.is_empty());
    assert_eq!(correct.result.tape_resolved_up_won["market"], Some(true));
    assert_eq!(correct.result.onchain_resolved_up_won["market"], Some(true));
    let opposite = record(&tape(false), &mapping()).unwrap();
    assert!(opposite
        .result
        .resolution_outcome_mismatches
        .contains("market"));
    assert_eq!(opposite.result.tape_resolved_up_won["market"], Some(false));
    assert_ne!(
        read_sidecar(&correct)["cross_check_sha256"],
        read_sidecar(&opposite)["cross_check_sha256"]
    );
    let unmapped = record(&tape(true), &BTreeMap::new()).unwrap();
    assert!(unmapped.result.unmapped_tape_markets.contains("market"));
    assert_eq!(
        read_sidecar(&unmapped)["reconciliation"]["unmapped_tape_markets"],
        json!(["market"])
    );
    let expired = json!({"sequence":2,"update":{"kind":"event_expired","event_id":"market","resolved_up_won":false}});
    assert!(
        matches!(record(&format!("{}\n{expired}", tape(true)), &mapping()), Err(EvmFeedError::InvalidConfig(reason)) if reason.contains("conflicting tape resolution"))
    );
    let mut reversed = mapping();
    let slots = reversed.get_mut("market").unwrap();
    slots.up_outcome_index = 1;
    slots.down_outcome_index = 0;
    assert!(record(&tape(false), &reversed)
        .unwrap()
        .result
        .resolution_outcome_mismatches
        .is_empty());
    reversed.get_mut("market").unwrap().up_outcome_index = 0;
    assert!(record(&tape(true), &reversed).is_err());
    reversed.get_mut("market").unwrap().up_outcome_index = 2;
    assert!(record(&tape(true), &reversed)
        .unwrap()
        .result
        .resolution_outcome_mismatches
        .contains("market"));
    let (split, check) = evidence([1, 1]).await;
    let ambiguous = writer
        .record(tape(true).as_bytes(), &[], &mapping(), &[split], &check)
        .unwrap();
    assert_eq!(ambiguous.result.onchain_resolved_up_won["market"], None);
    assert!(ambiguous
        .result
        .resolution_outcome_mismatches
        .contains("market"));
    assert_ne!(
        read_sidecar(&correct)["cross_check_sha256"],
        read_sidecar(&ambiguous)["cross_check_sha256"]
    );
}

#[tokio::test]
async fn fills_verify_taker_and_fee_or_report_omissions() {
    let dir = TempDir::new().unwrap();
    let writer = PolymarketPolygonTapeVerifier::new(dir.path());
    let (block, window) = evidence([1, 0]).await;
    let record = |taker, fee| {
        let fill = ClobFill {
            fill_id: "fill".into(),
            market_id: "market".into(),
            order_hash: ORDER,
            maker: OWNER,
            taker,
            fee,
            token_id: ID,
            maker_sells_token: true,
            maker_amount: U256::from(42),
            taker_amount: U256::from(1234567),
        };
        writer
            .record(
                tape(true).as_bytes(),
                &[fill],
                &mapping(),
                std::slice::from_ref(&block),
                &window,
            )
            .unwrap()
    };
    let taker = Some(Address::ZERO);
    let fee = Some(U256::ONE);
    let matched = record(taker, fee);
    assert!(matches!(
        matched.result.fills["fill"],
        FillStatus::Matched { .. }
    ));
    let wrong_taker = record(Some(OWNER), fee);
    let wrong_fee = record(taker, Some(U256::from(987)));
    assert_eq!(wrong_taker.result.fills["fill"], FillStatus::Drifted);
    assert_eq!(wrong_fee.result.fills["fill"], FillStatus::Drifted);
    assert_ne!(
        read_sidecar(&wrong_taker)["cross_check_sha256"],
        read_sidecar(&wrong_fee)["cross_check_sha256"]
    );
    for (taker, fee, omitted) in [
        (None, fee, vec!["taker"]),
        (taker, None, vec!["fee"]),
        (None, None, vec!["taker", "fee"]),
    ] {
        let partial = record(taker, fee);
        assert!(
            matches!(&partial.result.fills["fill"], FillStatus::PartiallyVerified { omitted_fields, .. } if *omitted_fields == omitted)
        );
        assert_eq!(
            read_sidecar(&partial)["reconciliation"]["fills"]["fill"]["status"],
            "partially_verified"
        );
    }
}

#[tokio::test]
async fn crossed_partial_fills_reassign_logs_deterministically() {
    let dir = TempDir::new().unwrap();
    let writer = PolymarketPolygonTapeVerifier::new(dir.path());
    let (block, window) = fill_evidence([1, 0], true).await;
    let record = |fills: &[ClobFill]| {
        writer
            .record(
                tape(true).as_bytes(),
                fills,
                &mapping(),
                std::slice::from_ref(&block),
                &window,
            )
            .unwrap()
    };
    let a = ClobFill {
        fill_id: "a".into(),
        market_id: "market".into(),
        order_hash: ORDER,
        maker: OWNER,
        taker: None,
        fee: Some(U256::ONE),
        token_id: ID,
        maker_sells_token: true,
        maker_amount: U256::from(42),
        taker_amount: U256::from(1234567),
    };
    let b = ClobFill {
        fill_id: "b".into(),
        taker: Some(Address::ZERO),
        fee: None,
        ..a.clone()
    };
    let forward = record(&[a.clone(), b.clone()]);
    let reverse = record(&[b.clone(), a.clone()]);
    let tx = block.logs()[0].transaction_hash;
    assert_eq!(
        forward.result.fills,
        BTreeMap::from([
            (
                "a".into(),
                FillStatus::PartiallyVerified {
                    tx,
                    log_index: 1,
                    omitted_fields: vec!["taker"]
                }
            ),
            (
                "b".into(),
                FillStatus::PartiallyVerified {
                    tx,
                    log_index: 0,
                    omitted_fields: vec!["fee"]
                }
            )
        ])
    );
    assert!(forward.result.orphaned.is_empty());
    assert_eq!(forward.path, reverse.path);
    assert_eq!(read_sidecar(&forward), read_sidecar(&reverse));

    let exact = ClobFill {
        fill_id: "z".into(),
        taker: Some(Address::ZERO),
        ..a.clone()
    };
    let reserved = record(&[a, b, exact]);
    assert_eq!(
        reserved.result.fills["z"],
        FillStatus::Matched { tx, log_index: 0 }
    );
    assert_eq!(reserved.result.fills["b"], FillStatus::Unconfirmed);
    assert!(reserved.result.orphaned.is_empty());
}
