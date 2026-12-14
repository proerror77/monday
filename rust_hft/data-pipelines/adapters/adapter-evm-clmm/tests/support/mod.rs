#![forbid(unsafe_code)]
use super::{
    abi::{v3, v4},
    Startup,
};
use alloy_primitives::{
    aliases::{I24, U160, U24},
    Address, Bytes, B256, I256, U256,
};
use alloy_sol_types::{SolCall, SolEvent, SolValue};
use hft_clmm_book::*;
use hft_core::{Symbol, VenueId, VenueSymbol};
use hft_evm_chain_feed::*;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
};

pub const L: u128 = 1_000_000_000_000_000_000;
pub fn instrument() -> VenueSymbol {
    VenueSymbol::new(VenueId(900), Symbol::new("A-B"))
}
pub fn config(v4: bool, chain_id: u64) -> Startup {
    let [a, b, c, d] = [1, 2, 3, 4].map(Address::repeat_byte);
    let spec = if v4 {
        PoolSpec::V4 {
            chain_id,
            key: UniswapV4PoolKey {
                currency0: Address::ZERO,
                currency1: b,
                fee: 500,
                tick_spacing: 10,
                hooks: Address::ZERO,
                pool_manager: c,
                invert_pair: false,
            },
            state_view: d,
            token0_decimals: 18,
            token1_decimals: 18,
        }
    } else {
        PoolSpec::V3(UniswapV3PoolSpec {
            chain_id,
            pool_address: c,
            token0: a,
            token1: b,
            token0_decimals: 18,
            token1_decimals: 18,
            fee_pips: 500,
            tick_spacing: 10,
            invert_pair: false,
        })
    };
    Startup {
        spec,
        contracts: [(c, None), (d, None)].into(),
        initialize_block: 100,
        instrument: instrument(),
    }
}
fn tick(t: i32) -> I24 {
    I24::try_from(t).unwrap()
}
fn price(t: i32) -> U160 {
    U160::from(get_sqrt_ratio_at_tick(t).unwrap())
}

#[derive(Debug, Default, Clone, Copy)]
pub enum Fault {
    #[default]
    None,
    Chain,
    Code,
    Metadata(usize),
    Removed,
    WrongEmitter,
    WrongId,
    Price,
    Tick,
    Active,
    Net,
    Bloom,
    Hash,
    Malformed,
    Parent,
    CatchupBloom,
    CatchupLiquidity,
    PostBatchHash,
}
#[derive(Default)]
pub struct Control {
    pub fault: Fault,
    pub calls: usize,
    pub batches: usize,
    pub finalized: u64,
    pub finality_reads: std::collections::VecDeque<(u64, B256)>,
    pub latest_reads: std::collections::VecDeque<u64>,
    pub latest: Option<u64>,
    pub window_heights: Vec<u64>,
}

fn logs(spec: PoolSpec, height: u64, fault: Fault) -> Vec<EvmLog> {
    let mut out = vec![];
    let sender = Address::repeat_byte(9);
    let z = U256::ZERO;
    let lower = tick(-100);
    let upper = tick(100);
    match spec {
        PoolSpec::V3(_) => {
            if height == 100 {
                out.push(
                    v3::Initialize {
                        sqrtPriceX96: price(0),
                        tick: tick(0),
                    }
                    .encode_log_data(),
                );
                out.push(
                    v3::Mint {
                        sender,
                        owner: sender,
                        tickLower: lower,
                        tickUpper: upper,
                        amount: L + 1,
                        amount0: z,
                        amount1: z,
                    }
                    .encode_log_data(),
                );
                out.push(
                    v3::Burn {
                        owner: sender,
                        tickLower: lower,
                        tickUpper: upper,
                        amount: 1,
                        amount0: z,
                        amount1: z,
                    }
                    .encode_log_data(),
                );
            } else {
                out.push(
                    v3::Swap {
                        sender,
                        recipient: sender,
                        amount0: I256::MINUS_ONE,
                        amount1: I256::ONE,
                        sqrtPriceX96: price(1),
                        liquidity: L + u128::from(matches!(fault, Fault::CatchupLiquidity)),
                        tick: tick(1),
                    }
                    .encode_log_data(),
                );
            }
        }
        PoolSpec::V4 { key, .. } => {
            let id = if matches!(fault, Fault::WrongId) {
                B256::ZERO
            } else {
                key.pool_id().unwrap()
            };
            if height == 100 {
                out.push(
                    v4::Initialize {
                        id,
                        currency0: key.currency0,
                        currency1: key.currency1,
                        fee: U24::from(500),
                        tickSpacing: tick(10),
                        hooks: Address::ZERO,
                        sqrtPriceX96: price(0),
                        tick: tick(0),
                    }
                    .encode_log_data(),
                );
                out.push(
                    v4::ModifyLiquidity {
                        id,
                        sender,
                        tickLower: lower,
                        tickUpper: upper,
                        liquidityDelta: I256::try_from(L).unwrap(),
                        salt: B256::ZERO,
                    }
                    .encode_log_data(),
                );
            } else {
                out.push(
                    v4::Swap {
                        id,
                        sender,
                        amount0: 1,
                        amount1: -1,
                        sqrtPriceX96: price(1),
                        liquidity: L + u128::from(matches!(fault, Fault::CatchupLiquidity)),
                        tick: tick(1),
                        fee: U24::from(500),
                    }
                    .encode_log_data(),
                );
            }
        }
    }
    out.into_iter()
        .enumerate()
        .map(|(i, e)| EvmLog {
            address: if matches!(fault, Fault::WrongEmitter) {
                sender
            } else {
                spec.emitter()
            },
            topics: e.topics().to_vec(),
            data: if matches!(fault, Fault::Malformed) && i == 1 {
                Bytes::new()
            } else {
                e.data
            },
            block_number: height,
            block_hash: hash(height),
            transaction_hash: hash(height + 10),
            transaction_index: 0,
            log_index: i as u64,
            removed: matches!(fault, Fault::Removed),
        })
        .collect()
}
pub fn hash(h: u64) -> B256 {
    B256::from(U256::from(h))
}
pub fn header(spec: PoolSpec, h: u64, fault: Fault) -> EvmBlockHeader {
    EvmBlockHeader {
        number: h,
        hash: hash(h),
        parent_hash: hash(h - 1),
        timestamp: 1,
        logs_bloom: compute_logs_bloom(&logs(spec, h, fault)),
        transactions: Some(vec![hash(h + 10)]),
    }
}

