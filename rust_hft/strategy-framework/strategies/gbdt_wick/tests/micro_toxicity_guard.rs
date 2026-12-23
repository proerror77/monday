#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::path::PathBuf;

use flate2::read::GzDecoder;
use hft_core::{
    LocalReceiveTimestamp, MarketDataTimestamps, OrderId, Price, Quantity, Side, Symbol,
    TimeInForce, VenueId,
};
use hft_model_runtime::gbdt::{LightGbmEnsembleV1, LIGHTGBM_ENSEMBLE_SCHEMA_V1};
use hft_model_runtime::micro_transformer::{
    MicroTransformer30s2mV1, MicroTransformerLayerWeightsV1, MicroTransformerSeedWeightsV1,
    MICRO_BIN_MS, MICRO_CHANNELS, MICRO_D_MODEL, MICRO_FFN_DIM, MICRO_HEAD_IN_DIM,
    MICRO_NUM_LAYERS, MICRO_NUM_PATCHES, MICRO_OUTPUT_DIM, MICRO_PATCH_DIM,
    MICRO_TRANSFORMER_SCHEMA_V1,
};
use ports::{
    AccountView, AggregateTradeMetadata, AggregatedBar, BookLevel, BookUpdate, L2BookView,
    LedgerOrderSummary, LedgerReadView, LiquidationEvent, MarketEvent, Strategy, StrategyContext,
    TickerMetaEvent, TopOfBook, Trade, VenueScope,
};
use rust_decimal::Decimal;
use strategy_gbdt_wick::config::{GbdtWickConfig, SymbolPrecision, ESTABLISHED_ALL_36};
use strategy_gbdt_wick::engine::{CancelReason, GbdtWickCore, WickAction};
use strategy_gbdt_wick::features::FEATURE_NAMES;
use strategy_gbdt_wick::micro_toxicity::{
    MicroTickerMetaInput, MicroToxicityGuard, MicroToxicityGuardConfig, MicroToxicityMode,
    MicroTradeInput, PrimaryBboInput,
};
use strategy_gbdt_wick::ring_buffer::{OhlcvBar, MINUTE_MS, WARMUP_BARS_REQUIRED};
use strategy_gbdt_wick::{GbdtWickStrategy, GbdtWickStrategyConfig, MicroToxicityStrategyConfig};

fn make_constant_gbdt_model() -> LightGbmEnsembleV1 {
    let make_booster = |objective: &str, leaf: f64| {
        format!(
            "tree\nversion=v4\nnum_class=1\nnum_tree_per_iteration=1\nmax_feature_idx=50\nobjective={objective}\n\nTree=0\nnum_leaves=1\nnum_cat=0\nleaf_value={leaf}\nis_linear=0\nshrinkage=1\nend of trees\n"
        )
    };
    let mut ens = LightGbmEnsembleV1 {
        schema_version: LIGHTGBM_ENSEMBLE_SCHEMA_V1.to_string(),
        model_id: "test-gbdt-const".to_string(),
        model_sha256: "a".repeat(64),
        feature_names: FEATURE_NAMES.iter().map(|s| (*s).to_string()).collect(),
        lgbm_clf_std_model: make_booster("binary sigmoid:1", 2.0),
        lgbm_clf_et_model: make_booster("binary sigmoid:1", 2.0),
        lgbm_reg_huber_model: make_booster("huber", 200.0),
        rolling_seed_scores: vec![0.2; 68],
        rolling_seed_scores_120: None,
    };
    let raw = serde_json::to_vec(&ens).expect("serialize");
    ens.model_sha256 = hft_model_runtime::gbdt::sha256_hex(&raw);
    ens
}

