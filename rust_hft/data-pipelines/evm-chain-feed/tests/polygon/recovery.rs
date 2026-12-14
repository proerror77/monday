#![forbid(unsafe_code)]

use super::*;

fn latched(engine: &Engine) -> bool {
    engine
        .feed_validity()
        .is_external_fault_latched(&VenueSymbol::new(VenueId::POLYMARKET, Symbol::new("YES")))
}

fn extended_batch(rpc: &MockEvmRpcTransport, extra: u64, adapter: u64, payout: u64) {
    rpc.state.lock().unwrap().batch_queue.push_back(Ok(vec![
        amount(10_000_001),
        BatchRpcResponse::Bytes(vec![U256::from(extra), U256::from(42)].abi_encode().into()),
        amount(1),
        amount(1),
        amount(adapter),
        amount(0),
        amount(payout),
    ]));
}

#[tokio::test]
async fn failed_resync_retains_union_strict_tolerance_and_adapter() {
    let rpc = mock();
    rpc.state.lock().unwrap().batch_queue[0] = Ok([50, 51, 1, 1].map(amount).to_vec());
    let proof = verify_polymarket_polygon_startup(
        rpc.clone(),
        &PolymarketPolygonContracts::default(),
        WalletRequirements {
            neg_risk_adapter_enabled: false,
            ..requirements()
        },
    )
    .await
    .unwrap();
    let mut monitor = PolygonMonitor::new(proof).unwrap();
    let (mut engine, _commands) =
        build_seeded_engine_with_resting_order(VenueId::POLYMARKET, "YES");
    monitor
        .process_head(seed(&rpc, 2), &mut engine, NOW)
        .await
        .unwrap();
    let mut narrow = expected();
    narrow.tolerance = U256::from(5);
    batch(&rpc, 0, 42, 1, 0);
    rpc.state.lock().unwrap().batch_queue[0]
        .as_mut()
        .unwrap()
        .remove(4);
    let window = monitor
        .check_window(&mut engine, &narrow, None, NOW)
        .await
        .unwrap();
    assert!(matches!(
        window.outcome(),
        StateCheckOutcome::DriftDetected { .. }
    ));
    let mut full = expected();
    full.neg_risk_adapter_enabled = true;
    full.balances.tokens.insert(U256::ONE, U256::from(6));
    full.resolved.insert(B256::repeat_byte(6), true);
    extended_batch(&rpc, 5, 1, 0);
    let (_, check) = monitor.resync(&mut engine, &full, NOW).await.unwrap();
    let StateCheckOutcome::DriftDetected { reason, .. } = check.outcome() else {
        panic!()
    };
    assert!(reason.contains("ctf.1") && reason.contains("payoutDenominator."));
    full.neg_risk_adapter_enabled = false;
    let mut missing_token = full.clone();
    missing_token.balances.tokens.remove(&U256::ONE);
    let mut missing_condition = full.clone();
    missing_condition.resolved.remove(&B256::repeat_byte(6));
    let mut looser = full.clone();
    looser.tolerance = U256::ONE;
    for attempt in [narrow, missing_token, missing_condition, looser] {
        assert!(matches!(
            monitor.resync(&mut engine, &attempt, NOW).await,
            Err(EvmFeedError::InvalidConfig(_))
        ));
        snapshot(&mut engine, 2, NOW + 25_000_000);
        assert!(latched(&engine));
    }
    extended_batch(&rpc, 6, 0, 1);
    let (_, check) = monitor
        .resync(&mut engine, &full, NOW + 26_000_000)
        .await
        .unwrap();
    assert!(matches!(
        check.outcome(),
        StateCheckOutcome::DriftDetected { .. }
    ));
    assert!(latched(&engine));
    extended_batch(&rpc, 6, 1, 1);
    extended_batch(&rpc, 6, 1, 1);
    monitor
        .resync(&mut engine, &full, NOW + 27_000_000)
        .await
        .unwrap();
    assert!(!latched(&engine));
}

