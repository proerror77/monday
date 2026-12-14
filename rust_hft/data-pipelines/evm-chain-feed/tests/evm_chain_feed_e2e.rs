//! Deterministic offline mock-RPC end-to-end tests for `hft-evm-chain-feed`.

#![forbid(unsafe_code)]

use alloy_primitives::{address, keccak256, Address, Bloom, Bytes, B256};
use alloy_sol_types::SolValue;
use async_trait::async_trait;
use engine::{
    create_execution_queues, AccountLedger, Engine, EngineConfig, ExecutionQueueConfig,
    FeedValidity, FeedValidityConfig, FeedValidityGate, LedgerAction, LedgerOrderState,
};
use hft_core::{
    AccountId, AssetClass, ComplianceContext, OrderId, OrderType, Price, ProductType, Quantity,
    Side, Symbol, TimeInForce, VenueId, VenueSymbol,
};
use hft_evm_chain_feed::{
    apply_onchain_fault_to_engine, apply_onchain_fault_to_feed_validity, compute_logs_bloom,
    encode_erc20_decimals_call, encode_erc20_symbol_call, eth_get_logs_chunked,
    rpc::parse_ws_new_head_frame, verify_evm_contract_startup, AtomicFileBackfillSink,
    BatchRpcRequest, BatchRpcResponse, BlockBackfillCoordinator, BlockTag, ChainFeedEvent,
    ChainFinalityPreset, ChainFinalityProfile, EvmBlockHeader, EvmContractStartupSpec,
    EvmFeedError, EvmLog, EvmRpcTransport, EvmTransactionReceipt, ExpectedErc20Spec,
    ExpectedOnchainState, InMemoryBackfillSink, LogFilter, OnchainFeedFault,
    OnchainFeedMetricsAtomic, SpeculativeHeadProcessor, StateCheckOutcome, WindowStateVerifier,
};
use ports::{
    BookLevel, ExecutionEvent, MarketEvent, MarketSnapshot, OrderIntent, OrderIntentEnvelope,
    OrderIntentLifecycle,
};
use rust_decimal::Decimal;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use tempfile::TempDir;

type ReceiptAttempt = Result<Option<Vec<EvmTransactionReceipt>>, String>;

#[derive(Default)]
struct MockRpcState {
    chain_id: u64,
    block_number: u64,
    finalized_after_batch: HashMap<u64, EvmBlockHeader>,
    latest_reads: VecDeque<EvmBlockHeader>,
    batch_heights: Vec<u64>,
    revoked_at: Option<u64>,
    replacement_after_batch: Option<EvmBlockHeader>,
    blocks_by_tag: HashMap<String, EvmBlockHeader>,
    receipts_queue: HashMap<B256, VecDeque<ReceiptAttempt>>,
    receipts_default: HashMap<B256, Vec<EvmTransactionReceipt>>,
    code_by_addr: HashMap<Address, Bytes>,
    call_responses: HashMap<(Address, Bytes), Bytes>,
    storage_values: HashMap<(Address, B256), B256>,
    batch_queue: VecDeque<Result<Vec<BatchRpcResponse>, EvmFeedError>>,
    logs_by_block: HashMap<u64, Vec<EvmLog>>,
    max_logs_range_without_error: Option<u64>,
    eth_get_logs_calls: usize,
}

#[derive(Clone, Default)]
struct MockEvmRpcTransport {
    state: Arc<Mutex<MockRpcState>>,
}

impl MockEvmRpcTransport {
    fn new(chain_id: u64) -> Self {
        let state = MockRpcState {
            chain_id,
            ..Default::default()
        };
        Self {
            state: Arc::new(Mutex::new(state)),
        }
    }

    fn insert_block(&self, header: EvmBlockHeader, receipts: Vec<EvmTransactionReceipt>) {
        let mut guard = self.state.lock().unwrap();
        guard.block_number = guard.block_number.max(header.number);
        guard.blocks_by_tag.insert(
            BlockTag::Number(header.number).to_rpc_param(),
            header.clone(),
        );
        guard.receipts_default.insert(header.hash, receipts);
    }

    fn set_tag_block(&self, tag: BlockTag, header: EvmBlockHeader) {
        self.state
            .lock()
            .unwrap()
            .blocks_by_tag
            .insert(tag.to_rpc_param(), header);
    }

    fn push_receipt_attempt(
        &self,
        block_hash: B256,
        attempt: Result<Option<Vec<EvmTransactionReceipt>>, String>,
    ) {
        self.state
            .lock()
            .unwrap()
            .receipts_queue
            .entry(block_hash)
            .or_default()
            .push_back(attempt);
    }
}

#[async_trait]
impl EvmRpcTransport for MockEvmRpcTransport {
    async fn eth_chain_id(&self) -> Result<u64, EvmFeedError> {
        Ok(self.state.lock().unwrap().chain_id)
    }

    async fn eth_block_number(&self) -> Result<u64, EvmFeedError> {
        Ok(self.state.lock().unwrap().block_number)
    }

    async fn eth_get_block_by_number(
        &self,
        block: BlockTag,
    ) -> Result<Option<EvmBlockHeader>, EvmFeedError> {
        let mut state = self.state.lock().unwrap();
        if block == BlockTag::Latest {
            if let Some(header) = state.latest_reads.pop_front() {
                return Ok(Some(header));
            }
        }
        Ok(state.blocks_by_tag.get(&block.to_rpc_param()).cloned())
    }

    async fn eth_get_block_receipts(
        &self,
        block_hash: B256,
    ) -> Result<Option<Vec<EvmTransactionReceipt>>, EvmFeedError> {
        let mut guard = self.state.lock().unwrap();
        if let Some(queue) = guard.receipts_queue.get_mut(&block_hash) {
            if let Some(next) = queue.pop_front() {
                return next.map_err(|msg| EvmFeedError::RpcRemote {
                    code: -32000,
                    message: msg,
                });
            }
        }
        Ok(guard.receipts_default.get(&block_hash).cloned())
    }