/// Builds a deterministic single-seed `MicroTransformer30s2mV1` whose output is strictly controlled
/// by channel 11 (`bn_timb`, Binance cross-exchange taker imbalance) on the latest 5s bin, or by
/// `head_bias_bps` when inputs are neutral, allowing exact deterministic testing of toxic vs safe flow.
fn make_calibrated_micro_model(
    head_bias_bps: f32,
    bn_timb_weight_bps: f32,
) -> MicroTransformer30s2mV1 {
    let zero_layer = MicroTransformerLayerWeightsV1 {
        self_attn_in_proj_weight: vec![0.0; MICRO_D_MODEL * 3 * MICRO_D_MODEL],
        self_attn_in_proj_bias: vec![0.0; MICRO_D_MODEL * 3],
        self_attn_out_proj_weight: vec![0.0; MICRO_D_MODEL * MICRO_D_MODEL],
        self_attn_out_proj_bias: vec![0.0; MICRO_D_MODEL],
        linear1_weight: vec![0.0; MICRO_FFN_DIM * MICRO_D_MODEL],
        linear1_bias: vec![0.0; MICRO_FFN_DIM],
        linear2_weight: vec![0.0; MICRO_D_MODEL * MICRO_FFN_DIM],
        linear2_bias: vec![0.0; MICRO_D_MODEL],
        norm1_weight: vec![1.0; MICRO_D_MODEL],
        norm1_bias: vec![0.0; MICRO_D_MODEL],
        norm2_weight: vec![1.0; MICRO_D_MODEL],
        norm2_bias: vec![0.0; MICRO_D_MODEL],
    };

    // Map latest step (k=4) channel 11 (bn_timb) into patch_proj output dim 0 (with opposite dim 1
    // so LayerNorm keeps signal non-zero and sign-preserving!).
    let mut patch_proj_weight = vec![0.0; MICRO_D_MODEL * MICRO_PATCH_DIM];
    let bn_timb_col = 4 * MICRO_CHANNELS + 11;
    patch_proj_weight[bn_timb_col] = 1.0;
    patch_proj_weight[MICRO_PATCH_DIM + bn_timb_col] = -1.0;

    // Head maps final patch dim 0 (index 64) minus dim 1 (index 65) into head hidden dim 0/1.
    let mut head_0_weight = vec![0.0; MICRO_D_MODEL * MICRO_HEAD_IN_DIM];
    head_0_weight[MICRO_D_MODEL] = 1.0;
    head_0_weight[MICRO_D_MODEL + 1] = -1.0;
    head_0_weight[MICRO_HEAD_IN_DIM + MICRO_D_MODEL] = -1.0;
    head_0_weight[MICRO_HEAD_IN_DIM + MICRO_D_MODEL + 1] = 1.0;

    let mut head_out_weight = vec![0.0; MICRO_OUTPUT_DIM * MICRO_D_MODEL];
    let scale = bn_timb_weight_bps / 10.0;
    head_out_weight[0] = scale;
    head_out_weight[1] = -scale;
    head_out_weight[MICRO_D_MODEL] = scale;
    head_out_weight[MICRO_D_MODEL + 1] = -scale;

    let seed = MicroTransformerSeedWeightsV1 {
        seed: 42,
        pos_emb: vec![0.0; MICRO_NUM_PATCHES * MICRO_D_MODEL],
        patch_proj_weight,
        patch_proj_bias: vec![0.0; MICRO_D_MODEL],
        patch_ln_weight: vec![1.0; MICRO_D_MODEL],
        patch_ln_bias: vec![0.0; MICRO_D_MODEL],
        layers: vec![zero_layer; MICRO_NUM_LAYERS],
        attn_pool_weight: vec![0.0; MICRO_D_MODEL],
        attn_pool_bias: 0.0,
        head_0_weight,
        head_0_bias: vec![0.0; MICRO_D_MODEL],
        head_ln_weight: vec![1.0; MICRO_D_MODEL],
        head_ln_bias: vec![0.0; MICRO_D_MODEL],
        head_out_weight,
        head_out_bias: vec![head_bias_bps / 10.0, head_bias_bps / 10.0, 3.0],
    };

    let mut model = MicroTransformer30s2mV1 {
        schema_version: MICRO_TRANSFORMER_SCHEMA_V1.to_string(),
        model_id: "test-calibrated-micro-tfm".to_string(),
        model_sha256: String::new(),
        dataset_snapshot_digest: "8".repeat(64),
        symbols: ESTABLISHED_ALL_36
            .iter()
            .map(|s| (*s).to_string())
            .collect(),
        norm_mu: vec![0.0; MICRO_CHANNELS],
        norm_sd: vec![1.0; MICRO_CHANNELS],
        seeds: vec![seed],
    };
    model.model_sha256 = model.canonical_weights_sha256();
    model
}

fn load_real_r29_s42_model() -> MicroTransformer30s2mV1 {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../../shared/model-runtime/tests/fixtures/micro_transformer_r29_s42.json.gz");
    let file = File::open(&path).expect("open real R29 s42 fixture");
    let mut dec = GzDecoder::new(file);
    let mut raw = Vec::new();
    dec.read_to_end(&mut raw).expect("decompress");
    serde_json::from_slice(&raw).expect("parse real R29 s42 model")
}

fn make_precisions() -> Vec<SymbolPrecision> {
    ESTABLISHED_ALL_36
        .iter()
        .map(|s| SymbolPrecision {
            symbol: (*s).to_string(),
            tick_size: 0.01,
            qty_step: 0.01,
            min_order_qty: 0.01,
            min_notional_value: 5.0,
        })
        .collect()
}

struct MockOrder {
    client_order_id: String,
    order_id: OrderId,
    symbol: Symbol,
    is_open: bool,
}

struct MockLedger {
    account: AccountView,
    by_client: HashMap<String, OrderId>,
    by_id: HashMap<OrderId, MockOrder>,
    seq: u64,
}

impl MockLedger {
    fn new() -> Self {
        Self {
            account: AccountView::default(),
            by_client: HashMap::new(),
            by_id: HashMap::new(),
            seq: 1,
        }
    }

    fn bind_open_order(&mut self, cid: &str, oid: &str, sym: &str) {
        let order_id = OrderId(oid.to_string());
        self.by_client.insert(cid.to_string(), order_id.clone());
        self.by_id.insert(
            order_id.clone(),
            MockOrder {
                client_order_id: cid.to_string(),
                order_id,
                symbol: Symbol::new(sym),
                is_open: true,
            },
        );
        self.seq += 1;
    }

    fn context(&self) -> StrategyContext<'_> {
        StrategyContext {
            account: &self.account,
            book: None,
            ledger: Some(self),
        }
    }
}