#[tokio::test]
async fn grace_rejects_regressed_and_mid_batch_finality() {
    for already_verified in [true, false] {
        let rpc = mock();
        let mut monitor = monitor(&rpc).await;
        let (mut engine, _commands) =
            build_seeded_engine_with_resting_order(VenueId::POLYMARKET, "YES");
        let header = seed(&rpc, 2);
        monitor
            .process_head(header.clone(), &mut engine, NOW)
            .await
            .unwrap();
        if already_verified {
            assert!(matches!(
                monitor.verify_canonical(&mut engine, NOW).await.unwrap(),
                PolygonHead::Finalized {
                    block_number: 100,
                    ..
                }
            ));
        } else {
            finalize_after(&rpc, 100, header);
        }
        let earlier = make_block_with_receipt(99, 1, B256::ZERO, Bloom::ZERO, &[]).0;
        let pending = PendingSettlement {
            submitted_at_block: 100,
            grace_blocks: 2,
            before: WalletBalances {
                usdc_e: U256::from(12),
                tokens: BTreeMap::from([(ID, U256::from(22))]),
            },
        };
        for count in 1..=2 {
            rpc.set_tag_block(BlockTag::Finalized, earlier.clone());
            batch(&rpc, 12, 22, 1, 0);
            let check = monitor
                .check_window(&mut engine, &expected(), Some(&pending), NOW)
                .await
                .unwrap();
            assert!(matches!(
                check.outcome(),
                StateCheckOutcome::DriftDetected { .. }
            ));
            assert_eq!(check.metrics().window_drift_count, count);
            assert_eq!(check.metrics().last_verified_block, 0);
            assert!(latched(&engine));
        }
    }
}

#[tokio::test]
async fn neg_risk_adapter_requires_operator_approval_at_startup_and_in_windows() {
    let rpc = mock();
    let adapter = PolymarketPolygonContracts::default()
        .neg_risk_adapter
        .address;
    rpc.state.lock().unwrap().batch_queue[0].as_mut().unwrap()[5] = amount(0);
    assert!(
        matches!(verify_polymarket_polygon_startup(rpc, &PolymarketPolygonContracts::default(), requirements()).await,
        Err(EvmFeedError::InvalidConfig(reason)) if reason.contains(&adapter.to_string()))
    );
    let rpc = mock();
    let mut monitor = monitor(&rpc).await;
    let (mut engine, _commands) =
        build_seeded_engine_with_resting_order(VenueId::POLYMARKET, "YES");
    monitor
        .process_head(seed(&rpc, 2), &mut engine, NOW)
        .await
        .unwrap();
    batch(&rpc, 10_000_001, 42, 1, 0);
    rpc.state.lock().unwrap().batch_queue[0].as_mut().unwrap()[4] = amount(0);
    let check = monitor
        .check_window(&mut engine, &expected(), None, NOW)
        .await
        .unwrap();
    assert!(
        matches!(check.outcome(), StateCheckOutcome::DriftDetected {reason, ..} if reason.contains(&adapter.to_string()))
    );
    assert!(latched(&engine));
}

#[tokio::test]
async fn unrelated_erc1155_is_receipt_bound_but_ignored_on_head_and_recovery() {
    let rpc = mock();
    let mut monitor = monitor(&rpc).await;
    let (mut engine, _commands) =
        build_seeded_engine_with_resting_order(VenueId::POLYMARKET, "YES");
    let (mut h, mut receipts) = block(3);
    let old_digest = compute_receipts_log_digest(&receipts);
    let mut other = receipts[0].logs[4].clone();
    other.address = Address::repeat_byte(0x44);
    other.log_index = 6;
    receipts[0].logs.push(other);
    h.logs_bloom = compute_logs_bloom(&receipts[0].logs);
    receipts[0].logs_bloom = h.logs_bloom;
    assert!(decode_polygon_head(&ChainFeedEvent::SpeculativeBlock {
        chain_id: 137,
        header: Box::new(h.clone()),
        receipts: receipts.clone(),
        events_digest: old_digest,
    })
    .is_err());
    rpc.insert_block(h.clone(), receipts);
    rpc.set_tag_block(BlockTag::Latest, h.clone());
    rpc.set_tag_block(BlockTag::Finalized, h.clone());
    let PolygonHead::Block(decoded) = monitor.process_head(h, &mut engine, NOW).await.unwrap()
    else {
        panic!()
    };
    assert_eq!(decoded.logs().len(), 6);
    assert!(!latched(&engine));
    batch(&rpc, 0, 42, 1, 0);
    monitor
        .check_window(&mut engine, &expected(), None, NOW)
        .await
        .unwrap();
    assert!(latched(&engine));
    batch(&rpc, 10_000_001, 42, 1, 0);
    batch(&rpc, 10_000_001, 42, 1, 0);
    let (recovered, _) = monitor.resync(&mut engine, &expected(), NOW).await.unwrap();
    assert_eq!(recovered.logs().len(), 6);
    assert!(!latched(&engine));
    assert_eq!(monitor.snapshot().reorg_resync_count, 0);
}