    async fn eth_get_logs(&self, filter: &LogFilter) -> Result<Vec<EvmLog>, EvmFeedError> {
        let mut guard = self.state.lock().unwrap();
        guard.eth_get_logs_calls += 1;
        if let Some(limit) = guard.max_logs_range_without_error {
            if filter.to_block.saturating_sub(filter.from_block) >= limit {
                return Err(EvmFeedError::RpcRemote {
                    code: -32005,
                    message: "query returned more than 10000 results".to_string(),
                });
            }
        }
        let mut out = Vec::new();
        for blk in filter.from_block..=filter.to_block {
            if let Some(logs) = guard.logs_by_block.get(&blk) {
                out.extend(logs.iter().cloned());
            }
        }
        Ok(out)
    }

    async fn eth_get_code(
        &self,
        address: Address,
        _block: BlockTag,
    ) -> Result<Bytes, EvmFeedError> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .code_by_addr
            .get(&address)
            .cloned()
            .unwrap_or_default())
    }

    async fn eth_call(
        &self,
        to: Address,
        data: Bytes,
        _block: BlockTag,
    ) -> Result<Bytes, EvmFeedError> {
        self.state
            .lock()
            .unwrap()
            .call_responses
            .get(&(to, data))
            .cloned()
            .ok_or_else(|| EvmFeedError::RpcRemote {
                code: -32000,
                message: "mock eth_call handler not configured".to_string(),
            })
    }

    async fn eth_get_storage_at(
        &self,
        address: Address,
        slot: B256,
        _block: BlockTag,
    ) -> Result<B256, EvmFeedError> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .storage_values
            .get(&(address, slot))
            .copied()
            .unwrap_or(B256::ZERO))
    }

    async fn batch_state_queries(
        &self,
        queries: &[BatchRpcRequest],
    ) -> Result<Vec<BatchRpcResponse>, EvmFeedError> {
        {
            let mut state = self.state.lock().unwrap();
            if let Some(mut next) = state.batch_queue.pop_front() {
                if let Some(BatchRpcRequest::EthCall {
                    block: BlockTag::Number(height),
                    ..
                }) = queries.first()
                {
                    state.batch_heights.push(*height);
                    if let Some(header) = state.finalized_after_batch.remove(height) {
                        state
                            .blocks_by_tag
                            .insert(BlockTag::Finalized.to_rpc_param(), header);
                    }
                    if state.revoked_at == Some(*height) {
                        next.as_mut().unwrap()[2] = BatchRpcResponse::Bytes(vec![0; 32].into());
                    }
                    if state
                        .replacement_after_batch
                        .as_ref()
                        .is_some_and(|h| h.number == *height)
                    {
                        let header = state.replacement_after_batch.take().unwrap();
                        state
                            .blocks_by_tag
                            .insert(BlockTag::Number(*height).to_rpc_param(), header);
                    }
                }
                return next;
            }
        }
        let mut out = Vec::with_capacity(queries.len());
        for query in queries {
            match query {
                BatchRpcRequest::EthCall { to, data, block } => {
                    out.push(BatchRpcResponse::Bytes(
                        self.eth_call(*to, data.clone(), *block).await?,
                    ));
                }
                BatchRpcRequest::EthGetStorageAt {
                    address,
                    slot,
                    block,
                } => {
                    out.push(BatchRpcResponse::Storage(
                        self.eth_get_storage_at(*address, *slot, *block).await?,
                    ));
                }
            }
        }
        Ok(out)
    }
}

fn bloom_with_bit(byte_idx: usize, bit_mask: u8) -> Bloom {
    let mut raw = [0u8; 256];
    raw[byte_idx] = bit_mask;
    Bloom::from(raw)
}

fn make_block_with_receipt(
    number: u64,
    hash_seed: u8,
    parent_hash: B256,
    _unused_bloom: Bloom,
    log_payload: &[u8],
) -> (EvmBlockHeader, Vec<EvmTransactionReceipt>) {
    let hash = keccak256([hash_seed, (number & 0xff) as u8]);
    let tx_hash = keccak256([hash_seed.wrapping_add(1), (number & 0xff) as u8]);
    let logs = vec![EvmLog {
        address: address!("1111111111111111111111111111111111111111"),
        topics: vec![
            keccak256(b"Swap(address,address,int256,int256)"),
            keccak256([hash_seed, (number & 0xff) as u8, 0xaa]),
        ],
        data: Bytes::copy_from_slice(log_payload),
        block_number: number,
        block_hash: hash,
        transaction_hash: tx_hash,
        transaction_index: 0,
        log_index: 0,
        removed: false,
    }];
    let bloom = compute_logs_bloom(&logs);
    let header = EvmBlockHeader {
        number,
        hash,
        parent_hash,
        timestamp: 1_765_000_000 + number * 2,
        logs_bloom: bloom,
        transactions: Some(vec![tx_hash]),
    };
    let receipt = EvmTransactionReceipt {
        transaction_hash: tx_hash,
        transaction_index: 0,
        block_hash: hash,
        block_number: number,
        status: true,
        logs_bloom: bloom,
        logs,
    };
    (header, vec![receipt])
}

