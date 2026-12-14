#![forbid(unsafe_code)]
#![cfg(feature = "evm-clmm")]
mod support;
use adapter_evm_clmm::*;
use alloy_primitives::{Address, B256};
use engine::{Engine, EngineConfig, FeedValidity};
use hft_clmm_book::*;
use hft_evm_chain_feed::*;
use hft_governance_contracts::cold_telemetry::ExecutionQualityRollup;
use serde_json::json;
use support::*;

fn engine() -> Engine {
    let mut e = Engine::new_deterministic(EngineConfig::default(), 1_000_000);
    let key = instrument();
    e.register_feed_symbol(key.venue, key.symbol);
    e
}

#[tokio::test]
async fn rejects_hooks_and_dynamic_fee_before_rpc() {
    let (rpc, ctl) = mock(config(true, 1).spec).await;
    for error in [
        ClmmError::NonZeroHooksUnsupported,
        ClmmError::UnsupportedFee,
    ] {
        let mut c = config(true, 1);
        let PoolSpec::V4 { ref mut key, .. } = c.spec else {
            unreachable!()
        };
        if error == ClmmError::NonZeroHooksUnsupported {
            key.hooks = Address::repeat_byte(1)
        } else {
            key.fee = 0x800000
        }
        assert_eq!(key.validate(), Err(error));
        assert_eq!(key.pool_id(), Err(error));
        assert_eq!(c.spec.validate(), Err(error));
        assert!(
            matches!(verify_clmm_pool_startup(rpc.clone(),c).await,Err(Error::Pool(e)) if e==error)
        );
    }
    assert_eq!(ctl.lock().unwrap().calls, 0);
    assert!(chain_profile(137).is_err());
}

#[tokio::test]
async fn every_startup_field_is_attested() {
    for v4 in [false, true] {
        let (rpc, ctl) = mock(config(v4, 1).spec).await;
        for f in [Fault::Chain, Fault::Code]
            .into_iter()
            .chain((0..if v4 { 2 } else { 6 }).map(Fault::Metadata))
        {
            ctl.lock().unwrap().fault = f;
            assert!(
                verify_clmm_pool_startup(rpc.clone(), config(v4, 1))
                    .await
                    .is_err(),
                "{f:?}"
            );
        }
        ctl.lock().unwrap().fault = Fault::None;
        let mut c = config(v4, 1);
        let addr = if let PoolSpec::V4 { state_view, .. } = c.spec {
            state_view
        } else {
            c.spec.emitter()
        };
        c.contracts.remove(&addr);
        assert!(matches!(
            verify_clmm_pool_startup(rpc.clone(), c).await,
            Err(Error::Feed(EvmFeedError::ContractNotAllowlisted(_)))
        ));
        let mut c = config(v4, 1);
        c.contracts.insert(addr, Some(B256::ZERO));
        assert!(matches!(
            verify_clmm_pool_startup(rpc.clone(), c).await,
            Err(Error::Feed(EvmFeedError::CodeHashMismatch { .. }))
        ));
        verify_clmm_pool_startup(rpc, config(v4, 1)).await.unwrap();
    }
}

#[tokio::test]
async fn invalid_receipt_or_foreign_initialization_never_seeds() {
    for f in [
        Fault::Removed,
        Fault::WrongEmitter,
        Fault::WrongId,
        Fault::Bloom,
        Fault::Malformed,
    ] {
        let c = config(true, 8453);
        let (rpc, ctl) = mock(c.spec).await;
        let mut monitor = verify_clmm_pool_startup(rpc, c).await.unwrap();
        let mut e = engine();
        ctl.lock().unwrap().fault = f;
        assert!(monitor.resync(&mut e, 1_000_000).await.is_err(), "{f:?}");
        assert!(monitor.state().is_none());
        assert_eq!(monitor.metrics().last_verified_block, 0);
        assert!(e.feed_validity().is_external_fault_latched(&instrument()));
    }
}

fn rollup() -> ExecutionQualityRollup {
    serde_json::from_value(json!({
        "schema_version":"monday.execution_quality_rollup.v1","generated_at":"2026-12-14T00:01:00Z",
        "window_from":"2026-12-14T00:00:00Z","window_to":"2026-12-14T00:01:00Z",
        "strategy_version_id":"offline-clmm","account_id":"offline","venue_id":"uniswap","environment":"shadow",
        "trade_count":0,"tp_hits":0,"sl_hits":0,"ttl_exits":0,"payload_digest":"",
        "selectivity_counters":{"post_only_reject_count":0,"cancel_race_fill_count":0,"partial_fill_count":0,"burst_latency_applied_count":0,"missed_touch_queue_count":0},
        "realized_half_spread_p50_bps":0,"realized_half_spread_p90_bps":0,"mean_net_bps":0,"max_drawdown_pct":0
    })).unwrap()
}