fn child(rpc: &MockEvmRpcTransport, parent: &EvmBlockHeader) -> EvmBlockHeader {
    let (h, receipts) =
        make_block_with_receipt(parent.number + 1, 4, parent.hash, Bloom::ZERO, &[]);
    rpc.insert_block(h.clone(), receipts);
    rpc.set_tag_block(BlockTag::Latest, h.clone());
    h
}

#[tokio::test]
async fn resync_catches_up_to_latest_before_accepting_next_head() {
    let rpc = mock();
    let mut monitor = monitor(&rpc).await;
    let (mut engine, _commands) =
        build_seeded_engine_with_resting_order(VenueId::POLYMARKET, "YES");
    let anchor = seed(&rpc, 2);
    monitor
        .process_head(anchor.clone(), &mut engine, NOW)
        .await
        .unwrap();
    batch(&rpc, 0, 42, 1, 0);
    monitor
        .check_window(&mut engine, &expected(), None, NOW)
        .await
        .unwrap();
    let middle = child(&rpc, &anchor);
    let latest = child(&rpc, &middle);
    for head in [&middle, &latest] {
        assert!(matches!(
            monitor
                .process_head(head.clone(), &mut engine, NOW)
                .await
                .unwrap(),
            PolygonHead::Block(_)
        ));
    }
    let mut far = latest.clone();
    far.number = 100 + ChainFinalityProfile::polygon_pos().reorg_ring_capacity as u64;
    rpc.set_tag_block(BlockTag::Latest, far);
    batch(&rpc, 10_000_001, 42, 1, 0);
    assert!(matches!(
        monitor.resync(&mut engine, &expected(), NOW).await,
        Err(EvmFeedError::BackfillIntegrity { .. })
    ));
    assert!(latched(&engine));
    rpc.set_tag_block(BlockTag::Latest, latest.clone());
    let mut broken = middle.clone();
    broken.parent_hash = B256::ZERO;
    rpc.set_tag_block(BlockTag::Number(101), broken);
    batch(&rpc, 10_000_001, 42, 1, 0);
    assert!(matches!(
        monitor.resync(&mut engine, &expected(), NOW).await,
        Err(EvmFeedError::BackfillIntegrity {
            block_number: 101,
            ..
        })
    ));
    assert!(latched(&engine));
    rpc.set_tag_block(BlockTag::Number(101), middle.clone());
    for cash in [0, 10_000_001] {
        batch(&rpc, 10_000_001, 42, 1, 0);
        batch(&rpc, cash, 42, 1, 0);
        let (block, check) = monitor.resync(&mut engine, &expected(), NOW).await.unwrap();
        assert_eq!(block.number(), 102);
        assert_eq!(
            matches!(check.outcome(), StateCheckOutcome::DriftDetected { .. }),
            cash == 0
        );
        assert_eq!(latched(&engine), cash == 0);
    }
    for head in [anchor, middle, latest.clone()] {
        assert!(matches!(
            monitor.process_head(head, &mut engine, NOW).await.unwrap(),
            PolygonHead::NoChange
        ));
    }
    let next = child(&rpc, &latest);
    assert!(
        matches!(monitor.process_head(next, &mut engine, NOW).await.unwrap(), PolygonHead::Block(b) if b.number() == 103)
    );
    assert!(!latched(&engine));
    assert_eq!(monitor.snapshot().reorg_resync_count, 0);
}

async fn fault_at_99(
    rpc: &Arc<MockEvmRpcTransport>,
    engine: &mut Engine,
) -> (
    PolygonMonitor<MockEvmRpcTransport>,
    EvmBlockHeader,
    EvmBlockHeader,
) {
    let mut monitor = monitor(rpc).await;
    let (old, receipts) = make_block_with_receipt(99, 1, B256::ZERO, Bloom::ZERO, &[]);
    rpc.insert_block(old.clone(), receipts);
    rpc.set_tag_block(BlockTag::Finalized, old.clone());
    monitor
        .process_head(old.clone(), engine, NOW)
        .await
        .unwrap();
    batch(rpc, 0, 42, 1, 0);
    monitor
        .check_window(engine, &expected(), None, NOW)
        .await
        .unwrap();
    assert!(latched(engine));
    rpc.state.lock().unwrap().batch_heights.clear();
    let anchor = child(rpc, &old);
    rpc.set_tag_block(BlockTag::Finalized, anchor.clone());
    let latest = child(rpc, &child(rpc, &anchor));
    (monitor, old, latest)
}

