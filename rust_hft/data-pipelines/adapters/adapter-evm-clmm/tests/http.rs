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
    use engine::{execution_worker::ControlCommand, AccountLedger, LedgerAction};
    use hft_core::{
        tick_lot::Decimal, AccountId, OrderId, OrderType, Price, Quantity, Side, TimeInForce,
    };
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
    let (sender, mut rx) = tokio::sync::mpsc::unbounded_channel();
    e.set_execution_control_sender(sender);
    assert!(matches!(
        rx.try_recv().unwrap(),
        ControlCommand::SetIntake { enabled: false, .. }
    ));
    ctl.lock().unwrap().fault = Fault::Net;
    assert!(matches!(
        m.check_window(&mut e, 1_000_002).await,
        Err(Error::Drift(_))
    ));
    assert!(matches!(
        rx.try_recv().unwrap(),
        ControlCommand::CancelOrders { targets,.. } if targets.len()==1 && targets[0].order_id.0=="fixture"
    ));
    assert_eq!(
        e.telemetry().snapshot().counters.feed_cancel_all_triggers,
        1
    );
    assert!(m.resync(&mut e, 1_000_003).await.is_err());
    assert!(e.feed_validity().is_external_fault_latched(&instrument()));
}