#[tokio::test]
async fn receipts_to_snapshot_window_latch_recovery_and_rollup() {
    let mut payload = rollup();
    for (v4, chain) in [(false, 1), (true, 42161), (true, 8453)] {
        let c = config(v4, chain);
        let spec = c.spec;
        let (rpc, ctl) = mock(spec).await;
        let mut m = verify_clmm_pool_startup(rpc, c).await.unwrap();
        let mut e = engine();
        m.resync(&mut e, 1_000_000).await.unwrap();
        assert_eq!(m.metrics().last_verified_block, 100);
        assert_eq!(m.state().unwrap().active_liquidity(), L);
        assert_eq!(m.state().unwrap().ticks()[&100].liquidity_net, -(L as i128));
        m.process_head(header(spec, 101, Fault::None), &mut e, 1_000_001)
            .await
            .unwrap();
        assert_eq!(m.state().unwrap().current_tick(), 1);
        assert_eq!(m.state().unwrap().last_block_number(), Some(101));
        assert!(matches!(
            ClmmExpectedState::new(m.state().unwrap(), 100),
            Err(Error::Pool(ClmmError::Stale))
        ));
        let snapshot = m.snapshot(Depth::levels(3), 1_000_002).unwrap();
        assert!(snapshot.is_synthetic);
        assert_eq!(snapshot.sequence, 101);
        assert!(snapshot.bids[0].price < snapshot.asks[0].price);
        let ev = ports::MarketEvent::Snapshot(snapshot);
        e.feed_validity_mut().on_market_event(&ev, 1_000_002, false);
        assert_eq!(m.metrics().last_verified_block, 100);
        m.check_window(&mut e, 1_000_003).await.unwrap();
        assert_eq!(m.metrics().last_verified_block, 101);
        assert_eq!(ctl.lock().unwrap().batches, 3);
        ctl.lock().unwrap().finalized = 101;
        for (i, f) in [Fault::Price, Fault::Tick, Fault::Net, Fault::Active]
            .into_iter()
            .enumerate()
        {
            let now = 2_000_000 + i as u64 * 50_000_000;
            ctl.lock().unwrap().fault = f;
            assert!(matches!(
                m.check_window(&mut e, now).await,
                Err(Error::Drift(_))
            ));
            assert_eq!(m.metrics().window_drift_count, 1 + i as u64);
            assert!(m.snapshot(Depth::levels(1), now).is_err());
            assert!(matches!(
                e.feed_validity().state(&instrument()),
                FeedValidity::Gapped { .. }
            ));
            assert!(e.feed_validity().is_external_fault_latched(&instrument()));
            e.feed_validity_mut()
                .on_market_event(&ev, now + 20_000_000, false);
            assert!(!e.feed_validity().is_valid(&instrument()));
            ctl.lock().unwrap().fault = Fault::None;
            assert!(m.check_window(&mut e, now + 21_000_000).await.is_err());
            assert!(e.feed_validity().is_external_fault_latched(&instrument()));
            m.resync(&mut e, now + 22_000_000).await.unwrap();
            assert!(!e.feed_validity().is_external_fault_latched(&instrument()));
            assert!(!e.feed_validity().is_valid(&instrument()));
        }
        assert_eq!(m.metrics().chain_id, chain);
        payload = m.append_check(payload).unwrap();
    }
    payload.validate().unwrap();
    println!("ROLLUP={}", serde_json::to_string(&payload).unwrap());
}

#[tokio::test]
async fn reorg_and_replaced_window_hash_block_publication() {
    let c = config(false, 1);
    let spec = c.spec;
    let (rpc, ctl) = mock(spec).await;
    let mut e = engine();
    let mut m = verify_clmm_pool_startup(rpc, c).await.unwrap();
    m.resync(&mut e, 1_000_000).await.unwrap();
    m.process_head(header(spec, 101, Fault::None), &mut e, 1_000_001)
        .await
        .unwrap();
    let mut fork = header(spec, 102, Fault::None);
    fork.parent_hash = B256::repeat_byte(42);
    assert!(matches!(
        m.process_head(fork, &mut e, 1_000_002).await,
        Err(Error::Fault(OnchainFeedFault::ReorgResyncRequired { .. }))
    ));
    assert!(e.feed_validity().is_external_fault_latched(&instrument()));
    assert_eq!(m.metrics().reorg_resync_count, 1);
    assert!(m.resync(&mut e, 1_000_003).await.is_err());
    assert!(e.feed_validity().is_external_fault_latched(&instrument()));
    ctl.lock().unwrap().finalized = 101;
    m.resync(&mut e, 1_000_004).await.unwrap();
    m.process_head(header(spec, 102, Fault::None), &mut e, 1_000_005)
        .await
        .unwrap();
    ctl.lock().unwrap().fault = Fault::Hash;
    assert!(m.check_window(&mut e, 1_000_006).await.is_err());
    assert!(e.feed_validity().is_external_fault_latched(&instrument()));
    assert_eq!(m.metrics().last_verified_block, 101);
}