async fn assert_uncommitted(
    monitor: &mut PolygonMonitor<MockEvmRpcTransport>,
    engine: &mut Engine,
    old: &EvmBlockHeader,
) {
    assert!(latched(engine));
    assert_eq!(monitor.snapshot().last_verified_block, 0);
    assert!(matches!(
        monitor
            .process_head(old.clone(), engine, NOW)
            .await
            .unwrap(),
        PolygonHead::NoChange
    ));
}

#[tokio::test]
async fn resync_requires_approval_at_caught_up_head() {
    let rpc = mock();
    let (mut engine, _commands) =
        build_seeded_engine_with_resting_order(VenueId::POLYMARKET, "YES");
    let (mut monitor, old, latest) = fault_at_99(&rpc, &mut engine).await;
    for revoked in [Some(102), None] {
        rpc.state.lock().unwrap().revoked_at = revoked;
        batch(&rpc, 10_000_001, 42, 1, 0);
        batch(&rpc, 10_000_001, 42, 1, 0);
        let (head, check) = monitor.resync(&mut engine, &expected(), NOW).await.unwrap();
        assert_eq!(head.hash(), latest.hash);
        assert_eq!(check.metrics().window_drift_count, 2);
        if revoked.is_some() {
            assert!(
                matches!(check.outcome(), StateCheckOutcome::DriftDetected { block_number:102, reason, .. } if reason.contains("approval."))
            );
            assert_uncommitted(&mut monitor, &mut engine, &old).await;
        } else {
            assert!(matches!(
                check.outcome(),
                StateCheckOutcome::Verified {
                    block_number: 102,
                    ..
                }
            ));
            assert_eq!(check.metrics().last_verified_block, 102);
            assert!(!latched(&engine));
        }
    }
    assert_eq!(
        rpc.state.lock().unwrap().batch_heights,
        [100, 102, 100, 102]
    );
}

#[tokio::test]
async fn resync_broken_parent_preserves_ring_finality_and_watermark() {
    let rpc = mock();
    let (mut engine, _commands) =
        build_seeded_engine_with_resting_order(VenueId::POLYMARKET, "YES");
    let (mut monitor, old, mut latest) = fault_at_99(&rpc, &mut engine).await;
    latest.parent_hash = B256::ZERO;
    rpc.set_tag_block(BlockTag::Number(102), latest);
    batch(&rpc, 10_000_001, 42, 1, 0);
    assert!(matches!(
        monitor.resync(&mut engine, &expected(), NOW).await,
        Err(EvmFeedError::BackfillIntegrity {
            block_number: 102,
            ..
        })
    ));
    assert_uncommitted(&mut monitor, &mut engine, &old).await;
    assert_retry_at_99(&rpc, &mut monitor, &mut engine, old).await;
}

#[tokio::test]
async fn resync_tracks_moving_latest_then_accepts_next_live_head() {
    let rpc = mock();
    let (mut engine, _commands) =
        build_seeded_engine_with_resting_order(VenueId::POLYMARKET, "YES");
    let (mut monitor, _, latest) = fault_at_99(&rpc, &mut engine).await;
    let tip = child(&rpc, &latest);
    rpc.state.lock().unwrap().latest_reads.push_back(latest);
    batch(&rpc, 10_000_001, 42, 1, 0);
    batch(&rpc, 10_000_001, 42, 1, 0);
    let (head, check) = monitor.resync(&mut engine, &expected(), NOW).await.unwrap();
    assert_eq!(head.hash(), tip.hash);
    assert_eq!(rpc.state.lock().unwrap().batch_heights, [100, 103]);
    assert_eq!(check.metrics().last_verified_block, 103);
    assert!(!latched(&engine));
    assert!(
        matches!(monitor.process_head(child(&rpc, &tip), &mut engine, NOW).await.unwrap(), PolygonHead::Block(b) if b.number() == 104)
    );
    assert_eq!(monitor.snapshot().reorg_resync_count, 0);
}