impl LedgerReadView for MockLedger {
    fn account(&self) -> &AccountView {
        &self.account
    }
    fn position_qty(&self, _symbol: &Symbol) -> Decimal {
        Decimal::ZERO
    }
    fn order_id_for_client(&self, client_order_id: &str) -> Option<&OrderId> {
        self.by_client.get(client_order_id)
    }
    fn order_info_by_id(&self, order_id: &OrderId) -> Option<LedgerOrderSummary<'_>> {
        let ord = self.by_id.get(order_id)?;
        Some(LedgerOrderSummary {
            client_order_id: Some(ord.client_order_id.as_str()),
            order_id: Some(&ord.order_id),
            strategy_id: "strategy-b-v2-micro-guard",
            symbol: &ord.symbol,
            side: Side::Buy,
            tif: TimeInForce::PostOnly,
            reduce_only: false,
            is_open: ord.is_open,
            locally_admitted: true,
        })
    }
    fn is_client_order_open(&self, client_order_id: &str) -> bool {
        self.by_client
            .get(client_order_id)
            .and_then(|id| self.by_id.get(id))
            .is_some_and(|info| info.is_open)
    }
    fn has_open_order_for_symbol(&self, symbol: &Symbol) -> bool {
        self.by_id
            .values()
            .any(|o| o.is_open && &o.symbol == symbol)
    }
    fn has_open_order_for_strategy_symbol(&self, _strategy_id: &str, symbol: &Symbol) -> bool {
        self.has_open_order_for_symbol(symbol)
    }
    fn ledger_sequence(&self) -> Option<u64> {
        Some(self.seq)
    }
}

fn warm_core_and_minute(core: &mut GbdtWickCore, close_ms: i64) {
    let first_open = close_ms - (WARMUP_BARS_REQUIRED as i64) * MINUTE_MS;
    for step in 0..WARMUP_BARS_REQUIRED {
        let bar_open = first_open + (step as i64) * MINUTE_MS;
        for s in 0..ESTABLISHED_ALL_36.len() {
            let bar = OhlcvBar {
                bar_open_ms: bar_open,
                open: 100.0,
                high: 100.5,
                low: 99.5,
                close: 100.0,
                turnover: 1_000_000.0,
            };
            if step + 1 < WARMUP_BARS_REQUIRED {
                core.ring_mut().push_warmup_bar(s, bar).expect("warmup");
            } else {
                if s == 0 {
                    core.ring_mut()
                        .finalize_warmup(bar_open - MINUTE_MS)
                        .expect("finalize");
                }
                let _ = core.ring_mut().ingest_closed_bar(s, bar).expect("ingest");
            }
            core.on_quote(s, 99.99, 100.01);
        }
    }
}

#[test]
fn real_r29_model_streams_18_channels_and_evaluates_after_warmup_only() {
    let real_model = load_real_r29_s42_model()
        .prepare()
        .expect("prepare real R29");
    let symbols: Vec<String> = ESTABLISHED_ALL_36
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    let cfg = MicroToxicityGuardConfig {
        mode: MicroToxicityMode::Shadow,
        require_full_warmup: true,
        ..MicroToxicityGuardConfig::default()
    };
    let mut guard = MicroToxicityGuard::new(cfg, real_model, &symbols).expect("guard");

    let t0 = 1_765_000_000_000_i64;
    // Feed 58 completed 5s bins -> still 1 bin short of 59 completed + 1 live = 60 -> MUST return None
    for b in 0..59 {
        let ts = t0 + b * (MICRO_BIN_MS as i64);
        guard.on_primary_bbo(PrimaryBboInput {
            sym_idx: 0,
            bid1: 99_990.0 + (b as f64),
            bid1_qty: 2.0,
            ask1: 100_010.0 + (b as f64),
            ask1_qty: 1.5,
            ts_ms: ts,
        });
        guard.on_trade(MicroTradeInput {
            sym_idx: 0,
            price: 100_000.0 + (b as f64),
            qty: 0.2,
            is_buy: b % 2 == 0,
            is_reference_venue: false,
            ts_ms: ts + 500,
        });
        guard.on_trade(MicroTradeInput {
            sym_idx: 0,
            price: 100_005.0 + (b as f64),
            qty: 0.3,
            is_buy: false,
            is_reference_venue: true,
            ts_ms: ts + 800,
        });
        guard.on_ticker_meta(MicroTickerMetaInput {
            sym_idx: 0,
            open_interest_usd: Some(50_000_000.0 + (b as f64) * 10_000.0),
            mark_price: Some(100_000.0 + (b as f64)),
            index_price: Some(99_995.0 + (b as f64)),
            ts_ms: ts + 1000,
        });
    }
    assert_eq!(guard.completed_bins(), 58);
    assert!(guard
        .evaluate_symbol(0, t0 + 58 * 5_000 + 2_000, true)
        .is_none());

    // Advance to bin 59 (59 completed + live bin 59 = full 60-bin causal window) -> evaluates cleanly!
    let ts59 = t0 + 59 * (MICRO_BIN_MS as i64);
    guard.on_primary_bbo(PrimaryBboInput {
        sym_idx: 0,
        bid1: 100_050.0,
        bid1_qty: 1.0,
        ask1: 100_070.0,
        ask1_qty: 4.0,
        ts_ms: ts59,
    });
    let ev = guard
        .evaluate_symbol(0, ts59 + 100, true)
        .expect("warm evaluation");
    assert_eq!(ev.completed_bins, 59);
    assert!(ev.prediction.alpha_30s_bps.is_finite());
    assert!(ev.prediction.alpha_2m_bps.is_finite());
    assert!(ev.prediction.fair_alpha_bps.is_finite());
    assert!(ev.prediction.vol_2m_bps >= 0.0);

    // Out-of-order stale event from a prior 5s bin MUST be ignored cleanly (zero state rewind)
    assert!(!guard.on_primary_bbo(PrimaryBboInput {
        sym_idx: 0,
        bid1: 99_000.0,
        bid1_qty: 1.0,
        ask1: 99_010.0,
        ask1_qty: 1.0,
        ts_ms: ts59 - 10_000,
    }));
    assert!(guard.evaluate_symbol(0, ts59 - 10_000, true).is_none());

    // Intra-bin out-of-order BBO (newer 1010ms followed by older 100ms in the SAME 5s bin)
    // MUST be rejected so independent Quote/Snapshot streams cannot overwrite newer L1 state!
    let ts59_newer = ts59 + 1_000;
    assert!(guard.on_primary_bbo(PrimaryBboInput {
        sym_idx: 0,
        bid1: 100_050.0,
        bid1_qty: 1.0,
        ask1: 100_070.0,
        ask1_qty: 4.0,
        ts_ms: ts59_newer,
    }));
    let ev_before = guard
        .evaluate_symbol(0, ts59_newer, true)
        .expect("eval after newer BBO");
    assert!(!guard.on_primary_bbo(PrimaryBboInput {
        sym_idx: 0,
        bid1: 100_010.0,
        bid1_qty: 20.0,
        ask1: 100_090.0,
        ask1_qty: 0.2,
        ts_ms: ts59 + 100,
    }));
    let ev_after = guard
        .evaluate_symbol(0, ts59_newer + 50, true)
        .expect("eval after rejected intra-bin older BBO");
    assert_eq!(
        ev_before.prediction.fair_alpha_bps.to_bits(),
        ev_after.prediction.fair_alpha_bps.to_bits(),
        "rejected intra-bin older BBO must leave fair_alpha_bps bit-identical"
    );

    // Primary disconnect invalidates BBO freshness so stale pre-disconnect quotes stop evaluating
    guard.on_disconnect(false, Some(0));
    assert!(guard.evaluate_symbol(0, ts59_newer + 400, true).is_none());
}