fn build_seeded_engine_with_resting_order(
    venue: VenueId,
    symbol: &str,
) -> (
    Engine,
    tokio::sync::mpsc::UnboundedReceiver<engine::execution_worker::ControlCommand>,
) {
    let mut cfg = EngineConfig::default();
    cfg.ingestion.stale_threshold_us = u64::MAX;
    cfg.feed_validity.stale_age_us = u64::MAX;
    cfg.feed_validity.silence_limit_us = u64::MAX;

    let mut engine = Engine::new_deterministic(cfg, 1_000_000);
    let env = OrderIntentEnvelope {
        intent: OrderIntent {
            symbol: Symbol::new(symbol),
            asset_class: AssetClass::PredictionMarket,
            product_type: ProductType::PredictionMarket,
            compliance_context: ComplianceContext::default(),
            side: Side::Buy,
            quantity: Quantity(Decimal::from(10)),
            order_type: OrderType::Limit,
            price: Some(Price(Decimal::new(49, 2))),
            time_in_force: TimeInForce::GTC,
            strategy_id: "onchain_test".to_string(),
            target_venue: Some(venue),
        },
        lifecycle: OrderIntentLifecycle {
            created_ts: 1_000_000,
            valid_until: u64::MAX,
            ..Default::default()
        },
        client_order_id: "cid-onchain-1".to_string(),
        account_id: Some(AccountId("acct-onchain".to_string())),
        price_reference: None,
        source_book_identity: None,
    };
    let mut ledger = AccountLedger::with_cash_balance(Decimal::from(100_000));
    ledger
        .apply(LedgerAction::SubmitOrder {
            envelope: env,
            timestamp_us: 1_000_000,
        })
        .unwrap();
    engine.set_account_ledger(ledger);
    let (engine_queues, mut worker_queues) =
        create_execution_queues(ExecutionQueueConfig::default());
    engine.set_execution_queues(engine_queues);
    let (ctrl_tx, mut ctrl_rx) = tokio::sync::mpsc::unbounded_channel();
    engine.set_execution_control_sender(ctrl_tx);

    let ingester = engine.create_event_ingester_pair();
    ingester
        .lock()
        .unwrap()
        .ingest(MarketEvent::Snapshot(MarketSnapshot {
            symbol: Symbol::new(symbol),
            timestamp: 1_000_000,
            bids: vec![BookLevel::new_unchecked(0.49, 100.0)],
            asks: vec![BookLevel::new_unchecked(0.51, 100.0)],
            sequence: 1,
            source_venue: Some(venue),
            timestamps: Default::default(),
            provider_identity: None,
            is_synthetic: false,
        }))
        .unwrap();
    worker_queues
        .send_event(ExecutionEvent::OrderNew {
            order_id: OrderId("oid-onchain-1".to_string()),
            client_order_id: Some("cid-onchain-1".to_string()),
            account_id: Some(AccountId("acct-onchain".to_string())),
            symbol: Symbol::new(symbol),
            side: Side::Buy,
            quantity: Quantity(Decimal::from(10)),
            requested_price: Some(Price(Decimal::new(49, 2))),
            arrival_price: None,
            timestamp: 1_000_000,
            venue: Some(venue),
            strategy_id: "onchain_test".to_string(),
        })
        .unwrap();
    engine.tick().unwrap();
    while ctrl_rx.try_recv().is_ok() {}
    (engine, ctrl_rx)
}

#[test]
fn chain_finality_profiles_are_generic_eip155_and_fail_closed_on_invalid_config() {
    let eth = ChainFinalityPreset::EthL1.into_profile();
    assert_eq!(eth.chain_id, 1);
    assert_eq!(eth.canonical_tag, BlockTag::Finalized);
    assert_eq!(eth.slot_duration_ms, 12_000);
    assert_eq!(eth.reorg_ring_capacity, 64);
    assert_eq!(eth.bloom_retry_interval_ms, 25);
    assert_eq!(eth.bloom_retry_max_attempts, 12);

    let arb = ChainFinalityPreset::ArbitrumL2.into_profile();
    assert_eq!(arb.chain_id, 42_161);
    assert_eq!(arb.canonical_tag, BlockTag::Safe);
    assert_eq!(arb.reorg_ring_capacity, 4_096);

    let base = ChainFinalityPreset::BaseL2.into_profile();
    assert_eq!(base.chain_id, 8_453);
    assert_eq!(base.canonical_tag, BlockTag::Safe);
    assert_eq!(base.reorg_ring_capacity, 512);

    let poly = ChainFinalityPreset::PolygonPos.into_profile();
    assert_eq!(poly.chain_id, 137);
    assert_eq!(poly.canonical_tag, BlockTag::Finalized);
    assert_eq!(poly.confirmations_fallback, 32);

    let custom = ChainFinalityProfile::custom(10, "optimism-l2").expect("valid custom profile");
    assert_eq!(custom.chain_id, 10);
    assert!(ChainFinalityProfile::custom(0, "bad-zero").is_err());
    assert!(ChainFinalityProfile::custom(10, "   ").is_err());
    assert!(eth.clone().with_reorg_ring_capacity(0).validate().is_err());
    assert!(eth.with_bloom_retry(25, 0).validate().is_err());
}