#[tokio::test]
async fn drift_dispatches_protective_cancel_to_offline_engine_queue() {
    use engine::{
        create_execution_queues,
        execution_worker::{ControlCommand, ExecutionWorkerBuilder},
        AccountLedger, ExecutionQueueConfig, LedgerAction,
    };
    use hft_core::{
        tick_lot::Decimal, AccountId, OrderId, OrderType, Price, Quantity, Side, TimeInForce,
    };
    use ports::ExecutionEvent;
    use ports::{OrderIntent, OrderIntentEnvelope, OrderIntentLifecycle};
    let c = config(false, 1);
    let (rpc, ctl) = mock(c.spec).await;
    let mut e = engine();
    let mut m = verify_clmm_pool_startup(rpc, c).await.unwrap();
    m.resync(&mut e, 1_000_000).await.unwrap();
    let key = instrument();
    let quantity = Quantity(Decimal::ONE);
    let price = Some(Price(Decimal::new(9, 1)));
    let account_id = Some(AccountId("offline".into()));
    let intent = OrderIntent {
        symbol: key.symbol.clone(),
        asset_class: Default::default(),
        product_type: Default::default(),
        compliance_context: Default::default(),
        side: Side::Buy,
        quantity,
        order_type: OrderType::Limit,
        price,
        time_in_force: TimeInForce::GTC,
        strategy_id: "test".into(),
        target_venue: Some(key.venue),
    };
    let envelope = OrderIntentEnvelope {
        intent,
        lifecycle: OrderIntentLifecycle {
            created_ts: 1_000_000,
            valid_until: u64::MAX,
            ..Default::default()
        },
        client_order_id: "offline-order".into(),
        account_id: account_id.clone(),
        price_reference: None,
        source_book_identity: None,
    };
    // Exercise the engine's own control path. Observe its bounded report ring
    // with no execution clients, so no order can leave this test.
    let (mut reports, queues) = create_execution_queues(ExecutionQueueConfig {
        intent_queue_capacity: 64,
        event_queue_capacity: 64,
        ..Default::default()
    });
    let mut probe = envelope.clone();
    probe.client_order_id = "paused-probe".into();
    reports.send_envelope(probe).unwrap();
    let mut ledger = AccountLedger::with_cash_balance(Decimal::from(100));
    ledger
        .apply(LedgerAction::SubmitOrder {
            envelope,
            timestamp_us: 1_000_000,
        })
        .unwrap();
    ledger
        .apply(LedgerAction::AckOrder {
            order_id: OrderId("fixture".into()),
            client_order_id: Some("offline-order".into()),
            account_id,
            venue: Some(key.venue),
            symbol: key.symbol,
            side: Side::Buy,
            quantity,
            requested_price: price,
            strategy_id: "test".into(),
            is_venue_ack: true,
            timestamp_us: 1_000_001,
        })
        .unwrap();
    e.set_account_ledger(ledger);
    let (worker, sender) = ExecutionWorkerBuilder::new(Default::default(), queues, vec![]).spawn();
    e.set_execution_control_sender(sender.clone());
    ctl.lock().unwrap().fault = Fault::Net;
    assert!(matches!(
        m.check_window(&mut e, 1_000_002).await,
        Err(Error::Drift(_))
    ));
    // A FIFO barrier makes both the intake pause and the scoped cancel observable.
    let (reply, done) = tokio::sync::oneshot::channel();
    sender
        .send(ControlCommand::Reconcile {
            include_balances: false,
            include_positions: false,
            include_recent_fills: false,
            reply,
        })
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(2), done)
        .await
        .unwrap()
        .unwrap();
    let mut events = Vec::new();
    reports.receive_events_into(&mut events);
    worker.abort();
    assert!(worker.await.unwrap_err().is_cancelled());
    assert!(
        matches!(events.as_slice(), [
        ExecutionEvent::OrderReject { order_id: probe_id, reason, .. },
        ExecutionEvent::CancelRejected { order_id, .. }
    ] if probe_id.0 == "paused-probe" && reason.contains("intake disabled by control")
        && order_id.0 == "fixture"),
        "{events:?}"
    );
    assert_eq!(
        e.telemetry().snapshot().counters.feed_cancel_all_triggers,
        1
    );
    assert!(m.resync(&mut e, 1_000_003).await.is_err());
    assert!(e.feed_validity().is_external_fault_latched(&instrument()));
}