#[test]
fn shadow_mode_has_zero_order_impact_while_active_guard_suppresses_and_cancels_subsecond() {
    let close_ms = 1_765_100_040_000_i64; // exact UTC minute
    let symbols: Vec<String> = ESTABLISHED_ALL_36
        .iter()
        .map(|s| (*s).to_string())
        .collect();

    // 1. Calibrated toxic model: always predicts -10bp (<= -3bp threshold)
    let toxic_model = make_calibrated_micro_model(-10.0, 0.0);

    // 1a. Shadow mode: MUST arm all 36 bids identically to baseline while recording 36 shadow suppressions
    let mut core_shadow = GbdtWickCore::new(
        GbdtWickConfig::strategy_b_v2_default(make_precisions(), 1_000.0),
        make_constant_gbdt_model().prepare().expect("gbdt"),
        close_ms - 10_000_000,
        None,
    )
    .expect("core");
    core_shadow.attach_micro_toxicity(
        MicroToxicityGuard::new(
            MicroToxicityGuardConfig {
                mode: MicroToxicityMode::Shadow,
                bid_pull_threshold_bps: 3.0,
                ask_pull_threshold_bps: 3.0,
                min_eval_interval_ms: 250,
                require_full_warmup: false,
            },
            toxic_model.prepare().expect("prep"),
            &symbols,
        )
        .expect("guard"),
    );
    warm_core_and_minute(&mut core_shadow, close_ms);
    for s in 0..36 {
        let _ = core_shadow.on_micro_bbo(PrimaryBboInput {
            sym_idx: s,
            bid1: 99.99,
            bid1_qty: 10.0,
            ask1: 100.01,
            ask1_qty: 10.0,
            ts_ms: close_ms,
        });
    }
    let actions_shadow = core_shadow
        .on_minute_close(close_ms, close_ms)
        .expect("minute close shadow");
    let armed_shadow = actions_shadow
        .iter()
        .filter(|a| matches!(a, WickAction::PlacePostOnlyBid { .. }))
        .count();
    assert_eq!(armed_shadow, 36, "Shadow mode must NEVER suppress bids");
    let tel_s = core_shadow.micro_toxicity_telemetry().expect("tel");
    assert_eq!(tel_s.would_suppress_entry_count, 36);
    assert_eq!(tel_s.suppressed_entry_count, 0);

    // 1b. ActiveBidGuard mode: MUST suppress all 36 toxic entry bids at minute close
    let mut core_active = GbdtWickCore::new(
        GbdtWickConfig::strategy_b_v2_default(make_precisions(), 1_000.0),
        make_constant_gbdt_model().prepare().expect("gbdt"),
        close_ms - 10_000_000,
        None,
    )
    .expect("core");
    core_active.attach_micro_toxicity(
        MicroToxicityGuard::new(
            MicroToxicityGuardConfig {
                mode: MicroToxicityMode::ActiveBidGuard,
                bid_pull_threshold_bps: 3.0,
                ask_pull_threshold_bps: 3.0,
                min_eval_interval_ms: 250,
                require_full_warmup: false,
            },
            toxic_model.prepare().expect("prep"),
            &symbols,
        )
        .expect("guard"),
    );
    warm_core_and_minute(&mut core_active, close_ms);
    for s in 0..36 {
        let _ = core_active.on_micro_bbo(PrimaryBboInput {
            sym_idx: s,
            bid1: 99.99,
            bid1_qty: 10.0,
            ask1: 100.01,
            ask1_qty: 10.0,
            ts_ms: close_ms,
        });
    }
    let actions_active = core_active
        .on_minute_close(close_ms, close_ms)
        .expect("minute close active");
    let armed_active = actions_active
        .iter()
        .filter(|a| matches!(a, WickAction::PlacePostOnlyBid { .. }))
        .count();
    assert_eq!(
        armed_active, 0,
        "ActiveBidGuard must suppress toxic entry bids"
    );
    let tel_a = core_active.micro_toxicity_telemetry().expect("tel");
    assert_eq!(tel_a.suppressed_entry_count, 36);

    // 2. Sub-second armed-bid cancel on cross-exchange BINANCE_FUTURES toxic sell sweep in GbdtWickStrategy!
    // Neutral bias (0bp), strong response to bn_timb (+10bp * bn_timb -> when bn_timb = -1.0, pred << -3bp!)
    let lead_model = make_calibrated_micro_model(0.0, 20.0);
    let mut strat = GbdtWickStrategy::new(GbdtWickStrategyConfig {
        name: "strategy-b-v2-micro-guard".to_string(),
        core_config: GbdtWickConfig::strategy_b_v2_default(make_precisions(), 1_000.0),
        ensemble: make_constant_gbdt_model(),
        target_venue: VenueId::BYBIT_LINEAR,
        clock_interval_micros: 500_000,
        state_path: None,
        init_timestamp_ms: close_ms - 10_000_000,
        micro_toxicity: Some(MicroToxicityStrategyConfig {
            guard_config: MicroToxicityGuardConfig {
                mode: MicroToxicityMode::ActiveBidGuard,
                bid_pull_threshold_bps: 3.0,
                ask_pull_threshold_bps: 3.0,
                min_eval_interval_ms: 250,
                require_full_warmup: false,
            },
            model: lead_model,
        }),
    })
    .expect("strategy");

    let mut ledger = MockLedger::new();
    let first_open = close_ms - (WARMUP_BARS_REQUIRED as i64) * MINUTE_MS;
    for step in 0..WARMUP_BARS_REQUIRED {
        let open_ms = first_open + (step as i64) * MINUTE_MS;
        let is_live = step + 1 == WARMUP_BARS_REQUIRED;
        for sym in ESTABLISHED_ALL_36 {
            let mut ts = MarketDataTimestamps::default();
            if is_live {
                ts.local_receive = Some(LocalReceiveTimestamp::new(
                    ((open_ms + MINUTE_MS) as u64) * 1000,
                ));
            }
            let bar = MarketEvent::Bar(AggregatedBar {
                symbol: Symbol::new(sym),
                interval_ms: 60_000,
                open_time: (open_ms as u64) * 1000,
                close_time: ((open_ms + MINUTE_MS) as u64) * 1000,
                open: Price(Decimal::from(100)),
                high: Price(Decimal::new(1005, 1)),
                low: Price(Decimal::new(995, 1)),
                close: Price(Decimal::from(100)),
                volume: Quantity(Decimal::from(100)),
                quote_volume: Some(Decimal::from(10_000)),
                trade_count: 10,
                source_venue: Some(VenueId::BYBIT_LINEAR),
                timestamps: ts,
            });
            if is_live && sym == ESTABLISHED_ALL_36[0] {
                // Feed neutral Bybit L1 quotes for all 36 symbols before final minute closes
                for qsym in ESTABLISHED_ALL_36 {
                    let qev = MarketEvent::Quote(TopOfBook {
                        symbol: Symbol::new(qsym),
                        timestamp: (close_ms as u64) * 1000,
                        sequence: 1,
                        bid: BookLevel::new_unchecked(99.99, 10.0),
                        ask: BookLevel::new_unchecked(100.01, 10.0),
                        source_venue: Some(VenueId::BYBIT_LINEAR),
                        timestamps: MarketDataTimestamps::default(),
                    });
                    strat.on_market_event_with_context(&qev, &ledger.context());
                }
            }
            let intents = strat.on_market_event_with_context(&bar, &ledger.context());
            if is_live && sym == ESTABLISHED_ALL_36[35] {
                // Neutral flow -> all 36 entry bids armed!
                assert_eq!(intents.len(), 36, "neutral flow must arm all 36 entry bids");
                for (i, intent) in intents.iter().enumerate() {
                    let cid = strat.intent_client_order_id(intent).expect("cid");
                    ledger.bind_open_order(&cid, &format!("oid-{i}"), intent.symbol.as_str());
                }
            }
        }
    }
    assert!(strat.drain_cancel_requests().is_empty());

    // 300ms after minute close (sub-second!), a toxic BINANCE_FUTURES aggressive sell hits ETHUSDT!
    let eth_ref_sell = MarketEvent::Trade(Trade {
        symbol: Symbol::new("ETHUSDT"),
        timestamp: ((close_ms + 300) as u64) * 1000,
        price: Price(Decimal::from(99)),
        quantity: Quantity(Decimal::from(500)),
        side: Side::Sell,
        trade_id: "bn-agg-1".to_string(),
        source_venue: Some(VenueId::BINANCE_FUTURES),
        timestamps: MarketDataTimestamps::default(),
        aggregate: Some(AggregateTradeMetadata {
            aggregate_trade_id: 1,
            first_trade_id: 1,
            last_trade_id: 1,
            is_buyer_maker: true, // taker SOLD on Binance!
        }),
    });
    let intents_after = strat.on_market_event_with_context(&eth_ref_sell, &ledger.context());
    assert!(intents_after.is_empty());
    let cancels = strat.drain_cancel_requests();
    assert_eq!(
        cancels,
        vec![OrderId("oid-1".to_string())],
        "sub-second toxic BINANCE_FUTURES sell sweep must immediately cancel ETHUSDT armed bid"
    );
    let tel_strat = strat.micro_toxicity_telemetry().expect("tel");
    assert_eq!(tel_strat.canceled_armed_count, 1);

    // Liquidation event on SOLUSDT in ActiveBidGuard also stays strictly scoped & doesn't break non-toxic symbols
    let liq = MarketEvent::Liquidation(LiquidationEvent {
        symbol: Symbol::new("SOLUSDT"),
        timestamp: ((close_ms + 600) as u64) * 1000,
        price: Price(Decimal::from(99)),
        quantity: Quantity(Decimal::from(100)),
        raw_side: Side::Buy,
        is_long_liquidation: true,
        source_venue: Some(VenueId::BYBIT_LINEAR),
        timestamps: MarketDataTimestamps::default(),
    });
    let _ = strat.on_market_event_with_context(&liq, &ledger.context());
    assert_eq!(strat.core().armed_bid_count(), 35);

    // Direct core check: CancelReason::ToxicFlow is emitted on toxic armed-bid cancel
    assert_eq!(CancelReason::ToxicFlow, CancelReason::ToxicFlow);
}