#[tokio::test]
async fn reorg_detection_unwinds_fork_increments_metric_and_trips_feed_validity_and_cancel_all() {
    let transport = Arc::new(MockEvmRpcTransport::new(137));
    let metrics = Arc::new(OnchainFeedMetricsAtomic::new());
    let profile = ChainFinalityProfile::polygon_pos()
        .with_reorg_ring_capacity(4)
        .with_bloom_retry(0, 3);
    let mut processor =
        SpeculativeHeadProcessor::new(profile, Arc::clone(&transport), Arc::clone(&metrics))
            .expect("valid processor");

    let (b100, r100) = make_block_with_receipt(100, 1, B256::ZERO, bloom_with_bit(0, 0x01), b"a");
    let (b101, r101) = make_block_with_receipt(101, 2, b100.hash, bloom_with_bit(1, 0x02), b"b");
    let (b102_old, r102_old) =
        make_block_with_receipt(102, 3, b101.hash, bloom_with_bit(2, 0x04), b"c");
    // Fork at block 102 whose parent is b100 (unwinding b101 & b102_old).
    let (b101_fork, r101_fork) =
        make_block_with_receipt(101, 9, b100.hash, bloom_with_bit(3, 0x08), b"fork");

    for (hdr, rcp) in [
        (b100.clone(), r100),
        (b101.clone(), r101),
        (b102_old.clone(), r102_old),
        (b101_fork.clone(), r101_fork),
    ] {
        transport.insert_block(hdr, rcp);
    }

    let ev100 = processor.process_new_head(b100.clone()).await.unwrap();
    assert!(matches!(
        ev100.as_slice(),
        [ChainFeedEvent::SpeculativeBlock { .. }]
    ));
    let ev101 = processor.process_new_head(b101.clone()).await.unwrap();
    assert!(matches!(
        ev101.as_slice(),
        [ChainFeedEvent::SpeculativeBlock { .. }]
    ));
    let ev102 = processor.process_new_head(b102_old.clone()).await.unwrap();
    assert!(matches!(
        ev102.as_slice(),
        [ChainFeedEvent::SpeculativeBlock { .. }]
    ));
    assert_eq!(metrics.reorg_resync_count(), 0);

    // Fork arrives with parent == b100.hash -> ReorgDetected + common_ancestor_block == Some(100)!
    let ev_fork = processor.process_new_head(b101_fork.clone()).await.unwrap();
    assert_eq!(metrics.reorg_resync_count(), 1);
    let reorg_event = &ev_fork[0];
    assert!(matches!(
        reorg_event,
        ChainFeedEvent::ReorgDetected {
            chain_id: 137,
            common_ancestor_block: Some(100),
            old_tip_hash,
            new_tip_hash,
            requires_resync: false,
        } if *old_tip_hash == b102_old.hash && *new_tip_hash == b101_fork.hash
    ));

    // Trip FeedValidityGate AND Engine with the extracted onchain fault -> Gapped + cancel-all!
    let fault = OnchainFeedFault::from_feed_event(reorg_event).expect("reorg fault");
    let mut gate = FeedValidityGate::new(FeedValidityConfig::default());
    let key = VenueSymbol::new(VenueId::POLYMARKET, Symbol::new("TOKEN-YES"));
    gate.register_symbol(key.clone());
    let gate_outcome = apply_onchain_fault_to_feed_validity(
        &mut gate,
        &fault,
        VenueId::POLYMARKET,
        Some(&Symbol::new("TOKEN-YES")),
        5_000_000,
    );
    assert!(gate_outcome.entered_gapped);
    assert!(gate_outcome.should_cancel_open_orders);
    assert!(matches!(gate.state(&key), FeedValidity::Gapped { .. }));

    let (mut engine, mut ctrl_rx) =
        build_seeded_engine_with_resting_order(VenueId::POLYMARKET, "TOKEN-YES");
    let eng_outcome = apply_onchain_fault_to_engine(
        &mut engine,
        &fault,
        VenueId::POLYMARKET,
        Some(&Symbol::new("TOKEN-YES")),
        5_000_000,
    );
    assert!(eng_outcome.entered_gapped);
    assert!(eng_outcome.should_cancel_open_orders);
    assert!(matches!(
        ctrl_rx
            .try_recv()
            .expect("protective cancel command dispatched"),
        engine::execution_worker::ControlCommand::CancelOrders { .. }
    ));
    let snap = engine.telemetry().snapshot();
    assert_eq!(snap.counters.feed_gapped_transitions, 1);
    assert_eq!(snap.counters.feed_cancel_all_triggers, 1);
    assert_eq!(
        engine
            .ledger_view()
            .open_orders()
            .iter()
            .find(|o| o
                .order_id
                .as_ref()
                .is_some_and(|id| id.0 == "oid-onchain-1"))
            .map(|o| o.state),
        Some(LedgerOrderState::CancelPending)
    );

    // Deeper-than-ring fork (unknown parent_hash) forces requires_resync == true and clears ring.
    let (deep_fork, r_deep) =
        make_block_with_receipt(102, 77, keccak256(b"ancient-ancestor"), Bloom::ZERO, b"x");
    transport.insert_block(deep_fork.clone(), r_deep);
    let ev_deep = processor.process_new_head(deep_fork.clone()).await.unwrap();
    assert_eq!(metrics.reorg_resync_count(), 2);
    assert!(matches!(
        ev_deep.as_slice(),
        [ChainFeedEvent::ReorgDetected {
            chain_id: 137,
            common_ancestor_block: None,
            requires_resync: true,
            ..
        }]
    ));
    assert!(processor.reorg_ring().is_empty());

    // Canonical finality mismatch against speculative emission also triggers ReorgDetected.
    let (spec_hdr, spec_rcp) =
        make_block_with_receipt(200, 11, B256::ZERO, bloom_with_bit(4, 0x10), b"spec");
    let (canon_hdr, canon_rcp) =
        make_block_with_receipt(200, 12, B256::ZERO, bloom_with_bit(4, 0x10), b"canon");
    transport.insert_block(spec_hdr.clone(), spec_rcp);
    processor.process_new_head(spec_hdr).await.unwrap();
    transport.insert_block(canon_hdr.clone(), canon_rcp);
    transport.set_tag_block(BlockTag::Finalized, canon_hdr.clone());
    let canon_events = processor.verify_canonical_head().await.unwrap();
    assert_eq!(metrics.reorg_resync_count(), 3);
    assert!(matches!(
        canon_events.as_slice(),
        [ChainFeedEvent::ReorgDetected {
            chain_id: 137,
            requires_resync: true,
            new_tip_hash,
            ..
        }] if *new_tip_hash == canon_hdr.hash
    ));
}