#[tokio::test]
async fn resync_rejects_unstable_latest_and_mid_batch_replacement() {
    for scenario in ["racing", "rollback", "fork", "mid-batch"] {
        let rpc = mock();
        let (mut engine, _commands) =
            build_seeded_engine_with_resting_order(VenueId::POLYMARKET, "YES");
        let (mut monitor, old, latest) = fault_at_99(&rpc, &mut engine).await;
        let mut changed = latest.clone();
        changed.hash = B256::repeat_byte(8);
        rpc.state
            .lock()
            .unwrap()
            .latest_reads
            .push_back(latest.clone());
        match scenario {
            "racing" => {
                let mut tip = latest;
                for _ in 0..4 {
                    tip = child(&rpc, &tip);
                    rpc.state
                        .lock()
                        .unwrap()
                        .latest_reads
                        .push_back(tip.clone());
                }
            }
            "rollback" => {
                changed.number -= 1;
                rpc.set_tag_block(BlockTag::Latest, changed);
            }
            "fork" => rpc.set_tag_block(BlockTag::Latest, changed),
            _ => rpc.state.lock().unwrap().replacement_after_batch = Some(changed),
        }
        batch(&rpc, 10_000_001, 42, 1, 0);
        batch(&rpc, 10_000_001, 42, 1, 0);
        assert!(
            matches!(
                monitor.resync(&mut engine, &expected(), NOW).await,
                Err(EvmFeedError::BackfillIntegrity { .. })
            ),
            "{scenario}"
        );
        assert_uncommitted(&mut monitor, &mut engine, &old).await;
        let heights = rpc.state.lock().unwrap().batch_heights.clone();
        if scenario == "mid-batch" {
            assert_eq!(heights, [100, 102]);
        } else {
            assert_eq!(heights, [100]);
        }
    }
}

#[tokio::test]
async fn resync_publishes_highest_observed_finality_only_on_success() {
    let rpc = mock();
    let (mut engine, _commands) =
        build_seeded_engine_with_resting_order(VenueId::POLYMARKET, "YES");
    let (mut monitor, old, latest) = fault_at_99(&rpc, &mut engine).await;
    finalize_after(&rpc, 100, latest);
    batch(&rpc, 10_000_001, 42, 1, 0);
    batch(&rpc, 10_000_001, 42, 1, 0);
    monitor.resync(&mut engine, &expected(), NOW).await.unwrap();
    assert!(!latched(&engine));
    assert_finalized_102(&rpc, &mut monitor, &mut engine, old).await;
}

async fn assert_finalized_102(
    rpc: &MockEvmRpcTransport,
    monitor: &mut PolygonMonitor<MockEvmRpcTransport>,
    engine: &mut Engine,
    old: EvmBlockHeader,
) {
    // A later RPC regression cannot restore grace for the now-finalized submission.
    rpc.set_tag_block(BlockTag::Finalized, old);
    let pending = PendingSettlement {
        submitted_at_block: 102,
        grace_blocks: 2,
        before: WalletBalances {
            usdc_e: U256::from(12),
            tokens: BTreeMap::from([(ID, U256::from(22))]),
        },
    };
    batch(rpc, 12, 22, 1, 0);
    let check = monitor
        .check_window(engine, &expected(), Some(&pending), NOW)
        .await
        .unwrap();
    assert!(matches!(
        check.outcome(),
        StateCheckOutcome::DriftDetected {
            block_number: 102,
            ..
        }
    ));
    assert!(latched(engine));
}

fn finalize_after(rpc: &MockEvmRpcTransport, height: u64, header: EvmBlockHeader) {
    rpc.state
        .lock()
        .unwrap()
        .finalized_after_batch
        .insert(height, header);
}

async fn assert_rejected_finality(
    rpc: &MockEvmRpcTransport,
    monitor: &mut PolygonMonitor<MockEvmRpcTransport>,
    engine: &mut Engine,
    old: EvmBlockHeader,
    invalid_height: u64,
) {
    batch(rpc, 10_000_001, 42, 1, 0);
    batch(rpc, 10_000_001, 42, 1, 0);
    assert!(matches!(
        monitor.resync(engine, &expected(), NOW).await,
        Err(EvmFeedError::BackfillIntegrity { block_number, .. }) if block_number == invalid_height
    ));
    assert_eq!(rpc.state.lock().unwrap().batch_heights, [100, 102]);
    assert_uncommitted(monitor, engine, &old).await;
    assert_retry_at_99(rpc, monitor, engine, old).await;
}

