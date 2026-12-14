#![forbid(unsafe_code)]

use super::*;
use alloy_primitives::{Address, U256};
use alloy_sol_types::{SolCall, SolValue};
use hft_evm_chain_feed::{
    polymarket::{abi::*, *},
    ExpectedOnchainState,
};
use std::collections::BTreeMap;

#[tokio::test]
async fn startup_and_window_pin_exact_calldata_and_reorder_http_results() {
    let c = PolymarketPolygonContracts::default();
    let owner = Address::repeat_byte(1);
    let condition = B256::repeat_byte(2);
    let (header, receipts) = make_real_block_and_receipts(100, 5, B256::ZERO, 1);
    let block = header_to_rpc_json(&header, true);
    let rs = receipts_to_rpc_json(&receipts);
    let contracts = c.clone();
    let batches = Arc::new(AtomicUsize::new(0));
    let received = batches.clone();
    let (url, _, server) = spawn_http_json_rpc_mock(move |body, _| {
        let c = &contracts;
        let req: Value = serde_json::from_str(body).unwrap();
        let reply =
            |r: &Value, result: Value| json!({"jsonrpc":"2.0","id":r["id"],"result":result});
        let encode = |data: Vec<u8>| json!(format!("0x{}", hex::encode(data)));
        let word = |n: u64| encode(U256::from(n).abi_encode());
        if let Some(rows) = req.as_array() {
            let batch = received.fetch_add(1, Ordering::SeqCst);
            let check = |i: usize, address: Address, data: Vec<u8>, result: Value| {
                assert_eq!(rows[i]["method"], "eth_call");
                assert_eq!(
                    rows[i]["params"],
                    json!([{"to":format!("{address:#x}"),"data":encode(data)},"0x64"])
                );
                reply(&rows[i], result)
            };
            assert_eq!(rows.len(), 5);
            let operators = [c.ctf_exchange.address, c.neg_risk_ctf_exchange.address];
            let mut results = vec![];
            if batch == 0 {
                for (i, spender) in [operators[0], operators[1], c.neg_risk_adapter.address]
                    .into_iter()
                    .enumerate()
                {
                    results.push(check(
                        i,
                        c.usdc_e.address,
                        Collateral::allowanceCall { owner, spender }.abi_encode(),
                        word(50),
                    ));
                }
            } else {
                results.push(check(
                    0,
                    c.usdc_e.address,
                    Collateral::balanceOfCall { owner }.abi_encode(),
                    word(101),
                ));
                results.push(check(
                    1,
                    c.conditional_tokens.address,
                    ConditionalTokens::balanceOfBatchCall {
                        owners: vec![owner; 2],
                        ids: vec![U256::ONE, U256::MAX],
                    }
                    .abi_encode(),
                    encode(vec![U256::ONE, U256::from(22)].abi_encode()),
                ));
            }
            for operator in operators {
                results.push(check(
                    results.len(),
                    c.conditional_tokens.address,
                    ConditionalTokens::isApprovedForAllCall { owner, operator }.abi_encode(),
                    word(1),
                ));
            }
            if batch != 0 {
                results.push(check(
                    4,
                    c.conditional_tokens.address,
                    ConditionalTokens::payoutDenominatorCall { condition }.abi_encode(),
                    word(0),
                ));
            }
            results.reverse();
            return Value::Array(results).to_string();
        }
        let result = match req["method"].as_str().unwrap() {
            "eth_chainId" => json!("0x89"),
            "eth_blockNumber" => json!("0x64"),
            "eth_getCode" => json!("0x6123"),
            "eth_getBlockByNumber" => {
                let mut current = block.clone();
                if received.load(Ordering::SeqCst) == 3 {
                    current["hash"] = json!(B256::repeat_byte(33));
                }
                current
            }
            "eth_getBlockReceipts" => {
                assert_eq!(req["params"][0], block["hash"]);
                rs.clone()
            }
            "eth_call" => match req["params"][0]["data"].as_str().unwrap() {
                "0x313ce567" => word(6),
                "0x95d89b41" => encode("USDC".abi_encode()),
                _ => panic!("unexpected single call"),
            },
            _ => panic!("unexpected method"),
        };
        reply(&req, result).to_string()
    })
    .await;
    let rpc = Arc::new(HttpEvmRpcClient::new(HttpEvmRpcClientConfig::new(url)).unwrap());
    let proof = verify_polymarket_polygon_startup(
        rpc,
        &c,
        WalletRequirements {
            wallet: owner,
            minimum_allowance: U256::from(50),
            neg_risk_adapter_enabled: true,
        },
    )
    .await
    .unwrap();
    let mut monitor = PolygonMonitor::new(proof).unwrap();
    let mut engine = Engine::new_deterministic(EngineConfig::default(), 1_000_000);
    assert!(matches!(
        monitor
            .process_head(header, &mut engine, 1_000_000)
            .await
            .unwrap(),
        PolygonHead::Block(_)
    ));
    let mut expected = PolymarketExpectedState::new(
        owner,
        WalletBalances {
            usdc_e: U256::from(100),
            tokens: BTreeMap::from([(U256::MAX, U256::from(22)), (U256::ONE, U256::ONE)]),
        },
        BTreeMap::from([(condition, false)]),
    );
    expected.tolerance = U256::ONE;
    let check = monitor
        .check_window(&mut engine, &expected, None, 1_000_001)
        .await
        .unwrap();
    assert_eq!(check.metrics().last_verified_block, 100);
    assert_eq!(check.metrics().window_drift_count, 0);
    assert_eq!(batches.load(Ordering::SeqCst), 2);
    assert!(expected
        .verify(100, &[BatchRpcResponse::Bytes(Bytes::new())])
        .is_err());
    // A replacement at the same number after the second window batch invalidates the result.
    let key = VenueSymbol::new(VenueId::POLYMARKET, Symbol::new("YES"));
    engine.register_feed_symbol(key.venue, key.symbol.clone());
    assert!(matches!(
        monitor
            .check_window(&mut engine, &expected, None, 1_000_002)
            .await,
        Err(EvmFeedError::BackfillIntegrity { .. })
    ));
    assert!(engine.feed_validity().is_external_fault_latched(&key));
    assert_eq!(monitor.snapshot().reorg_resync_count, 1);
    server.abort();
}