#[tokio::test]
async fn receipts_bloom_mismatch_retries_recovers_and_times_out_fail_closed() {
    let transport = Arc::new(MockEvmRpcTransport::new(1));
    let metrics = Arc::new(OnchainFeedMetricsAtomic::new());
    let profile = ChainFinalityProfile::eth_l1().with_bloom_retry(0, 3);
    let mut processor =
        SpeculativeHeadProcessor::new(profile, Arc::clone(&transport), Arc::clone(&metrics))
            .expect("valid EthL1 processor");

    let expected_bloom = bloom_with_bit(10, 0x0f);
    let (b1, valid_r1) = make_block_with_receipt(500, 1, B256::ZERO, expected_bloom, b"swap1");

    // Attempt 1: None (receipts not indexed yet); Attempt 2: partial/corrupt bloom; Attempt 3: valid!
    let mut bad_bloom_r1 = valid_r1.clone();
    bad_bloom_r1[0].logs_bloom = bloom_with_bit(10, 0x01);
    transport.push_receipt_attempt(b1.hash, Ok(None));
    transport.push_receipt_attempt(b1.hash, Ok(Some(bad_bloom_r1)));
    transport.push_receipt_attempt(b1.hash, Ok(Some(valid_r1)));

    let recovered = processor.process_new_head(b1.clone()).await.unwrap();
    assert_eq!(metrics.bloom_retry_timeouts(), 0);
    assert!(matches!(
        recovered.as_slice(),
        [ChainFeedEvent::SpeculativeBlock {
            chain_id: 1,
            header,
            ..
        }] if header.hash == b1.hash
    ));
    assert_eq!(processor.reorg_ring().len(), 1);
    // Verify eth_getLogs was NEVER called on speculative head processing.
    assert_eq!(transport.state.lock().unwrap().eth_get_logs_calls, 0);

    // Block 501: receipts stay corrupt/incomplete across all 3 retries -> BloomVerificationTimeout!
    let (b2, valid_r2) =
        make_block_with_receipt(501, 2, b1.hash, bloom_with_bit(11, 0xff), b"swap2");
    let mut wrong_hash_r2 = valid_r2.clone();
    wrong_hash_r2[0].block_hash = keccak256(b"wrong-block-hash");
    // Empty receipts when header.logs_bloom != 0 MUST NOT be accepted as empty logs!
    transport.push_receipt_attempt(b2.hash, Ok(Some(Vec::new())));
    transport.push_receipt_attempt(b2.hash, Ok(Some(wrong_hash_r2)));
    transport.push_receipt_attempt(b2.hash, Ok(None));

    let timed_out = processor.process_new_head(b2.clone()).await.unwrap();
    assert_eq!(metrics.bloom_retry_timeouts(), 1);
    assert!(matches!(
        timed_out.as_slice(),
        [ChainFeedEvent::BloomVerificationTimeout {
            chain_id: 1,
            block_number: 501,
            block_hash,
        }] if *block_hash == b2.hash
    ));
    // Failed block MUST NOT be admitted to ReorgRingBuffer.
    assert_eq!(processor.reorg_ring().len(), 1);
    assert_eq!(processor.reorg_ring().tip().unwrap().number, 500);

    // Escalate BloomVerificationTimeout to FeedValidityGate -> Gapped + cancel-all!
    let fault = OnchainFeedFault::from_feed_event(&timed_out[0]).expect("bloom timeout fault");
    let mut gate = FeedValidityGate::new(FeedValidityConfig::default());
    let outcome = apply_onchain_fault_to_feed_validity(
        &mut gate,
        &fault,
        VenueId::POLYMARKET,
        None,
        9_000_000,
    );
    assert!(outcome.entered_gapped);
    assert!(outcome.should_cancel_open_orders);
}