#[tokio::test]
async fn recovery_checks_live_head_then_admits_its_successor() {
    for v4 in [false, true] {
        let c = config(v4, 1);
        let spec = c.spec;
        let (rpc, ctl) = mock(spec).await;
        ctl.lock().unwrap().latest = Some(101);
        let mut m = verify_clmm_pool_startup(rpc, c).await.unwrap();
        let mut e = engine();
        m.resync(&mut e, 1_000_000).await.unwrap();
        assert_eq!(ctl.lock().unwrap().window_heights, [101]);
        assert_eq!(m.metrics().last_verified_block, 101);
        assert_eq!(m.state().unwrap().current_tick(), 1);
        assert_eq!(
            m.snapshot(Depth::levels(1), 1_000_001).unwrap().sequence,
            101
        );
        m.process_head(header(spec, 102, Fault::None), &mut e, 1_000_002)
            .await
            .unwrap();
        assert_eq!(
            m.snapshot(Depth::levels(1), 1_000_003).unwrap().sequence,
            102
        );
        assert_eq!(m.metrics().reorg_resync_count, 0);
        assert!(!e.feed_validity().is_external_fault_latched(&instrument()));
    }
}

#[tokio::test]
async fn ethereum_finality_lag_recovers_through_195_and_admits_196() {
    let c = config(false, 1);
    let spec = c.spec;
    let (rpc, ctl) = mock(spec).await;
    ctl.lock().unwrap().latest = Some(195);
    let mut m = verify_clmm_pool_startup(rpc, c).await.unwrap();
    let mut e = engine();
    m.resync(&mut e, 1_000_000).await.unwrap();
    assert_eq!(ctl.lock().unwrap().window_heights, [195]);
    assert_eq!(m.metrics().last_verified_block, 195);
    assert_eq!(m.state().unwrap().last_block_number(), Some(195));
    m.process_head(header(spec, 196, Fault::None), &mut e, 1_000_001)
        .await
        .unwrap();
    assert_eq!(
        m.snapshot(Depth::levels(1), 1_000_002).unwrap().sequence,
        196
    );
    assert_eq!(m.metrics().reorg_resync_count, 0);
    assert!(!e.feed_validity().is_external_fault_latched(&instrument()));
}

#[tokio::test]
async fn failed_catch_up_preserves_latch_and_verified_height() {
    let c = config(false, 1);
    let (rpc, ctl) = mock(c.spec).await;
    let mut m = verify_clmm_pool_startup(rpc, c).await.unwrap();
    let mut e = engine();
    m.resync(&mut e, 1_000_000).await.unwrap();
    for (fault, latest) in [
        (Fault::Parent, vec![101]),
        (Fault::CatchupBloom, vec![101]),
        (Fault::CatchupLiquidity, vec![101]),
        (Fault::PostBatchHash, vec![101]),
        (Fault::Price, vec![101]),
        (Fault::Net, vec![101]),
        (Fault::Active, vec![101]),
        (Fault::None, vec![99]),
        (
            Fault::None,
            vec![100 + chain_profile(1).unwrap().reorg_ring_capacity as u64],
        ),
        (Fault::None, vec![101, 100]),
        (Fault::None, vec![101, 101, 102]),
        (Fault::None, vec![101, 102, 103, 104, 105]),
    ] {
        {
            let mut c = ctl.lock().unwrap();
            c.fault = fault;
            c.latest = Some(101);
            c.latest_reads = latest.clone().into();
            c.window_heights.clear();
        }
        let err = m.resync(&mut e, 2_000_000).await.unwrap_err();
        match fault {
            Fault::Price | Fault::Net | Fault::Active => assert!(matches!(err, Error::Drift(_))),
            Fault::CatchupBloom => assert!(matches!(
                err,
                Error::Fault(OnchainFeedFault::BloomVerificationTimeout { .. })
            )),
            Fault::CatchupLiquidity => assert!(matches!(err, Error::Pool(ClmmError::Liquidity))),
            Fault::Parent => assert!(matches!(
                err,
                Error::Fault(OnchainFeedFault::ReorgResyncRequired { .. })
            )),
            Fault::PostBatchHash => assert!(matches!(err, Error::Invalid("window hash changed"))),
            _ => assert!(matches!(err, Error::Invalid(_)), "{err:?} {latest:?}"),
        }
        assert!(e.feed_validity().is_external_fault_latched(&instrument()));
        assert!(m.snapshot(Depth::levels(1), 2_000_001).is_err());
        assert_eq!(m.metrics().last_verified_block, 100);
    }
    m.resync(&mut e, 3_000_000).await.unwrap();
    assert_eq!(m.metrics().last_verified_block, 101);
    assert!(!e.feed_validity().is_external_fault_latched(&instrument()));
}