fn bytes(v: Vec<u8>) -> Value {
    json!(Bytes::from(v))
}
fn response(req: &Value, result: Value) -> Value {
    json!({"id":req["id"],"jsonrpc":"2.0","result":result})
}
fn batch(spec: PoolSpec, rows: &[Value], control: &mut Control) -> Value {
    let metadata = rows[0]["params"][0]["data"] == bytes(v3::token0Call {}.abi_encode())
        || rows[0]["params"][0]["data"] == bytes(v4::poolManagerCall {}.abi_encode());
    let fault = control.fault;
    let mut pairs: Vec<(Address, Vec<u8>, Vec<u8>)> = vec![];
    let p = spec.emitter();
    let tag = rows[0]["params"][1].as_str().unwrap();
    let height = parse_hex_u64(tag).unwrap();
    assert!((100..=102).contains(&height) || Some(height) == control.latest);
    if metadata {
        match spec {
            PoolSpec::V3(s) => {
                pairs.extend([
                    (p, v3::token0Call {}.abi_encode(), s.token0.abi_encode()),
                    (p, v3::token1Call {}.abi_encode(), s.token1.abi_encode()),
                    (p, v3::feeCall {}.abi_encode(), 500u32.abi_encode()),
                    (
                        p,
                        v3::tickSpacingCall {}.abi_encode(),
                        tick(10).abi_encode(),
                    ),
                ]);
            }
            PoolSpec::V4 { state_view, .. } => pairs.push((
                state_view,
                v4::poolManagerCall {}.abi_encode(),
                p.abi_encode(),
            )),
        }
        for (t, _) in spec.tokens() {
            if !t.is_zero() {
                pairs.push((t, encode_erc20_decimals_call().to_vec(), 18u32.abi_encode()));
            }
        }
        if let Fault::Metadata(i) = fault {
            pairs[i].2 = 19u32.abi_encode();
        }
    } else {
        control.window_heights.push(height);
        let t = i32::from(height != 100);
        let px = price(t + i32::from(matches!(fault, Fault::Price)));
        let index = tick(t + i32::from(matches!(fault, Fault::Tick)));
        let active = L + u128::from(matches!(fault, Fault::Active));
        match spec {
            PoolSpec::V3(_) => {
                let slot = v3::slot0Return {
                    price: px,
                    tick: index,
                    index: 0,
                    cardinality: 1,
                    cardinalityNext: 1,
                    feeProtocol: 0,
                    unlocked: true,
                };
                pairs.push((
                    p,
                    v3::slot0Call {}.abi_encode(),
                    v3::slot0Call::abi_encode_returns(&slot),
                ));
                pairs.push((p, v3::liquidityCall {}.abi_encode(), active.abi_encode()));
            }
            PoolSpec::V4 {
                key,
                state_view: to,
                ..
            } => {
                let id = key.pool_id().unwrap();
                let slot = (px, index, U24::ZERO, U24::from(key.fee)).abi_encode();
                pairs.push((to, v4::getSlot0Call { id }.abi_encode(), slot));
                pairs.push((
                    to,
                    v4::getLiquidityCall { id }.abi_encode(),
                    active.abi_encode(),
                ));
            }
        }
        for i in [-100, 100] {
            let net = if i < 0 { L as i128 } else { -(L as i128) }
                + i128::from(matches!(fault, Fault::Net));
            let z = U256::ZERO;
            match spec {
                PoolSpec::V3(_) => pairs.push((
                    p,
                    v3::ticksCall { tick: tick(i) }.abi_encode(),
                    (L, net, z, z, z, z, z, true).abi_encode(),
                )),
                PoolSpec::V4 {
                    key, state_view, ..
                } => pairs.push((
                    state_view,
                    v4::getTickInfoCall {
                        id: key.pool_id().unwrap(),
                        tick: tick(i),
                    }
                    .abi_encode(),
                    (L, net, z, z).abi_encode(),
                )),
            }
        }
    }
    assert_eq!(pairs.len(), rows.len());
    control.batches += 1;
    Value::Array(
        pairs
            .into_iter()
            .zip(rows)
            .rev()
            .map(|((to, data, result), r)| {
                assert_eq!(r["method"], "eth_call");
                assert_eq!(
                    r["params"],
                    json!([{"to":format!("{to:#x}"),"data":bytes(data)},tag])
                );
                response(r, bytes(result))
            })
            .collect(),
    )
}