#[tokio::test]
async fn atomic_staging_verify_promote_backfill_commits_clean_and_rolls_back_corrupt_batches() {
    let transport = Arc::new(MockEvmRpcTransport::new(8453));
    let profile = ChainFinalityProfile::base_l2().with_state_lag_backoff_ms(vec![0, 0]);
    let coordinator =
        BlockBackfillCoordinator::new(profile, Arc::clone(&transport), 5).expect("coordinator");

    // Seed 5 valid contiguous blocks [1000..=1004].
    let mut parent = keccak256(b"anchor-999");
    let anchor = parent;
    for idx in 0..5_u64 {
        let num = 1000 + idx;
        let (hdr, rcp) = make_block_with_receipt(
            num,
            (idx + 1) as u8,
            parent,
            bloom_with_bit(idx as usize, 0x33),
            b"ok",
        );
        parent = hdr.hash;
        transport.insert_block(hdr, rcp);
    }

    let mem_sink = InMemoryBackfillSink::new();
    let dir = TempDir::new().expect("tempdir");
    let file_sink = AtomicFileBackfillSink::new(dir.path()).expect("file sink");

    let summaries = coordinator
        .backfill_range(1000, 1004, Some(anchor), &mem_sink, |blocks| {
            assert_eq!(blocks.len(), 5);
            Ok(())
        })
        .await
        .expect("clean 5-block batch commits atomically");
    assert_eq!(summaries.len(), 1);
    assert_eq!(summaries[0].from_block, 1000);
    assert_eq!(summaries[0].to_block, 1004);
    assert_eq!(summaries[0].block_count, 5);
    assert_eq!(mem_sink.committed_block_count(), 5);
    let committed_mem = mem_sink.committed_batches();
    assert_eq!(committed_mem.len(), 1);
    assert_eq!(
        summaries[0].tip_hash,
        committed_mem[0].blocks[4].header.hash
    );

    let file_summaries = coordinator
        .backfill_range(1000, 1004, Some(anchor), &file_sink, |_| Ok(()))
        .await
        .expect("file sink promotes atomically");
    assert_eq!(file_summaries, summaries);
    let (expected_name, _, _) =
        AtomicFileBackfillSink::serialize_batch(&committed_mem[0]).expect("serialize batch");
    let expected_file = dir.path().join(expected_name);
    assert!(expected_file.is_file());

    // Corrupt block #3 (1002) parent_hash -> rollback cleanly with ZERO partial commits!
    {
        let mut guard = transport.state.lock().unwrap();
        let b1002 = guard
            .blocks_by_tag
            .get_mut(&BlockTag::Number(1002).to_rpc_param())
            .unwrap();
        b1002.parent_hash = keccak256(b"corrupted-parent");
    }
    let bad_mem_sink = InMemoryBackfillSink::new();
    let bad_dir = TempDir::new().expect("tempdir bad parent");
    let bad_file_sink = AtomicFileBackfillSink::new(bad_dir.path()).expect("file sink");
    let err = coordinator
        .backfill_range(1000, 1004, Some(anchor), &bad_mem_sink, |_| Ok(()))
        .await
        .expect_err("corrupted parent_hash must roll back");
    assert!(matches!(
        err,
        EvmFeedError::BackfillIntegrity {
            block_number: 1002,
            ..
        }
    ));
    assert_eq!(bad_mem_sink.committed_block_count(), 0);
    assert!(coordinator
        .backfill_range(1000, 1004, Some(anchor), &bad_file_sink, |_| Ok(()))
        .await
        .is_err());
    assert_eq!(std::fs::read_dir(bad_dir.path()).unwrap().count(), 0);

    // Restore block #3 parent_hash, then corrupt its receipt logsBloom -> rollback with 0 commits!
    let b1001_hash = transport
        .eth_get_block_by_number(BlockTag::Number(1001))
        .await
        .unwrap()
        .unwrap()
        .hash;
    let b1002_hash = {
        let mut guard = transport.state.lock().unwrap();
        let b1002 = guard
            .blocks_by_tag
            .get_mut(&BlockTag::Number(1002).to_rpc_param())
            .unwrap();
        b1002.parent_hash = b1001_hash;
        b1002.hash
    };
    {
        let mut guard = transport.state.lock().unwrap();
        guard.receipts_default.get_mut(&b1002_hash).unwrap()[0].logs_bloom = Bloom::ZERO;
    }
    let bad_bloom_sink = InMemoryBackfillSink::new();
    let bloom_err = coordinator
        .backfill_range(1000, 1004, Some(anchor), &bad_bloom_sink, |_| Ok(()))
        .await
        .expect_err("corrupted logsBloom must roll back");
    assert!(matches!(
        bloom_err,
        EvmFeedError::BackfillIntegrity {
            block_number: 1002,
            ..
        }
    ));
    assert_eq!(bad_bloom_sink.committed_block_count(), 0);

    // Also verify eth_get_logs_chunked splits automatically on RPC log-limit errors.
    {
        let mut guard = transport.state.lock().unwrap();
        guard.max_logs_range_without_error = Some(2);
        for blk in 10..=15_u64 {
            let (hdr, rcp) = make_block_with_receipt(blk, blk as u8, B256::ZERO, Bloom::ZERO, b"l");
            guard.logs_by_block.insert(blk, rcp[0].logs.clone());
            guard
                .blocks_by_tag
                .insert(BlockTag::Number(blk).to_rpc_param(), hdr);
        }
    }
    let logs = eth_get_logs_chunked(
        transport.as_ref(),
        &LogFilter {
            from_block: 10,
            to_block: 15,
            addresses: Vec::new(),
            topics: Vec::new(),
        },
        10,
    )
    .await
    .expect("chunked split-on-limit recovers all 6 blocks");
    assert_eq!(logs.len(), 6);
    assert!(transport.state.lock().unwrap().eth_get_logs_calls > 1);
}

struct MockExpectedState {
    target_contract: Address,
    slot: B256,
    expected_call_bytes: Bytes,
    expected_storage: B256,
}

impl ExpectedOnchainState for MockExpectedState {
    fn queries(&self, block: BlockTag) -> Vec<BatchRpcRequest> {
        vec![
            BatchRpcRequest::EthCall {
                to: self.target_contract,
                data: Bytes::from_static(&[0x38, 0x50, 0xc7, 0xbd]),
                block,
            },
            BatchRpcRequest::EthGetStorageAt {
                address: self.target_contract,
                slot: self.slot,
                block,
            },
        ]
    }

    fn verify(&self, _block_number: u64, responses: &[BatchRpcResponse]) -> Result<(), String> {
        if responses.len() != 2 {
            return Err("unexpected batch response count".to_string());
        }
        if responses[0] != BatchRpcResponse::Bytes(self.expected_call_bytes.clone()) {
            return Err("eth_call slot0/balanceOf mismatch".to_string());
        }
        if responses[1] != BatchRpcResponse::Storage(self.expected_storage) {
            return Err("eth_getStorageAt liquidity mismatch".to_string());
        }
        Ok(())
    }
}