async fn assert_retry_at_99(
    rpc: &MockEvmRpcTransport,
    monitor: &mut PolygonMonitor<MockEvmRpcTransport>,
    engine: &mut Engine,
    old: EvmBlockHeader,
) {
    // A retry at 99 also proves that no staged finality floor escaped.
    rpc.set_tag_block(BlockTag::Finalized, old.clone());
    rpc.set_tag_block(BlockTag::Latest, old);
    batch(rpc, 10_000_001, 42, 1, 0);
    batch(rpc, 10_000_001, 42, 1, 0);
    let (_, check) = monitor.resync(engine, &expected(), NOW).await.unwrap();
    assert_eq!(check.metrics().last_verified_block, 99);
    assert!(!latched(engine));
}

#[tokio::test]
async fn resync_finality_ahead_of_checked_head_keeps_fault() {
    let rpc = mock();
    let (mut engine, _commands) =
        build_seeded_engine_with_resting_order(VenueId::POLYMARKET, "YES");
    let (mut monitor, old, latest) = fault_at_99(&rpc, &mut engine).await;
    let (next, receipts) = make_block_with_receipt(103, 4, latest.hash, Bloom::ZERO, &[]);
    rpc.insert_block(next.clone(), receipts);
    rpc.state.lock().unwrap().revoked_at = Some(103);
    finalize_after(&rpc, 102, next);
    assert_rejected_finality(&rpc, &mut monitor, &mut engine, old, 103).await;
}

#[tokio::test]
async fn resync_finality_fork_at_checked_head_keeps_fault() {
    let rpc = mock();
    let (mut engine, _commands) =
        build_seeded_engine_with_resting_order(VenueId::POLYMARKET, "YES");
    let (mut monitor, old, mut latest) = fault_at_99(&rpc, &mut engine).await;
    latest.hash = B256::repeat_byte(8);
    finalize_after(&rpc, 102, latest);
    assert_rejected_finality(&rpc, &mut monitor, &mut engine, old, 102).await;
}

#[tokio::test]
async fn resync_finality_rejects_earlier_conflicts_even_if_last_read_matches() {
    for number in 99..=102 {
        let rpc = mock();
        let (mut engine, _commands) =
            build_seeded_engine_with_resting_order(VenueId::POLYMARKET, "YES");
        let (mut monitor, old, latest) = fault_at_99(&rpc, &mut engine).await;
        let mut earlier = rpc
            .eth_get_block_by_number(BlockTag::Number(number))
            .await
            .unwrap()
            .unwrap();
        if number != old.number {
            earlier.hash = B256::repeat_byte(8);
        }
        finalize_after(&rpc, 100, earlier);
        finalize_after(&rpc, 102, latest);
        assert_rejected_finality(&rpc, &mut monitor, &mut engine, old, number).await;
    }
}

#[tokio::test]
async fn resync_finality_matching_checked_head_publishes_both_watermarks() {
    let rpc = mock();
    let (mut engine, _commands) =
        build_seeded_engine_with_resting_order(VenueId::POLYMARKET, "YES");
    let (mut monitor, old, latest) = fault_at_99(&rpc, &mut engine).await;
    finalize_after(&rpc, 102, latest.clone());
    batch(&rpc, 10_000_001, 42, 1, 0);
    batch(&rpc, 10_000_001, 42, 1, 0);
    let (head, check) = monitor.resync(&mut engine, &expected(), NOW).await.unwrap();
    assert_eq!(rpc.state.lock().unwrap().batch_heights, [100, 102]);
    assert_eq!(head.hash(), latest.hash);
    assert!(matches!(
        check.outcome(),
        StateCheckOutcome::Verified {
            block_number: 102,
            ..
        }
    ));
    assert_eq!(check.metrics().last_verified_block, 102);
    assert!(!latched(&engine));
    assert!(matches!(
        monitor
            .process_head(latest.clone(), &mut engine, NOW)
            .await
            .unwrap(),
        PolygonHead::NoChange
    ));
    assert_finalized_102(&rpc, &mut monitor, &mut engine, old).await;
    // The floor also cannot exceed 102. A retry at that exact anchor must succeed.
    rpc.set_tag_block(BlockTag::Finalized, latest);
    batch(&rpc, 10_000_001, 42, 1, 0);
    batch(&rpc, 10_000_001, 42, 1, 0);
    monitor.resync(&mut engine, &expected(), NOW).await.unwrap();
    assert!(!latched(&engine));
}