fn answer(spec: PoolSpec, r: &Value, c: &mut Control) -> Value {
    c.calls += 1;
    if let Some(rows) = r.as_array() {
        return batch(spec, rows, c);
    }
    let fault = c.fault;
    let result = match r["method"].as_str().unwrap() {
        "eth_chainId" => json!(format_hex_u64(
            spec.chain_id() + u64::from(matches!(fault, Fault::Chain))
        )),
        "eth_blockNumber" => json!(format_hex_u64(c.latest.unwrap_or(c.finalized))),
        "eth_getCode" => {
            if matches!(fault, Fault::Code) {
                json!("0x")
            } else {
                json!("0x6123")
            }
        }
        "eth_getBlockByNumber" => {
            let tag = r["params"][0].as_str().unwrap();
            let (h, mut hash) = match tag {
                "finalized" => c
                    .finality_reads
                    .pop_front()
                    .unwrap_or((c.finalized, hash(c.finalized))),
                "latest" => {
                    let h = c
                        .latest_reads
                        .pop_front()
                        .or(c.latest)
                        .unwrap_or(c.finalized);
                    (h, hash(h))
                }
                _ => {
                    let h = parse_hex_u64(tag).unwrap();
                    (h, hash(h))
                }
            };
            let mut b = header(spec, h, fault);
            if matches!(fault, Fault::Parent) && h == 101 {
                b.parent_hash = B256::ZERO;
            }
            if matches!(fault, Fault::Hash)
                || (matches!(fault, Fault::PostBatchHash) && c.window_heights.last() == Some(&h))
            {
                hash = B256::ZERO;
            }
            json!({"number":format_hex_u64(h),"hash":hash,"parentHash":b.parent_hash,"timestamp":"0x1","transactions":b.transactions,"logsBloom":b.logs_bloom})
        }
        "eth_getBlockReceipts" => {
            let block: B256 = serde_json::from_value(r["params"][0].clone()).unwrap();
            let h = U256::from_be_bytes(block.0).to::<u64>();
            assert!(h >= 100);
            let events = logs(spec, h, fault);
            let bloom = if matches!(fault, Fault::Bloom)
                || (h == 101 && matches!(fault, Fault::CatchupBloom))
            {
                Default::default()
            } else {
                compute_logs_bloom(&events)
            };
            let records:Vec<_>=events.iter().map(|l|json!({"address":l.address,"topics":l.topics,"data":l.data,"blockNumber":format_hex_u64(h),"blockHash":l.block_hash,"transactionHash":l.transaction_hash,"transactionIndex":"0x0","logIndex":format_hex_u64(l.log_index),"removed":l.removed})).collect();
            json!([{"transactionHash":hash(h+10),"transactionIndex":"0x0","blockHash":hash(h),"blockNumber":format_hex_u64(h),"status":"0x1","logsBloom":bloom,"logs":records}])
        }
        _ => panic!("unexpected RPC {r}"),
    };
    response(r, result)
}

pub async fn mock(spec: PoolSpec) -> (Arc<HttpEvmRpcClient>, Arc<Mutex<Control>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let state = Arc::new(Mutex::new(Control {
        finalized: 100,
        ..Default::default()
    }));
    let ctl = state.clone();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let mut io = BufReader::new(stream);
            let mut len = 0;
            loop {
                let mut line = String::new();
                if io.read_line(&mut line).await.unwrap() == 0 {
                    return;
                }
                if line == "\r\n" {
                    break;
                }
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap()
                }
            }
            let mut body = vec![0; len];
            io.read_exact(&mut body).await.unwrap();
            let reply = answer(
                spec,
                &serde_json::from_slice(&body).unwrap(),
                &mut ctl.lock().unwrap(),
            )
            .to_string();
            io.get_mut().write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",reply.len(),reply).as_bytes()).await.unwrap();
        }
    });
    (
        Arc::new(HttpEvmRpcClient::new(HttpEvmRpcClientConfig::new(url)).unwrap()),
        state,
    )
}