#[tokio::test]
async fn window_boundary_rpc_self_check_advances_verified_block_and_escalates_drift() {
    let transport = Arc::new(MockEvmRpcTransport::new(1));
    let metrics = Arc::new(OnchainFeedMetricsAtomic::new());
    let profile = ChainFinalityProfile::eth_l1().with_state_lag_backoff_ms(vec![0, 0]);
    let verifier = WindowStateVerifier::new(profile, Arc::clone(&transport), Arc::clone(&metrics))
        .expect("valid verifier");

    let contract = address!("2222222222222222222222222222222222222222");
    let slot = B256::with_last_byte(7);
    let expected_call = Bytes::from_static(&[0xaa, 0xbb, 0xcc, 0xdd]);
    let expected_storage = B256::with_last_byte(0x42);
    let expected = MockExpectedState {
        target_contract: contract,
        slot,
        expected_call_bytes: expected_call.clone(),
        expected_storage,
    };

    // First attempt returns transient state-lag error; retry succeeds and advances last_verified_block!
    {
        let mut guard = transport.state.lock().unwrap();
        guard.batch_queue.push_back(Err(EvmFeedError::RpcRemote {
            code: -32000,
            message: "missing trie node for block 21000000".to_string(),
        }));
        guard.batch_queue.push_back(Ok(vec![
            BatchRpcResponse::Bytes(expected_call.clone()),
            BatchRpcResponse::Storage(expected_storage),
        ]));
    }
    let ok_outcome = verifier
        .verify_window_boundary(21_000_000, &expected)
        .await
        .expect("retry succeeds");
    assert_eq!(
        ok_outcome,
        StateCheckOutcome::Verified {
            chain_id: 1,
            block_number: 21_000_000,
        }
    );
    assert_eq!(metrics.last_verified_block(), 21_000_000);
    assert_eq!(metrics.window_drift_count(), 0);

    // Drifted storage value at block 21_000_010 -> DriftDetected, window_drift_count += 1,
    // last_verified_block stays 21_000_000, and FeedValidityGate + Engine trip fail-closed!
    {
        let mut guard = transport.state.lock().unwrap();
        guard.batch_queue.push_back(Ok(vec![
            BatchRpcResponse::Bytes(expected_call),
            BatchRpcResponse::Storage(B256::with_last_byte(0x99)),
        ]));
    }
    let drift_outcome = verifier
        .verify_window_boundary(21_000_010, &expected)
        .await
        .expect("drift returned as outcome");
    assert!(matches!(
        drift_outcome,
        StateCheckOutcome::DriftDetected {
            chain_id: 1,
            block_number: 21_000_010,
            ..
        }
    ));
    assert_eq!(metrics.window_drift_count(), 1);
    assert_eq!(metrics.last_verified_block(), 21_000_000);

    let fault = drift_outcome.into_fault().expect("drift fault");
    let (mut engine, mut ctrl_rx) =
        build_seeded_engine_with_resting_order(VenueId::POLYMARKET, "TOKEN-YES");
    let transition = apply_onchain_fault_to_engine(
        &mut engine,
        &fault,
        VenueId::POLYMARKET,
        Some(&Symbol::new("TOKEN-YES")),
        7_000_000,
    );
    assert!(transition.entered_gapped);
    assert!(transition.should_cancel_open_orders);
    assert!(matches!(
        ctrl_rx
            .try_recv()
            .expect("drift protective cancel dispatched"),
        engine::execution_worker::ControlCommand::CancelOrders { .. }
    ));
    assert_eq!(
        engine
            .telemetry()
            .snapshot()
            .counters
            .feed_cancel_all_triggers,
        1
    );

    // OnchainFeedMetricsAtomic snapshot matches #/$defs/onchainStateCheck schema!
    let check = metrics.snapshot(1, "univ3:ethereum");
    check
        .validate()
        .expect("snapshot validates against cold schema");
    assert_eq!(check.chain_id, 1);
    assert_eq!(check.venue, "univ3:ethereum");
    assert_eq!(check.window_drift_count, 1);
    assert_eq!(check.last_verified_block, 21_000_000);
}