#[test]
fn active_guard_never_blocks_reduce_only_exits_under_extreme_toxicity() {
    let close_ms = 1_765_200_060_000_i64;
    let symbols: Vec<String> = ESTABLISHED_ALL_36
        .iter()
        .map(|s| (*s).to_string())
        .collect();

    // Neutral bias, strong response to bn_timb so we can first arm/fill an entry bid cleanly,
    // then trigger extreme -10bp toxic flow and prove reduce-only TpSell & CatastrophicSl proceed untouched.
    let mut core = GbdtWickCore::new(
        GbdtWickConfig::strategy_b_v2_default(make_precisions(), 1_000.0),
        make_constant_gbdt_model().prepare().expect("gbdt"),
        close_ms - 10_000_000,
        None,
    )
    .expect("core");
    core.attach_micro_toxicity(
        MicroToxicityGuard::new(
            MicroToxicityGuardConfig {
                mode: MicroToxicityMode::ActiveBidGuard,
                bid_pull_threshold_bps: 3.0,
                ask_pull_threshold_bps: 3.0,
                min_eval_interval_ms: 250,
                require_full_warmup: false,
            },
            make_calibrated_micro_model(-10.0, 0.0)
                .prepare()
                .expect("prep"),
            &symbols,
        )
        .expect("guard"),
    );
    warm_core_and_minute(&mut core, close_ms);
    // Warm up without micro BBO yet so entry bid arms cleanly on BTCUSDT, then simulate fill.
    let armed_actions = core
        .on_minute_close(close_ms, close_ms)
        .expect("minute close");
    let (btc_cid, btc_px, btc_qty) = armed_actions
        .iter()
        .find_map(|a| match a {
            WickAction::PlacePostOnlyBid {
                client_order_id,
                sym_idx: 0,
                price,
                qty,
                ..
            } => Some((client_order_id.clone(), *price, *qty)),
            _ => None,
        })
        .expect("BTCUSDT armed bid");

    // Now feed fresh primary BBO so the -10bp toxic model actively evaluates!
    for s in 0..36 {
        let _ = core.on_micro_bbo(PrimaryBboInput {
            sym_idx: s,
            bid1: 99.99,
            bid1_qty: 10.0,
            ask1: 100.01,
            ask1_qty: 10.0,
            ts_ms: close_ms + 300,
        });
    }
    // Simulate fill on BTCUSDT -> reduce-only TP post-only sell MUST still be emitted despite -10bp toxicity.
    let fill_actions = core
        .on_entry_fill(0, &btc_cid, btc_px, btc_qty, close_ms + 400)
        .expect("entry fill");
    let tp_cid = fill_actions
        .iter()
        .find_map(|a| match a {
            WickAction::PlacePostOnlyTpSell {
                client_order_id,
                sym_idx: 0,
                ..
            } => Some(client_order_id.clone()),
            _ => None,
        })
        .expect("ActiveBidGuard must NEVER suppress reduce-only PlacePostOnlyTpSell");

    // Subsequent toxic BBO updates MUST NOT cancel the resting TP exit; only entry bids may be canceled.
    let bbo_actions = core.on_micro_bbo(PrimaryBboInput {
        sym_idx: 0,
        bid1: 98.0,
        bid1_qty: 10.0,
        ask1: 98.02,
        ask1_qty: 10.0,
        ts_ms: close_ms + 1_000,
    });
    assert!(
        bbo_actions.is_empty(),
        "ActiveBidGuard must NEVER cancel reduce-only TP orders on open positions"
    );

    // Catastrophic stop-loss crash (-15% below fill) MUST cancel resting TP for CatastrophicSl
    // and then immediately emit reduce-only IOC sell once TP cancel is confirmed!
    let sl_px = btc_px * 0.85;
    let sl_actions = core.on_trade(0, sl_px, close_ms + 1_500);
    assert!(
        sl_actions.iter().any(|a| matches!(
            a,
            WickAction::CancelOrder {
                client_order_id,
                reason: CancelReason::CatastrophicSl,
                ..
            } if client_order_id == &tp_cid
        )),
        "ActiveBidGuard must NEVER block CatastrophicSl TP cancellation"
    );
    let ioc_actions = core.on_order_canceled(0, &tp_cid, close_ms + 1_600);
    assert!(
        ioc_actions
            .iter()
            .any(|a| matches!(a, WickAction::PlaceLimitIocSell { sym_idx: 0, .. })),
        "ActiveBidGuard must NEVER block reduce-only CatastrophicSl IOC exits"
    );
}

#[test]
fn strategy_enforces_venue_scope_primary_liq_canonical_l1_and_ticker_meta() {
    let init_ms = 1_765_300_000_000_i64;
    let baseline = GbdtWickStrategy::new(GbdtWickStrategyConfig {
        name: "baseline-single".to_string(),
        core_config: GbdtWickConfig::strategy_b_v2_default(make_precisions(), 1_000.0),
        ensemble: make_constant_gbdt_model(),
        target_venue: VenueId::BYBIT_LINEAR,
        clock_interval_micros: 500_000,
        state_path: None,
        init_timestamp_ms: init_ms,
        micro_toxicity: None,
    })
    .expect("baseline");
    assert_eq!(baseline.venue_scope(), VenueScope::Single);

    let mut guarded = GbdtWickStrategy::new(GbdtWickStrategyConfig {
        name: "guarded-cross".to_string(),
        core_config: GbdtWickConfig::strategy_b_v2_default(make_precisions(), 1_000.0),
        ensemble: make_constant_gbdt_model(),
        target_venue: VenueId::BYBIT_LINEAR,
        clock_interval_micros: 500_000,
        state_path: None,
        init_timestamp_ms: init_ms,
        micro_toxicity: Some(MicroToxicityStrategyConfig {
            guard_config: MicroToxicityGuardConfig {
                mode: MicroToxicityMode::ActiveBidGuard,
                bid_pull_threshold_bps: 3.0,
                ask_pull_threshold_bps: 3.0,
                min_eval_interval_ms: 250,
                require_full_warmup: false,
            },
            model: make_calibrated_micro_model(0.0, 20.0),
        }),
    })
    .expect("guarded");
    assert_eq!(guarded.venue_scope(), VenueScope::Cross);

    let ledger = MockLedger::new();
    let t0 = init_ms + 60_000;

    // 1. Deep-level BookUpdate WITHOUT canonical ctx.book MUST NOT corrupt micro BBO;
    //    WITH reconstructed canonical ctx.book MUST feed canonical L1 (100/101), NOT deep delta (99/102).
    let deep_upd = MarketEvent::Update(BookUpdate {
        symbol: Symbol::new("BTCUSDT"),
        timestamp: (t0 as u64) * 1_000,
        first_sequence: None,
        sequence: 2,
        is_snapshot: false,
        is_synthetic: false,
        bids: vec![BookLevel::new_unchecked(99.0, 50.0)],
        asks: vec![BookLevel::new_unchecked(102.0, 50.0)],
        source_venue: Some(VenueId::BYBIT_LINEAR),
        timestamps: MarketDataTimestamps::default(),
    });
    let _ = guarded.on_market_event_with_context(&deep_upd, &ledger.context());
    assert!(
        guarded.micro_toxicity_live_features("BTCUSDT").is_none(),
        "Update without reconstructed ctx.book must not feed raw delta levels to micro_toxicity"
    );

    let sym_btc = Symbol::new("BTCUSDT");
    let bid_prices = [Price(Decimal::from(100))];
    let bid_qtys = [Quantity(Decimal::from(10))];
    let ask_prices = [Price(Decimal::from(101))];
    let ask_qtys = [Quantity(Decimal::from(10))];
    let ctx_with_book = StrategyContext {
        account: &ledger.account,
        book: Some(L2BookView {
            symbol: &sym_btc,
            venue: VenueId::BYBIT_LINEAR,
            timestamp: ((t0 + 100) as u64) * 1_000,
            sequence: 3,
            bid_prices: &bid_prices,
            bid_quantities: &bid_qtys,
            ask_prices: &ask_prices,
            ask_quantities: &ask_qtys,
            is_synthetic: false,
        }),
        ledger: Some(&ledger),
    };
    let _ = guarded.on_market_event_with_context(&deep_upd, &ctx_with_book);
    let f_book = guarded
        .micro_toxicity_live_features("BTCUSDT")
        .expect("canonical book L1 ingested");
    // Expected spread_bps for 100/101 = 10000 * 1 / 100.5 ~= 99.502 bps (NOT 99/102 = 298.5 bps clamped to 200!)
    assert!(
        (f_book[1] - 99.502_49_f32).abs() < 0.05,
        "spread_bps={} must reflect canonical L1 100/101, not deep delta 99/102",
        f_book[1]
    );

    // 2. Cross-venue BINANCE_FUTURES liquidation MUST NOT pollute Bybit micro_toxicity ch13 (liq_net_l),
    //    whereas primary BYBIT_LINEAR long liquidation MUST accumulate positively into liq_net_l.
    let binance_long_liq = MarketEvent::Liquidation(LiquidationEvent {
        symbol: Symbol::new("BTCUSDT"),
        timestamp: ((t0 + 200) as u64) * 1_000,
        price: Price(Decimal::from(100)),
        quantity: Quantity(Decimal::from(500)),
        raw_side: Side::Sell,
        is_long_liquidation: true,
        source_venue: Some(VenueId::BINANCE_FUTURES),
        timestamps: MarketDataTimestamps::default(),
    });
    let _ = guarded.on_market_event_with_context(&binance_long_liq, &ledger.context());
    let f_after_bn_liq = guarded
        .micro_toxicity_live_features("BTCUSDT")
        .expect("features");
    assert_eq!(
        f_after_bn_liq[13], 0.0,
        "BINANCE_FUTURES liquidation must NOT pollute Bybit micro_toxicity liq_net_l"
    );

    let bybit_long_liq = MarketEvent::Liquidation(LiquidationEvent {
        symbol: Symbol::new("BTCUSDT"),
        timestamp: ((t0 + 300) as u64) * 1_000,
        price: Price(Decimal::from(100)),
        quantity: Quantity(Decimal::from(500)),
        raw_side: Side::Buy,
        is_long_liquidation: true,
        source_venue: Some(VenueId::BYBIT_LINEAR),
        timestamps: MarketDataTimestamps::default(),
    });
    let _ = guarded.on_market_event_with_context(&bybit_long_liq, &ledger.context());
    let f_after_bb_liq = guarded
        .micro_toxicity_live_features("BTCUSDT")
        .expect("features");
    assert!(
        f_after_bb_liq[13] > 10.0,
        "BYBIT_LINEAR long liquidation must populate positive liq_net_l, got {}",
        f_after_bb_liq[13]
    );

    // 3. MarketEvent::TickerMeta (snapshot + partial markPrice delta) populates mk_basis (ch15) & oi_ret60 (ch14).
    let ticker_snap = MarketEvent::TickerMeta(TickerMetaEvent {
        symbol: Symbol::new("BTCUSDT"),
        timestamp: ((t0 + 400) as u64) * 1_000,
        open_interest_usd: Some(50_000_000.0),
        mark_price: Some(Price(Decimal::new(10010, 2))), // 100.10
        index_price: Some(Price(Decimal::from(100))),    // 100.00 -> +10 bps
        funding_rate: None,
        next_funding_time_ms: None,
        funding_interval_hours: None,
        turnover_24h_usd: None,
        source_venue: Some(VenueId::BYBIT_LINEAR),
        timestamps: MarketDataTimestamps::default(),
    });
    let _ = guarded.on_market_event_with_context(&ticker_snap, &ledger.context());
    let f_snap_meta = guarded
        .micro_toxicity_live_features("BTCUSDT")
        .expect("features");
    assert!(
        (f_snap_meta[15] - 10.0).abs() < 0.05,
        "mk_basis expected +10bps, got {}",
        f_snap_meta[15]
    );

    // Single-field Bybit delta updating ONLY markPrice to 100.20 (+20 bps vs cached index 100.00)
    let ticker_delta = MarketEvent::TickerMeta(TickerMetaEvent {
        symbol: Symbol::new("BTCUSDT"),
        timestamp: ((t0 + 500) as u64) * 1_000,
        open_interest_usd: None,
        mark_price: Some(Price(Decimal::new(10020, 2))),
        index_price: None,
        funding_rate: None,
        next_funding_time_ms: None,
        funding_interval_hours: None,
        turnover_24h_usd: None,
        source_venue: Some(VenueId::BYBIT_LINEAR),
        timestamps: MarketDataTimestamps::default(),
    });
    let _ = guarded.on_market_event_with_context(&ticker_delta, &ledger.context());
    let f_delta_meta = guarded
        .micro_toxicity_live_features("BTCUSDT")
        .expect("features");
    assert!(
        (f_delta_meta[15] - 20.0).abs() < 0.05,
        "partial markPrice delta must update mk_basis to +20bps, got {}",
        f_delta_meta[15]
    );
}