#[tokio::test]
async fn verify_evm_contract_startup_enforces_chain_allowlist_code_hash_decimals_and_symbols() {
    let transport = MockEvmRpcTransport::new(1);
    let usdc_addr = address!("a0b86991c6218b36c1d19d4a2e9eb0ce3606eb48");
    let mkr_addr = address!("9f8f72aa9304c8b593d555f12ef6589cc3a579a2");
    let rogue_addr = address!("deadbeefdeadbeefdeadbeefdeadbeefdeadbeef");
    let usdc_code = Bytes::from_static(&[0x60, 0x80, 0x60, 0x40, 0x52]);
    let mkr_code = Bytes::from_static(&[0x60, 0x60, 0x60, 0x40, 0x52]);

    let mut dec_6_word = [0u8; 32];
    dec_6_word[31] = 6;
    let mut dec_18_word = [0u8; 32];
    dec_18_word[31] = 18;
    let mut dec_37_word = [0u8; 32];
    dec_37_word[31] = 37;

    let usdc_sym_abi = Bytes::from("USDC".to_string().abi_encode());
    let mut mkr_sym_bytes32 = [0u8; 32];
    mkr_sym_bytes32[..3].copy_from_slice(b"MKR");

    {
        let mut guard = transport.state.lock().unwrap();
        guard.code_by_addr.insert(usdc_addr, usdc_code.clone());
        guard.code_by_addr.insert(mkr_addr, mkr_code.clone());
        guard.call_responses.insert(
            (usdc_addr, encode_erc20_decimals_call()),
            Bytes::copy_from_slice(&dec_6_word),
        );
        guard
            .call_responses
            .insert((usdc_addr, encode_erc20_symbol_call()), usdc_sym_abi);
        guard.call_responses.insert(
            (mkr_addr, encode_erc20_decimals_call()),
            Bytes::copy_from_slice(&dec_18_word),
        );
        guard.call_responses.insert(
            (mkr_addr, encode_erc20_symbol_call()),
            Bytes::copy_from_slice(&mkr_sym_bytes32),
        );
    }

    // 1. Standard ABI string ERC-20 ("USDC", 6 decimals) with pinned code_hash passes!
    let verified_usdc = verify_evm_contract_startup(
        &transport,
        &EvmContractStartupSpec {
            expected_chain_id: 1,
            allowed_contracts: vec![usdc_addr, mkr_addr],
            contract_address: usdc_addr,
            expected_code_hash: Some(keccak256(usdc_code.as_ref())),
            expected_erc20: Some(ExpectedErc20Spec {
                expected_decimals: 6,
                expected_symbol: Some("USDC".to_string()),
            }),
        },
    )
    .await
    .expect("USDC startup verification passes");
    assert_eq!(verified_usdc.decimals, Some(6));
    assert_eq!(verified_usdc.symbol.as_deref(), Some("USDC"));

    // 2. Legacy bytes32 ERC-20 ("MKR", 18 decimals) passes!
    let verified_mkr = verify_evm_contract_startup(
        &transport,
        &EvmContractStartupSpec {
            expected_chain_id: 1,
            allowed_contracts: vec![usdc_addr, mkr_addr],
            contract_address: mkr_addr,
            expected_code_hash: Some(keccak256(mkr_code.as_ref())),
            expected_erc20: Some(ExpectedErc20Spec {
                expected_decimals: 18,
                expected_symbol: Some("MKR".to_string()),
            }),
        },
    )
    .await
    .expect("legacy bytes32 MKR startup verification passes");
    assert_eq!(verified_mkr.decimals, Some(18));
    assert_eq!(verified_mkr.symbol.as_deref(), Some("MKR"));

    // 3. Chain ID mismatch fails closed.
    let err = verify_evm_contract_startup(
        &transport,
        &EvmContractStartupSpec {
            expected_chain_id: 137,
            allowed_contracts: vec![usdc_addr],
            contract_address: usdc_addr,
            expected_code_hash: None,
            expected_erc20: None,
        },
    )
    .await
    .expect_err("wrong chain_id must fail");
    assert!(matches!(
        err,
        EvmFeedError::ChainIdMismatch {
            expected: 137,
            actual: 1
        }
    ));

    // 4. Non-allowlisted address fails closed.
    let err = verify_evm_contract_startup(
        &transport,
        &EvmContractStartupSpec {
            expected_chain_id: 1,
            allowed_contracts: vec![usdc_addr],
            contract_address: rogue_addr,
            expected_code_hash: None,
            expected_erc20: None,
        },
    )
    .await
    .expect_err("non-allowlisted contract must fail");
    assert!(matches!(err, EvmFeedError::ContractNotAllowlisted(a) if a == rogue_addr));

    // 5. Empty eth_getCode fails closed.
    let err = verify_evm_contract_startup(
        &transport,
        &EvmContractStartupSpec {
            expected_chain_id: 1,
            allowed_contracts: vec![rogue_addr],
            contract_address: rogue_addr,
            expected_code_hash: None,
            expected_erc20: None,
        },
    )
    .await
    .expect_err("empty bytecode must fail");
    assert!(matches!(err, EvmFeedError::EmptyContractCode(a) if a == rogue_addr));

    // 6. Code hash mismatch fails closed.
    let err = verify_evm_contract_startup(
        &transport,
        &EvmContractStartupSpec {
            expected_chain_id: 1,
            allowed_contracts: vec![usdc_addr],
            contract_address: usdc_addr,
            expected_code_hash: Some(keccak256(b"different-bytecode")),
            expected_erc20: None,
        },
    )
    .await
    .expect_err("code_hash mismatch must fail");
    assert!(matches!(err, EvmFeedError::CodeHashMismatch { .. }));

    // 7. Decimals mismatch & decimals > 36 (37) fail closed with zero silent fallback.
    let err = verify_evm_contract_startup(
        &transport,
        &EvmContractStartupSpec {
            expected_chain_id: 1,
            allowed_contracts: vec![usdc_addr],
            contract_address: usdc_addr,
            expected_code_hash: None,
            expected_erc20: Some(ExpectedErc20Spec {
                expected_decimals: 18,
                expected_symbol: None,
            }),
        },
    )
    .await
    .expect_err("decimals mismatch must fail");
    assert!(matches!(
        err,
        EvmFeedError::InvalidErc20Decimals {
            expected: 18,
            actual: 6,
            ..
        }
    ));

    transport.state.lock().unwrap().call_responses.insert(
        (usdc_addr, encode_erc20_decimals_call()),
        Bytes::copy_from_slice(&dec_37_word),
    );
    let err = verify_evm_contract_startup(
        &transport,
        &EvmContractStartupSpec {
            expected_chain_id: 1,
            allowed_contracts: vec![usdc_addr],
            contract_address: usdc_addr,
            expected_code_hash: None,
            expected_erc20: Some(ExpectedErc20Spec {
                expected_decimals: 37,
                expected_symbol: None,
            }),
        },
    )
    .await
    .expect_err("decimals > 36 must fail");
    assert!(matches!(err, EvmFeedError::InvalidErc20Decimals { .. }));

    // 8. Standard WS newHeads JSON-RPC subscription frame parsing.
    let ws_frame = format!(
        r#"{{"jsonrpc":"2.0","method":"eth_subscription","params":{{"subscription":"0x1","result":{{"number":"0x64","hash":"{:#x}","parentHash":"{:#x}","timestamp":"0x67550000","logsBloom":"{:#x}"}}}}}}"#,
        keccak256(b"blk100"),
        keccak256(b"blk99"),
        Bloom::ZERO
    );
    let parsed_head = parse_ws_new_head_frame(&ws_frame)
        .expect("parse ws frame")
        .expect("newHeads header");
    assert_eq!(parsed_head.number, 100);
    assert_eq!(parsed_head.hash, keccak256(b"blk100"));
}

#[path = "polygon/verification.rs"]
mod polygon;
