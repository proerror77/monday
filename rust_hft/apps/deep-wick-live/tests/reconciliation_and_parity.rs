use async_trait::async_trait;
use chrono::{TimeZone, Utc};
use hft_deep_wick_live::bybit_v5::{
    ExchangeOpenOrder, ExchangePosition, IocExitOrderRequest, OrderStatusSnapshot,
    PostOnlyOrderRequest, PrivateExecutionApi, PublicMarketApi, ENTRY_LINK_PREFIX,
};
use hft_deep_wick_live::envelope::{
    compute_envelope_hmac, sign_envelope, verify_envelope, LiveSmallEnvelope, SignEnvelopeRequest,
    VerifyEnvelopeParams,
};
use hft_deep_wick_live::runner::{
    run_flatten, run_preflight, DeepWickRunner, FlattenRequest, PreflightRequest, RunnerConfig,
    PRE_EXPIRY_ENTRY_STOP_SECONDS, PRE_EXPIRY_FLATTEN_SECONDS,
};
use hft_deep_wick_live::spec::{
    spec_for_profile, spec_sha256, ExecutionMode, StrategyProfile, CANONICAL_UNIVERSE_36,
};
use hft_deep_wick_live::storage::{atomic_write_json, safe_read_text};
use hft_deep_wick_live::strategy::{
    account_exit_order_fill_on_pos, ArmedEntryOrder, Bar1m, DeepWickEngine, EntryEvalOptions,
    ExitFillAccountParams, InstrumentMeta, OpenPosition, RuntimeState,
};
use hft_deep_wick_live::{Clock, DeepWickError, DwResult};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::tempdir;

struct FixedClock(AtomicI64);

impl FixedClock {
    fn new(ms: i64) -> Self {
        Self(AtomicI64::new(ms))
    }

    fn set(&self, ms: i64) {
        self.0.store(ms, Ordering::SeqCst);
    }
}

impl Clock for FixedClock {
    fn now_ms(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }
}

struct MockPublicApi {
    insts: BTreeMap<String, InstrumentMeta>,
    tickers: Mutex<BTreeMap<String, (f64, f64, f64)>>,
    bars: Mutex<BTreeMap<String, Vec<Bar1m>>>,
    fail_public: AtomicBool,
    fail_kline_symbols: Mutex<BTreeSet<String>>,
}

impl MockPublicApi {
    fn new_healthy(base_ts: i64) -> Self {
        let mut insts = BTreeMap::new();
        let mut tickers = BTreeMap::new();
        let mut bars = BTreeMap::new();
        let mut all = vec!["BTCUSDT".to_string()];
        for s in CANONICAL_UNIVERSE_36 {
            all.push(s.to_string());
        }
        for sym in all {
            let px = if sym == "BTCUSDT" { 90_000.0 } else { 100.0 };
            insts.insert(
                sym.clone(),
                InstrumentMeta {
                    symbol: sym.clone(),
                    tick_size: 0.01,
                    qty_step: 0.01,
                    min_order_qty: 0.01,
                    min_notional_usd: 5.0,
                },
            );
            tickers.insert(sym.clone(), (px - 0.05, px + 0.05, px));
            let mut series = Vec::new();
            for i in 0..70_i64 {
                series.push(Bar1m {
                    ts_ms: base_ts + i * 60_000,
                    open: px,
                    high: px * 1.001,
                    low: px * 0.999,
                    close: px,
                    ..Default::default()
                });
            }
            bars.insert(sym, series);
        }
        Self {
            insts,
            tickers: Mutex::new(tickers),
            bars: Mutex::new(bars),
            fail_public: AtomicBool::new(false),
            fail_kline_symbols: Mutex::new(BTreeSet::new()),
        }
    }
}

#[async_trait]
impl PublicMarketApi for MockPublicApi {
    async fn fetch_instruments_info(
        &self,
        symbols: &[String],
    ) -> DwResult<BTreeMap<String, InstrumentMeta>> {
        if self.fail_public.load(Ordering::SeqCst) {
            return Err(DeepWickError::Transport(
                "simulated public REST outage".to_string(),
            ));
        }
        Ok(symbols
            .iter()
            .filter_map(|s| self.insts.get(s).map(|m| (s.clone(), m.clone())))
            .collect())
    }

    async fn fetch_tickers(
        &self,
        symbols: &[String],
    ) -> DwResult<BTreeMap<String, (f64, f64, f64)>> {
        if self.fail_public.load(Ordering::SeqCst) {
            return Err(DeepWickError::Transport(
                "simulated public REST outage".to_string(),
            ));
        }
        let guard = self.tickers.lock().unwrap();
        Ok(symbols
            .iter()
            .filter_map(|s| guard.get(s).map(|t| (s.clone(), *t)))
            .collect())
    }

    async fn fetch_closed_1m_klines(
        &self,
        symbol: &str,
        now_ms: i64,
        _limit: usize,
    ) -> DwResult<Vec<Bar1m>> {
        if self.fail_public.load(Ordering::SeqCst)
            || self.fail_kline_symbols.lock().unwrap().contains(symbol)
        {
            return Err(DeepWickError::Transport(format!(
                "simulated public REST outage for {symbol}"
            )));
        }
        let guard = self.bars.lock().unwrap();
        Ok(guard
            .get(symbol)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|b| b.ts_ms + 60_000 <= now_ms)
            .collect())
    }
}

struct MockPrivateState {
    equity: f64,
    avail: f64,
    positions: BTreeMap<String, ExchangePosition>,
    open_orders: Vec<ExchangeOpenOrder>,
    order_statuses: BTreeMap<String, OrderStatusSnapshot>,
    link_statuses: BTreeMap<String, OrderStatusSnapshot>,
    fail_wallet: bool,
    fail_post_only_create: bool,
    ioc_fills: Vec<(String, String, f64, f64)>,
    post_only_placed: Vec<(String, String, f64, f64, bool)>,
    cancelled_all_calls: usize,
    cancelled_entry_only_calls: usize,
    fill_on_cancel_symbol: Option<(String, ExchangePosition)>,
    next_oid: usize,
}

impl Default for MockPrivateState {
    fn default() -> Self {
        Self {
            equity: 99.41,
            avail: 99.03,
            positions: BTreeMap::new(),
            open_orders: Vec::new(),
            order_statuses: BTreeMap::new(),
            link_statuses: BTreeMap::new(),
            fail_wallet: false,
            fail_post_only_create: false,
            ioc_fills: Vec::new(),
            post_only_placed: Vec::new(),
            cancelled_all_calls: 0,
            cancelled_entry_only_calls: 0,
            fill_on_cancel_symbol: None,
            next_oid: 1,
        }
    }
}

struct MockPrivateApi {
    state: Mutex<MockPrivateState>,
    verify_calls: AtomicUsize,
}

impl MockPrivateApi {
    fn new(st: MockPrivateState) -> Self {
        Self {
            state: Mutex::new(st),
            verify_calls: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl PrivateExecutionApi for MockPrivateApi {
    async fn verify_account_and_envelope(
        &self,
        _allow_nav_above_cap: bool,
    ) -> DwResult<(String, f64, f64)> {
        self.verify_calls.fetch_add(1, Ordering::SeqCst);
        let st = self.state.lock().unwrap();
        Ok(("226708813".to_string(), st.equity, st.avail))
    }

    async fn fetch_wallet_equity(&self) -> DwResult<(f64, f64)> {
        let st = self.state.lock().unwrap();
        if st.fail_wallet {
            return Err(DeepWickError::Transport(
                "simulated wallet outage".to_string(),
            ));
        }
        Ok((st.equity, st.avail))
    }

    async fn fetch_open_positions(&self) -> DwResult<BTreeMap<String, ExchangePosition>> {
        Ok(self.state.lock().unwrap().positions.clone())
    }

    async fn fetch_open_orders(&self, symbol: Option<&str>) -> DwResult<Vec<ExchangeOpenOrder>> {
        let st = self.state.lock().unwrap();
        Ok(st
            .open_orders
            .iter()
            .filter(|o| symbol.is_none_or(|s| o.symbol == s))
            .cloned()
            .collect())
    }

    async fn fetch_order_status(
        &self,
        _symbol: &str,
        order_id: &str,
    ) -> DwResult<OrderStatusSnapshot> {
        let st = self.state.lock().unwrap();
        if let Some(snap) = st.order_statuses.get(order_id) {
            return Ok(snap.clone());
        }
        Ok(OrderStatusSnapshot {
            order_id: order_id.to_string(),
            status: "Cancelled".to_string(),
            exec_qty: 0.0,
            avg_price: 0.0,
        })
    }

    async fn fetch_order_status_by_link_id(
        &self,
        _symbol: &str,
        order_link_id: &str,
    ) -> DwResult<OrderStatusSnapshot> {
        let st = self.state.lock().unwrap();
        if let Some(snap) = st.link_statuses.get(order_link_id) {
            return Ok(snap.clone());
        }
        Ok(OrderStatusSnapshot {
            order_id: String::new(),
            status: "NotFound".to_string(),
            exec_qty: 0.0,
            avg_price: 0.0,
        })
    }

    async fn cancel_order(&self, _symbol: &str, order_id: &str) -> DwResult<bool> {
        let mut st = self.state.lock().unwrap();
        let before = st.open_orders.len();
        st.open_orders.retain(|o| o.order_id != order_id);
        let removed = st.open_orders.len() < before;
        if removed {
            if let Some(snap) = st.order_statuses.get_mut(order_id) {
                if snap.status == "New" {
                    snap.status = "Cancelled".to_string();
                }
            }
        }
        if let Some((sym, pos)) = st.fill_on_cancel_symbol.take() {
            st.positions.insert(sym, pos);
        }
        Ok(removed)
    }

    async fn cancel_all_open_orders(&self, entry_only: bool) -> DwResult<usize> {
        let mut st = self.state.lock().unwrap();
        let before = st.open_orders.len();
        if entry_only {
            st.cancelled_entry_only_calls += 1;
            st.open_orders
                .retain(|o| o.reduce_only && !o.order_link_id.starts_with(ENTRY_LINK_PREFIX));
        } else {
            st.cancelled_all_calls += 1;
            st.open_orders.clear();
        }
        if let Some((sym, pos)) = st.fill_on_cancel_symbol.take() {
            st.positions.insert(sym, pos);
        }
        Ok(before - st.open_orders.len())
    }

    async fn place_post_only_limit(
        &self,
        req: &PostOnlyOrderRequest<'_>,
    ) -> DwResult<(String, String)> {
        let mut st = self.state.lock().unwrap();
        if st.fail_post_only_create {
            return Err(DeepWickError::Transport(
                "simulated create timeout".to_string(),
            ));
        }
        let oid = format!("oid-{}", st.next_oid);
        st.next_oid += 1;
        st.post_only_placed.push((
            req.symbol.to_string(),
            req.side.to_string(),
            req.qty,
            req.price,
            req.reduce_only,
        ));
        st.open_orders.push(ExchangeOpenOrder {
            symbol: req.symbol.to_string(),
            order_id: oid.clone(),
            order_link_id: req.order_link_id.to_string(),
            side: req.side.to_string(),
            reduce_only: req.reduce_only,
            qty: req.qty,
            leaves_qty: req.qty,
        });
        st.order_statuses.insert(
            oid.clone(),
            OrderStatusSnapshot {
                order_id: oid.clone(),
                status: "New".to_string(),
                exec_qty: 0.0,
                avg_price: 0.0,
            },
        );
        Ok((oid, "New".to_string()))
    }

    async fn place_ioc_reduce_only(
        &self,
        req: &IocExitOrderRequest<'_>,
    ) -> DwResult<OrderStatusSnapshot> {
        let mut st = self.state.lock().unwrap();
        let oid = format!("ioc-{}", st.next_oid);
        st.next_oid += 1;
        let fill_px = if req.side == "Sell" {
            req.bid1
        } else {
            req.ask1
        };
        st.ioc_fills.push((
            req.symbol.to_string(),
            req.side.to_string(),
            req.qty,
            fill_px,
        ));
        if let Some(pos) = st.positions.get_mut(req.symbol) {
            if req.side == "Sell" {
                pos.signed_qty = (pos.signed_qty - req.qty).max(0.0);
            } else {
                pos.signed_qty = (pos.signed_qty + req.qty).min(0.0);
            }
            if pos.signed_qty.abs() <= 1e-9 {
                st.positions.remove(req.symbol);
            }
        }
        let snap = OrderStatusSnapshot {
            order_id: oid.clone(),
            status: "Filled".to_string(),
            exec_qty: req.qty,
            avg_price: fill_px,
        };
        st.order_statuses.insert(oid, snap.clone());
        Ok(snap)
    }
}

fn signed_test_envelope(
    profile: StrategyProfile,
    now_ms: i64,
    valid_days: i64,
) -> LiveSmallEnvelope {
    let spec = spec_for_profile(profile);
    let now = chrono::DateTime::from_timestamp_millis(now_ms).unwrap();
    sign_envelope(&SignEnvelopeRequest {
        account_id: "226708813".to_string(),
        profile,
        max_nav_usd: 500.0,
        max_order_usd: spec.max_order_usd_cap,
        max_concurrent: spec.max_concurrent,
        daily_new_entry_halt_usd: spec.daily_new_entry_halt_usd,
        max_slippage_bps: spec.max_slippage_bps,
        valid_days,
        hmac_secret: "test-hmac-secret-123456".to_string(),
        now_utc: now,
        envelope_id: None,
    })
    .unwrap()
}

#[test]
fn cross_language_python_hmac_and_state_json_parity() {
    let py_json = r#"{"account_id":"226708813","daily_new_entry_halt_usd":10.0,"envelope_id":"env-parity-3xlev-fixed","expires_at_utc":"2027-01-19T12:00:00+00:00","hmac_sha256":"575f88dbfff4a86998048928928afff284e49fa0f21d3bb031560fb13528413c","issued_at_utc":"2026-12-20T12:00:00+00:00","max_concurrent":2,"max_nav_usd":500.0,"max_order_usd":165.0,"max_slippage_bps":35.0,"mode":"live_small","profile":"deep_wick_180_3x_lev","spec_sha256":"aa13345efec0dbfa03f6fb4ded2f6f74ac6b66c0ecb38e7c306ce4aa0084fd4b","spec_version":"monday.deep_wick_live.v1","venue":"bybit"}"#;
    let parsed: LiveSmallEnvelope = serde_json::from_str(py_json).unwrap();
    let now = Utc.with_ymd_and_hms(2026, 12, 20, 12, 0, 0).unwrap();
    assert_eq!(
        compute_envelope_hmac(&parsed, "parity-test-hmac-secret-999").unwrap(),
        "575f88dbfff4a86998048928928afff284e49fa0f21d3bb031560fb13528413c"
    );
    verify_envelope(
        &parsed,
        &VerifyEnvelopeParams {
            expected_profile: StrategyProfile::DeepWick1803xLev,
            hmac_secret: "parity-test-hmac-secret-999",
            now_utc: now,
            authenticated_account_id: Some("226708813"),
            nav_usd: Some(99.41),
            allow_nav_above_cap_for_reduce_only: false,
            spec: None,
        },
    )
    .unwrap();

    // Rust sign_envelope reproduces the exact Python HMAC bytes for identical inputs
    let rust_signed = sign_envelope(&SignEnvelopeRequest {
        account_id: "226708813".to_string(),
        profile: StrategyProfile::DeepWick1803xLev,
        max_nav_usd: 500.0,
        max_order_usd: 165.0,
        max_concurrent: 2,
        daily_new_entry_halt_usd: 10.0,
        max_slippage_bps: 35.0,
        valid_days: 30,
        hmac_secret: "parity-test-hmac-secret-999".to_string(),
        now_utc: now,
        envelope_id: Some("env-parity-3xlev-fixed".to_string()),
    })
    .unwrap();
    assert_eq!(
        rust_signed.hmac_sha256,
        "575f88dbfff4a86998048928928afff284e49fa0f21d3bb031560fb13528413c"
    );

    // Python state.json payload deserializes losslessly
    let py_state_json = json!({
        "profile": "deep_wick_180_3x_lev",
        "mode": "live_small",
        "day_utc": "2026-12-20",
        "day_start_equity_usd": 99.4077,
        "equity_usd": 99.4077,
        "available_balance_usd": 99.0314,
        "peak_equity_usd": 99.4132,
        "shadow_cash_balance_usd": 0.0,
        "day_new_entry_halted": false,
        "day_halt_reason": null,
        "emergency_paused": false,
        "emergency_pause_reason": null,
        "cb_blocked_until_ms": 0,
        "cb_last_reason": null,
        "armed_entries": {},
        "open_positions": {},
        "symbol_cooldown_until_ms": {},
        "total_trades": 7,
        "win_trades": 5,
        "tp_hits": 4,
        "sl_hits": 0,
        "ttl_hits": 3,
        "cumulative_volume_usd": 632.5,
        "cumulative_realized_pnl_usd": 2.8579,
        "started_at_utc": "2026-12-20T12:07:32Z",
        "last_reconcile_ms": 1766232463000_i64,
        "ws_last_msg_ms": 1766232463000_i64,
    });
    let st: RuntimeState = serde_json::from_value(py_state_json).unwrap();
    assert_eq!(st.total_trades, 7);
    assert_eq!(st.win_trades, 5);
    assert_eq!(st.profile, "deep_wick_180_3x_lev");
}

#[test]
fn daily_halt_emergency_kill_switch_and_utc_day_rollover() {
    let spec = spec_for_profile(StrategyProfile::DeepWick1803xLev);
    let state = RuntimeState::new(
        spec.profile,
        "live_small",
        "2026-12-20".to_string(),
        "2026-12-20T00:00:00Z".to_string(),
    );
    let mut engine = DeepWickEngine::new(spec, state, BTreeMap::new(), 90);
    let day1 = Utc
        .with_ymd_and_hms(2026, 12, 20, 10, 0, 0)
        .unwrap()
        .timestamp_millis();
    let day2 = Utc
        .with_ymd_and_hms(2026, 12, 21, 0, 5, 0)
        .unwrap()
        .timestamp_millis();

    assert_eq!(
        engine.check_day_rollover_and_equity_halts(100.0, 99.0, day1, Some(10.0)),
        (false, false)
    );
    // -$10 daily halt stops new entries without emergency pause
    assert_eq!(
        engine.check_day_rollover_and_equity_halts(89.5, 89.0, day1 + 60_000, Some(10.0)),
        (true, false)
    );
    // UTC day rollover resets day_new_entry_halted
    assert_eq!(
        engine.check_day_rollover_and_equity_halts(89.5, 89.0, day2, Some(10.0)),
        (false, false)
    );
    // -$20 emergency loss latches emergency_paused permanently across days
    assert_eq!(
        engine.check_day_rollover_and_equity_halts(69.0, 68.0, day2 + 60_000, Some(10.0)),
        (true, true)
    );
    let day3 = day2 + 86_400_000;
    let (_dh, emg) = engine.check_day_rollover_and_equity_halts(69.0, 68.0, day3, Some(10.0));
    assert!(emg);
}

#[test]
fn systemic_cb_trips_on_btc_crash_and_latches_cooldown() {
    let spec = spec_for_profile(StrategyProfile::DeepWick1803xLev);
    let state = RuntimeState::new(
        spec.profile,
        "live_small",
        "2026-12-20".to_string(),
        "2026-12-20T00:00:00Z".to_string(),
    );
    let mut engine = DeepWickEngine::new(spec, state, BTreeMap::new(), 90);
    let base_ts = Utc
        .with_ymd_and_hms(2026, 12, 20, 8, 0, 0)
        .unwrap()
        .timestamp_millis();
    for i in 0..70_i64 {
        let ts = base_ts + i * 60_000;
        let btc_px = if i == 69 { 88_200.0 } else { 90_000.0 }; // -200bp in 15m
        engine.append_closed_bar(
            "BTCUSDT",
            Bar1m {
                ts_ms: ts,
                open: btc_px,
                high: btc_px,
                low: btc_px,
                close: btc_px,
                ..Default::default()
            },
        );
        for sym in spec.universe {
            engine.append_closed_bar(
                sym,
                Bar1m {
                    ts_ms: ts,
                    open: 100.0,
                    high: 100.1,
                    low: 99.9,
                    close: 100.0,
                    ..Default::default()
                },
            );
        }
    }
    let now_ms = base_ts + 70 * 60_000 + 5_000;
    let cb = engine.evaluate_systemic_cb(now_ms);
    assert!(cb.active);
    assert!(cb.reason.unwrap().contains("btc_r15m="));
    assert!(engine.state.cb_blocked_until_ms >= now_ms + 3_500_000);
}

#[tokio::test]
async fn startup_warmup_cancels_crash_entries_before_public_rest_outage() {
    let dir = tempdir().unwrap();
    let base_ts = Utc
        .with_ymd_and_hms(2026, 12, 20, 8, 0, 0)
        .unwrap()
        .timestamp_millis();
    let now_ms = base_ts + 70 * 60_000 + 5_000;
    let clock = Arc::new(FixedClock::new(now_ms));

    let pub_cli = Arc::new(MockPublicApi::new_healthy(base_ts));
    pub_cli.fail_public.store(true, Ordering::SeqCst);

    let mut pst = MockPrivateState::default();
    pst.open_orders.push(ExchangeOpenOrder {
        symbol: "SOLUSDT".to_string(),
        order_id: "stale-ent-1".to_string(),
        order_link_id: "dw-ent-stale1".to_string(),
        side: "Buy".to_string(),
        reduce_only: false,
        qty: 1.0,
        leaves_qty: 1.0,
    });
    let priv_cli = Arc::new(MockPrivateApi::new(pst));
    let env = signed_test_envelope(StrategyProfile::DeepWick1803xLev, now_ms, 30);

    let runner = DeepWickRunner::new(RunnerConfig {
        profile: StrategyProfile::DeepWick1803xLev,
        mode: ExecutionMode::LiveSmall,
        state_dir: dir.path().to_path_buf(),
        model_path: None,
        public_client: pub_cli,
        private_client: Some(priv_cli.clone()),
        envelope: Some(env),
        ws_url: "ws://127.0.0.1:9999/ws".to_string(),
        ws_allowed_hosts: vec!["127.0.0.1".to_string()],
        reconcile_interval: Duration::from_secs(2),
        clock,
    })
    .unwrap();

    // Warmup fails on public REST outage, AFTER cancelling stale crash entry orders!
    assert!(runner.warmup().await.is_err());
    let st = priv_cli.state.lock().unwrap();
    assert_eq!(st.cancelled_entry_only_calls, 1);
    assert!(st.open_orders.is_empty());
}

#[tokio::test]
async fn reconcile_attaches_tp_executes_sl_and_handles_wallet_outage_ttl_exit() {
    let dir = tempdir().unwrap();
    let base_ts = Utc
        .with_ymd_and_hms(2026, 12, 20, 8, 0, 0)
        .unwrap()
        .timestamp_millis();
    let now_ms = base_ts + 70 * 60_000 + 5_000;
    let clock = Arc::new(FixedClock::new(now_ms));

    let pub_cli = Arc::new(MockPublicApi::new_healthy(base_ts));
    let priv_cli = Arc::new(MockPrivateApi::new(MockPrivateState::default()));
    let env = signed_test_envelope(StrategyProfile::DeepWick1803xLev, now_ms, 30);

    let runner = DeepWickRunner::new(RunnerConfig {
        profile: StrategyProfile::DeepWick1803xLev,
        mode: ExecutionMode::LiveSmall,
        state_dir: dir.path().to_path_buf(),
        model_path: None,
        public_client: pub_cli.clone(),
        private_client: Some(priv_cli.clone()),
        envelope: Some(env),
        ws_url: "ws://127.0.0.1:9999/ws".to_string(),
        ws_allowed_hosts: vec!["127.0.0.1".to_string()],
        reconcile_interval: Duration::from_secs(2),
        clock: clock.clone(),
    })
    .unwrap();
    runner.warmup().await.unwrap();

    // Simulate filled SOLUSDT long position on Bybit
    {
        let mut st = priv_cli.state.lock().unwrap();
        st.positions.insert(
            "SOLUSDT".to_string(),
            ExchangePosition {
                signed_qty: 1.35,
                avg_entry_price: 100.0,
                mark_price: 100.0,
            },
        );
    }
    runner.reconcile_live_once(now_ms + 2_000).await.unwrap();
    // Should attach a PostOnly reduceOnly Sell TP at 101.80
    {
        let st = priv_cli.state.lock().unwrap();
        assert_eq!(st.post_only_placed.len(), 1);
        let (sym, side, qty, px, red) = &st.post_only_placed[0];
        assert_eq!(sym, "SOLUSDT");
        assert_eq!(side, "Sell");
        assert!((*qty - 1.35).abs() < 1e-6);
        assert!((*px - 101.80).abs() < 1e-6);
        assert!(*red);
    }

    // Even if wallet equity query fails, 60m TTL MUST still execute reduce-only IOC exit!
    {
        let mut st = priv_cli.state.lock().unwrap();
        st.fail_wallet = true;
    }
    let ttl_ms = now_ms + 2_000 + 3_605_000;
    clock.set(ttl_ms);
    runner.reconcile_live_once(ttl_ms).await.unwrap();
    {
        let st = priv_cli.state.lock().unwrap();
        assert_eq!(st.ioc_fills.len(), 1);
        assert_eq!(st.ioc_fills[0].0, "SOLUSDT");
        assert_eq!(st.ioc_fills[0].1, "Sell");
        assert!(st.positions.is_empty());
    }

    // Next reconcile closes position cleanly in state.json
    {
        let mut st = priv_cli.state.lock().unwrap();
        st.fail_wallet = false;
    }
    runner.reconcile_live_once(ttl_ms + 2_000).await.unwrap();
    let status_val: serde_json::Value =
        serde_json::from_str(&safe_read_text(&dir.path().join("status.json")).unwrap()).unwrap();
    assert_eq!(status_val["total_trades"], 1);
    assert_eq!(status_val["ttl_hits"], 1);
    assert_eq!(status_val["open_positions_count"], 0);
}

#[tokio::test]
async fn pre_expiry_winddown_blocks_entries_and_flattens_positions() {
    let dir = tempdir().unwrap();
    let base_ts = Utc
        .with_ymd_and_hms(2026, 12, 20, 8, 0, 0)
        .unwrap()
        .timestamp_millis();
    let now_ms = base_ts + 70 * 60_000 + 5_000;
    let clock = Arc::new(FixedClock::new(now_ms));

    let pub_cli = Arc::new(MockPublicApi::new_healthy(base_ts));
    let mut pst = MockPrivateState::default();
    pst.positions.insert(
        "DOGEUSDT".to_string(),
        ExchangePosition {
            signed_qty: 1.0,
            avg_entry_price: 100.0,
            mark_price: 100.0,
        },
    );
    let priv_cli = Arc::new(MockPrivateApi::new(pst));
    let env = signed_test_envelope(StrategyProfile::DeepWick1803xLev, now_ms, 1);

    let runner = DeepWickRunner::new(RunnerConfig {
        profile: StrategyProfile::DeepWick1803xLev,
        mode: ExecutionMode::LiveSmall,
        state_dir: dir.path().to_path_buf(),
        model_path: None,
        public_client: pub_cli,
        private_client: Some(priv_cli.clone()),
        envelope: Some(env.clone()),
        ws_url: "ws://127.0.0.1:9999/ws".to_string(),
        ws_allowed_hosts: vec!["127.0.0.1".to_string()],
        reconcile_interval: Duration::from_secs(2),
        clock: clock.clone(),
    })
    .unwrap();
    runner.warmup().await.unwrap();

    // Advance into <15m pre-expiry flatten window
    let exp_ms = hft_deep_wick_live::envelope::parse_iso_utc(&env.expires_at_utc)
        .unwrap()
        .timestamp_millis();
    let flatten_ts = exp_ms - ((PRE_EXPIRY_FLATTEN_SECONDS as i64 - 60) * 1000);
    const { assert!(PRE_EXPIRY_ENTRY_STOP_SECONDS > PRE_EXPIRY_FLATTEN_SECONDS) };
    clock.set(flatten_ts);
    runner.reconcile_live_once(flatten_ts).await.unwrap();

    let st = priv_cli.state.lock().unwrap();
    assert!(st.positions.is_empty());
    assert!(!st.ioc_fills.is_empty());
    let status_val: serde_json::Value =
        serde_json::from_str(&safe_read_text(&dir.path().join("status.json")).unwrap()).unwrap();
    assert_eq!(status_val["emergency_paused"], true);
    assert_eq!(
        status_val["emergency_pause_reason"],
        "envelope_pre_expiry_winddown"
    );
}

#[tokio::test]
async fn create_response_lost_preserves_concurrency_slot_and_resolves_by_link_id() {
    let dir = tempdir().unwrap();
    let base_ts = Utc
        .with_ymd_and_hms(2026, 12, 20, 8, 0, 0)
        .unwrap()
        .timestamp_millis();
    let now_ms = base_ts + 70 * 60_000 + 5_000;
    let clock = Arc::new(FixedClock::new(now_ms));

    let pub_cli = Arc::new(MockPublicApi::new_healthy(base_ts));
    let pst = MockPrivateState {
        fail_post_only_create: true,
        ..Default::default()
    };
    let priv_cli = Arc::new(MockPrivateApi::new(pst));
    let env = signed_test_envelope(StrategyProfile::DeepWick1803xLev, now_ms, 30);

    let runner = DeepWickRunner::new(RunnerConfig {
        profile: StrategyProfile::DeepWick1803xLev,
        mode: ExecutionMode::LiveSmall,
        state_dir: dir.path().to_path_buf(),
        model_path: None,
        public_client: pub_cli,
        private_client: Some(priv_cli.clone()),
        envelope: Some(env),
        ws_url: "ws://127.0.0.1:9999/ws".to_string(),
        ws_allowed_hosts: vec!["127.0.0.1".to_string()],
        reconcile_interval: Duration::from_secs(2),
        clock: clock.clone(),
    })
    .unwrap();
    runner.warmup().await.unwrap();

    // Feed -115bp ticker drop on SOLUSDT via WS handler -> arms entry, create throws timeout!
    let ws_msg = json!({
        "topic": "tickers.SOLUSDT",
        "data": {"bid1Price": "98.80", "ask1Price": "98.90", "lastPrice": "98.85"}
    })
    .to_string();
    runner.handle_ws_message(&ws_msg).await;

    // Reconcile resolves missing order_link_id as NotFound and frees the slot cleanly
    runner.reconcile_live_once(now_ms + 3_000).await.unwrap();
    let status_val: serde_json::Value =
        serde_json::from_str(&safe_read_text(&dir.path().join("status.json")).unwrap()).unwrap();
    assert_eq!(status_val["armed_entries_count"], 0);
}

#[tokio::test]
async fn preflight_and_operator_flatten_enforce_fail_closed_contracts() {
    let dir = tempdir().unwrap();
    let base_ts = Utc
        .with_ymd_and_hms(2026, 12, 20, 8, 0, 0)
        .unwrap()
        .timestamp_millis();
    let now_ms = base_ts + 70 * 60_000 + 5_000;
    let clock = FixedClock::new(now_ms);
    let env = signed_test_envelope(StrategyProfile::DeepWick1803xLev, now_ms, 30);
    let env_path = dir.path().join("envelope.json");
    atomic_write_json(&env_path, &env, 0o600).unwrap();

    let pub_cli = MockPublicApi::new_healthy(base_ts);
    let priv_cli = MockPrivateApi::new(MockPrivateState::default());

    let pre = run_preflight(&PreflightRequest {
        profile: StrategyProfile::DeepWick1803xLev,
        envelope_path: &env_path,
        state_dir: dir.path(),
        model_path: None,
        allow_existing_positions: false,
        public_client: &pub_cli,
        private_client: &priv_cli,
        clock: &clock,
    })
    .await
    .unwrap();
    assert_eq!(pre["event"], "deep_wick_live_small_preflight_ok");
    assert_eq!(pre["eligible_universe_count"], 36);
    assert_eq!(
        pre["spec_sha256"],
        spec_sha256(StrategyProfile::DeepWick1803xLev).unwrap()
    );

    // Operator flatten with open position reconciles and latches emergency_paused
    {
        let mut st = priv_cli.state.lock().unwrap();
        st.positions.insert(
            "SOLUSDT".to_string(),
            ExchangePosition {
                signed_qty: 1.3,
                avg_entry_price: 98.2,
                mark_price: 99.5,
            },
        );
    }
    let flt = run_flatten(&FlattenRequest {
        profile: StrategyProfile::DeepWick1803xLev,
        envelope_path: &env_path,
        state_dir: dir.path(),
        confirm_live_small: true,
        reason: "test_flatten",
        public_client: &pub_cli,
        private_client: &priv_cli,
        clock: &clock,
        retry_delay: Duration::ZERO,
    })
    .await
    .unwrap();
    assert_eq!(flt["event"], "deep_wick_live_small_flattened");
    assert_eq!(flt["remaining_open_positions"], 0);
    assert_eq!(flt["emergency_paused"], true);

    // Subsequent preflight rejects emergency_paused state.json fail-closed!
    assert!(run_preflight(&PreflightRequest {
        profile: StrategyProfile::DeepWick1803xLev,
        envelope_path: &env_path,
        state_dir: dir.path(),
        model_path: None,
        allow_existing_positions: false,
        public_client: &pub_cli,
        private_client: &priv_cli,
        clock: &clock,
    })
    .await
    .is_err());
}

#[test]
fn incremental_ioc_fill_accounting_conserves_quantity_and_notional() {
    let mut pos = OpenPosition {
        symbol: "SOLUSDT".to_string(),
        qty: 1.0,
        entry_price: 100.0,
        opened_at_ms: 0,
        tp_price: 101.8,
        tp_bps: 180.0,
        sl_price: 92.0,
        deadline_ms: 3_600_000,
        tp_order_id: None,
        tp_order_price: None,
        tp_order_qty: 0.0,
        pending_exit_reason: Some("ttl_60m".to_string()),
        last_exit_order_id: Some("ioc-1".to_string()),
        cum_closed_qty: 0.0,
        cum_entry_cost_closed_usd: 0.0,
        cum_exit_notional_usd: 0.0,
        cum_exit_fee_usd: 0.0,
        unattributed_closed_qty: 0.0,
        exit_order_accounted_qty: BTreeMap::new(),
        exit_order_accounted_notional_usd: BTreeMap::new(),
    };
    let a1 = account_exit_order_fill_on_pos(
        &mut pos,
        &ExitFillAccountParams {
            order_id: "ioc-1",
            exec_qty: 0.4,
            avg_px: 101.0,
            is_taker: true,
            qty_step: 0.01,
        },
    );
    assert!((a1 - 0.4).abs() < 1e-9);
    // Second cumulative fill at 1.0 qty with avg 100.40 -> delta notional = 100.40 - 40.40 = 60.00!
    let a2 = account_exit_order_fill_on_pos(
        &mut pos,
        &ExitFillAccountParams {
            order_id: "ioc-1",
            exec_qty: 1.0,
            avg_px: 100.4,
            is_taker: true,
            qty_step: 0.01,
        },
    );
    assert!((a2 - 0.6).abs() < 1e-9);
    assert!((pos.qty).abs() < 1e-9);
    assert!((pos.cum_closed_qty - 1.0).abs() < 1e-9);
    assert!((pos.cum_exit_notional_usd - 100.4).abs() < 1e-9);

    // Ensure unused types stay exercised
    let _armed = ArmedEntryOrder {
        symbol: "SOLUSDT".to_string(),
        order_id: "o1".to_string(),
        order_link_id: "dw-ent-1".to_string(),
        limit_price: 98.2,
        qty: 1.35,
        anchor_mid: 100.0,
        armed_at_ms: 0,
        expires_at_ms: 60_000,
        depth_bps: 180.0,
        tp_bps: 180.0,
        gbdt_score: None,
        gbdt_threshold: None,
    };
    let empty = BTreeSet::new();
    let _opts = EntryEvalOptions {
        max_concurrent_cap: Some(2),
        max_order_usd_cap: Some(165.0),
        in_flight_symbols: &empty,
    };
}

#[tokio::test]
async fn ledger_write_failure_fails_warmup_and_runtime_blocks_new_entries_while_preserving_risk_reduction(
) {
    // Part 1: Unwritable ledger.jsonl fails warmup immediately (cannot start healthy).
    let dir1 = tempdir().unwrap();
    std::fs::create_dir(dir1.path().join("ledger.jsonl")).unwrap();
    let base_ts = Utc
        .with_ymd_and_hms(2026, 12, 20, 8, 0, 0)
        .unwrap()
        .timestamp_millis();
    let now_ms = base_ts + 70 * 60_000 + 5_000;
    let clock1 = Arc::new(FixedClock::new(now_ms));
    let pub1 = Arc::new(MockPublicApi::new_healthy(base_ts));
    let priv1 = Arc::new(MockPrivateApi::new(MockPrivateState::default()));
    let env1 = signed_test_envelope(StrategyProfile::DeepWick1803xLev, now_ms, 30);

    let runner1 = DeepWickRunner::new(RunnerConfig {
        profile: StrategyProfile::DeepWick1803xLev,
        mode: ExecutionMode::LiveSmall,
        state_dir: dir1.path().to_path_buf(),
        model_path: None,
        public_client: pub1,
        private_client: Some(priv1),
        envelope: Some(env1),
        ws_url: "ws://127.0.0.1:9999/ws".to_string(),
        ws_allowed_hosts: vec!["127.0.0.1".to_string()],
        reconcile_interval: Duration::from_secs(2),
        clock: clock1,
    })
    .unwrap();
    assert!(runner1.warmup().await.is_err());
    assert!(!runner1.is_ledger_healthy());

    // Part 2: Mid-flight ledger failure cancels armed entries, blocks new entries,
    // exposes fault in status.json, AND STILL executes reduce-only TTL exits!
    let dir2 = tempdir().unwrap();
    let clock2 = Arc::new(FixedClock::new(now_ms));
    let pub2 = Arc::new(MockPublicApi::new_healthy(base_ts));
    let priv2 = Arc::new(MockPrivateApi::new(MockPrivateState::default()));
    let env2 = signed_test_envelope(StrategyProfile::DeepWick1803xLev, now_ms, 30);

    let runner2 = DeepWickRunner::new(RunnerConfig {
        profile: StrategyProfile::DeepWick1803xLev,
        mode: ExecutionMode::LiveSmall,
        state_dir: dir2.path().to_path_buf(),
        model_path: None,
        public_client: pub2.clone(),
        private_client: Some(priv2.clone()),
        envelope: Some(env2),
        ws_url: "ws://127.0.0.1:9999/ws".to_string(),
        ws_allowed_hosts: vec!["127.0.0.1".to_string()],
        reconcile_interval: Duration::from_secs(2),
        clock: clock2.clone(),
    })
    .unwrap();
    runner2.warmup().await.unwrap();
    assert!(runner2.is_ledger_healthy());

    // Track an open position on SOLUSDT plus an armed entry order on ETHUSDT.
    {
        let mut st = priv2.state.lock().unwrap();
        st.positions.insert(
            "SOLUSDT".to_string(),
            ExchangePosition {
                signed_qty: 1.35,
                avg_entry_price: 100.0,
                mark_price: 100.0,
            },
        );
        st.open_orders.push(ExchangeOpenOrder {
            symbol: "ETHUSDT".to_string(),
            order_id: "ent-eth-1".to_string(),
            order_link_id: format!("{ENTRY_LINK_PREFIX}ETH-1"),
            side: "Buy".to_string(),
            reduce_only: false,
            qty: 1.0,
            leaves_qty: 1.0,
        });
    }
    runner2.reconcile_live_once(now_ms + 2_000).await.unwrap();

    // Corrupt ledger.jsonl into a directory so every append/open fails (portable, root-proof).
    let ledger_path = dir2.path().join("ledger.jsonl");
    std::fs::remove_file(&ledger_path).unwrap();
    std::fs::create_dir(&ledger_path).unwrap();

    // Advance past 60m TTL: risk reduction MUST still close SOLUSDT while armed entry is cancelled.
    let ttl_ms = now_ms + 2_000 + 3_605_000;
    clock2.set(ttl_ms);
    runner2.reconcile_live_once(ttl_ms).await.unwrap();

    assert!(!runner2.is_ledger_healthy());
    assert!(runner2.ledger_last_error().is_some());
    {
        let st = priv2.state.lock().unwrap();
        assert_eq!(st.ioc_fills.len(), 1);
        assert_eq!(st.ioc_fills[0].0, "SOLUSDT");
        assert!(st.positions.is_empty());
        assert!(st.open_orders.iter().all(|o| o.reduce_only));
    }
    let status_val: serde_json::Value =
        serde_json::from_str(&safe_read_text(&dir2.path().join("status.json")).unwrap()).unwrap();
    assert_eq!(status_val["ledger_healthy"], false);
    assert_eq!(status_val["reconcile_healthy"], false);
    assert!(status_val["ledger_last_error"].is_string());

    // Attempting to arm a new deep-wick entry MUST be blocked (0 new non-reduce-only orders).
    let before_entries = priv2
        .state
        .lock()
        .unwrap()
        .post_only_placed
        .iter()
        .filter(|(_, _, _, _, red)| !*red)
        .count();
    runner2.maybe_arm_entry("AVAXUSDT", ttl_ms + 1_000).await;
    let after_entries = priv2
        .state
        .lock()
        .unwrap()
        .post_only_placed
        .iter()
        .filter(|(_, _, _, _, red)| !*red)
        .count();
    assert_eq!(before_entries, after_entries);
}

#[tokio::test]
async fn backfill_klines_preserves_succeeded_symbols_when_one_symbol_fails() {
    let dir = tempdir().unwrap();
    let base_ts = Utc
        .with_ymd_and_hms(2026, 12, 20, 8, 0, 0)
        .unwrap()
        .timestamp_millis();
    let now_ms = base_ts + 70 * 60_000 + 5_000;
    let clock = Arc::new(FixedClock::new(now_ms));
    let pub_cli = Arc::new(MockPublicApi::new_healthy(base_ts));

    let runner = DeepWickRunner::new(RunnerConfig {
        profile: StrategyProfile::DeepWick1803xLev,
        mode: ExecutionMode::Shadow,
        state_dir: dir.path().to_path_buf(),
        model_path: None,
        public_client: pub_cli.clone(),
        private_client: None,
        envelope: None,
        ws_url: "ws://127.0.0.1:9999/ws".to_string(),
        ws_allowed_hosts: vec!["127.0.0.1".to_string()],
        reconcile_interval: Duration::from_secs(2),
        clock: clock.clone(),
    })
    .unwrap();
    runner.warmup().await.unwrap();

    // Advance clock 10 minutes ahead (simulating a WS disconnect gap) and add fresh bars for all symbols.
    let gap_now_ms = now_ms + 10 * 60_000;
    clock.set(gap_now_ms);
    {
        let mut guard = pub_cli.bars.lock().unwrap();
        for (sym, series) in guard.iter_mut() {
            let px = if sym == "BTCUSDT" { 90_000.0 } else { 100.0 };
            for i in 70..80_i64 {
                series.push(Bar1m {
                    ts_ms: base_ts + i * 60_000,
                    open: px,
                    high: px * 1.001,
                    low: px * 0.999,
                    close: px,
                    ..Default::default()
                });
            }
        }
    }
    // Cause ONE non-BTC symbol to fail during backfill.
    pub_cli
        .fail_kline_symbols
        .lock()
        .unwrap()
        .insert("ADAUSDT".to_string());

    // Backfill returns Err for the failing symbol, yet BTC and all other 35 alts MUST be retained!
    assert!(runner
        .backfill_klines(None, Some(gap_now_ms))
        .await
        .is_err());

    runner.reconcile_shadow_once(gap_now_ms).await.unwrap();
    let status_val: serde_json::Value =
        serde_json::from_str(&safe_read_text(&dir.path().join("status.json")).unwrap()).unwrap();
    assert_eq!(status_val["warmed_up"], true);
    assert_eq!(status_val["warmup_counts"]["btc_contiguous"], 1);
    assert!(status_val["warmup_counts"]["ready_alts"].as_u64().unwrap() >= 35);
    assert_eq!(status_val["cb_active"], false);
}

#[tokio::test]
async fn two_sided_up_wick_cb_and_warmup_replay_block_post_restart_entries() {
    let dir = tempdir().unwrap();
    // 140 historical 1m bars; bar index 105 (35m before startup) has 10 alts printing +150bp UP-wicks
    // with ZERO down-wicks, reproducing the 2026-12-20 13:10Z -> 13:51Z restart incident.
    let base_ts = Utc
        .with_ymd_and_hms(2026, 12, 20, 11, 30, 0)
        .unwrap()
        .timestamp_millis();
    let pub_cli = Arc::new(MockPublicApi::new_healthy(base_ts));
    {
        let mut guard = pub_cli.bars.lock().unwrap();
        let all_syms: Vec<String> = guard.keys().cloned().collect();
        for (sym_idx, sym) in all_syms.iter().enumerate() {
            let px = if sym == "BTCUSDT" { 90_000.0 } else { 100.0 };
            let mut series = Vec::with_capacity(140);
            for i in 0..140_i64 {
                let is_up_wick_spike = sym != "BTCUSDT" && i == 105 && sym_idx <= 10;
                series.push(Bar1m {
                    ts_ms: base_ts + i * 60_000,
                    open: px,
                    high: if is_up_wick_spike {
                        px * 1.015 // +150bp up-wick (>= 120bp), low == open (0bp down-wick)
                    } else {
                        px * 1.0005
                    },
                    low: if is_up_wick_spike { px } else { px * 0.9995 },
                    close: px,
                    ..Default::default()
                });
            }
            guard.insert(sym.clone(), series);
        }
    }

    let now_ms = base_ts + 140 * 60_000 + 5_000; // 35m after bar 105 close -> 25m CB cooldown left
    let clock = Arc::new(FixedClock::new(now_ms));
    let priv_cli = Arc::new(MockPrivateApi::new(MockPrivateState::default()));
    let env = signed_test_envelope(StrategyProfile::DeepWick1803xLev, now_ms, 30);

    let runner = DeepWickRunner::new(RunnerConfig {
        profile: StrategyProfile::DeepWick1803xLev,
        mode: ExecutionMode::LiveSmall,
        state_dir: dir.path().to_path_buf(),
        model_path: None,
        public_client: pub_cli,
        private_client: Some(priv_cli.clone()),
        envelope: Some(env),
        ws_url: "ws://127.0.0.1:9999/ws".to_string(),
        ws_allowed_hosts: vec!["127.0.0.1".to_string()],
        reconcile_interval: Duration::from_secs(2),
        clock,
    })
    .unwrap();

    let status = runner.warmup().await.unwrap();
    assert_eq!(status["cb_active"], true);
    assert!(status["cb_reason"]
        .as_str()
        .unwrap()
        .contains("cooldown(wicks_15m="));
    assert!(status["market_regime"]["regime"].is_string());

    // Even when ZECUSDT dips -120bp after restart, replayed CB MUST block entry arming.
    let ws_msg = json!({
        "topic": "tickers.ZECUSDT",
        "data": {"bid1Price": "98.75", "ask1Price": "98.85", "lastPrice": "98.80"}
    })
    .to_string();
    runner.handle_ws_message(&ws_msg).await;
    assert!(priv_cli.state.lock().unwrap().post_only_placed.is_empty());
}

#[tokio::test]
async fn live_reconcile_records_expired_arms_and_applies_15m_backoff() {
    let dir = tempdir().unwrap();
    let base_ts = Utc
        .with_ymd_and_hms(2026, 12, 20, 8, 0, 0)
        .unwrap()
        .timestamp_millis();
    let now_ms = base_ts + 70 * 60_000 + 10_000;
    let clock = Arc::new(FixedClock::new(now_ms));
    let pub_cli = Arc::new(MockPublicApi::new_healthy(base_ts));
    let priv_cli = Arc::new(MockPrivateApi::new(MockPrivateState::default()));
    let env = signed_test_envelope(StrategyProfile::DeepWick1803xLev, now_ms, 30);

    let runner = DeepWickRunner::new(RunnerConfig {
        profile: StrategyProfile::DeepWick1803xLev,
        mode: ExecutionMode::LiveSmall,
        state_dir: dir.path().to_path_buf(),
        model_path: None,
        public_client: pub_cli.clone(),
        private_client: Some(priv_cli.clone()),
        envelope: Some(env),
        ws_url: "ws://127.0.0.1:9999/ws".to_string(),
        ws_allowed_hosts: vec!["127.0.0.1".to_string()],
        reconcile_interval: Duration::from_secs(2),
        clock: clock.clone(),
    })
    .unwrap();
    runner.warmup().await.unwrap();

    // Arm #1 on ONDOUSDT at bar 70 (+10s), expires at bar 71 (+0s).
    let dip_msg = json!({
        "topic": "tickers.ONDOUSDT",
        "data": {"bid1Price": "98.80", "ask1Price": "98.90", "lastPrice": "98.85"}
    })
    .to_string();
    runner.handle_ws_message(&dip_msg).await;
    assert_eq!(priv_cli.state.lock().unwrap().post_only_placed.len(), 1);

    // Advance into bar 71 (+5s), push closed bar 70 for all symbols, reconcile -> Arm #1 expires.
    let t1 = base_ts + 71 * 60_000 + 5_000;
    clock.set(t1);
    for sym in std::iter::once("BTCUSDT").chain(CANONICAL_UNIVERSE_36.iter().copied()) {
        let px = if sym == "BTCUSDT" { 90_000.0 } else { 100.0 };
        let km = json!({
            "topic": format!("kline.1.{sym}"),
            "data": [{
                "start": base_ts + 70 * 60_000,
                "open": px.to_string(),
                "high": (px * 1.0005).to_string(),
                "low": (px * 0.9995).to_string(),
                "close": px.to_string(),
                "confirm": true
            }]
        })
        .to_string();
        runner.handle_ws_message(&km).await;
    }
    runner.reconcile_live_once(t1).await.unwrap();

    // Arm #2 on ONDOUSDT at bar 71 (+10s) -> allowed (only 1 prior expiry).
    let t1b = base_ts + 71 * 60_000 + 10_000;
    clock.set(t1b);
    runner.handle_ws_message(&dip_msg).await;
    assert_eq!(priv_cli.state.lock().unwrap().post_only_placed.len(), 2);

    // Advance into bar 72 (+5s) -> Arm #2 expires -> triggers 15m backoff!
    let t2 = base_ts + 72 * 60_000 + 5_000;
    clock.set(t2);
    for sym in std::iter::once("BTCUSDT").chain(CANONICAL_UNIVERSE_36.iter().copied()) {
        let px = if sym == "BTCUSDT" { 90_000.0 } else { 100.0 };
        let km = json!({
            "topic": format!("kline.1.{sym}"),
            "data": [{
                "start": base_ts + 71 * 60_000,
                "open": px.to_string(),
                "high": (px * 1.0005).to_string(),
                "low": (px * 0.9995).to_string(),
                "close": px.to_string(),
                "confirm": true
            }]
        })
        .to_string();
        runner.handle_ws_message(&km).await;
    }
    runner.reconcile_live_once(t2).await.unwrap();

    // Arm #3 on ONDOUSDT at bar 72 (+10s) MUST be blocked by 15m backoff!
    let t2b = base_ts + 72 * 60_000 + 10_000;
    clock.set(t2b);
    runner.handle_ws_message(&dip_msg).await;
    assert_eq!(priv_cli.state.lock().unwrap().post_only_placed.len(), 2);
}

#[tokio::test]
async fn gbdt_v2_profiles_fail_closed_without_verified_model() {
    let dir = tempdir().unwrap();
    let base_ts = Utc
        .with_ymd_and_hms(2026, 12, 20, 8, 0, 0)
        .unwrap()
        .timestamp_millis();
    let now_ms = base_ts + 70 * 60_000 + 5_000;
    let clock = Arc::new(FixedClock::new(now_ms));
    let pub_cli = Arc::new(MockPublicApi::new_healthy(base_ts));
    let priv_cli = Arc::new(MockPrivateApi::new(MockPrivateState::default()));
    let env = signed_test_envelope(StrategyProfile::DeepWickGbdtV2P2100, now_ms, 30);
    let env_path = dir.path().join("envelope.json");
    atomic_write_json(&env_path, &env, 0o600).unwrap();

    // Missing --model-path fails closed on both Runner::new and run_preflight.
    let runner_res = DeepWickRunner::new(RunnerConfig {
        profile: StrategyProfile::DeepWickGbdtV2P2100,
        mode: ExecutionMode::LiveSmall,
        state_dir: dir.path().to_path_buf(),
        model_path: None,
        public_client: pub_cli.clone(),
        private_client: Some(priv_cli.clone()),
        envelope: Some(env),
        ws_url: "ws://127.0.0.1:9999/ws".to_string(),
        ws_allowed_hosts: vec!["127.0.0.1".to_string()],
        reconcile_interval: Duration::from_secs(2),
        clock: clock.clone(),
    });
    assert!(runner_res.is_err());

    let pre_missing = run_preflight(&PreflightRequest {
        profile: StrategyProfile::DeepWickGbdtV2P2100,
        envelope_path: &env_path,
        state_dir: dir.path(),
        model_path: None,
        allow_existing_positions: false,
        public_client: pub_cli.as_ref(),
        private_client: priv_cli.as_ref(),
        clock: clock.as_ref(),
    })
    .await;
    assert!(pre_missing.is_err());

    // Tampered model file fails closed on SHA-256 verification.
    let bad_model = dir.path().join("tampered.json");
    std::fs::write(&bad_model, r#"{"not":"strategy_b_v2"}"#).unwrap();
    let pre_bad = run_preflight(&PreflightRequest {
        profile: StrategyProfile::DeepWickGbdtV2P2100,
        envelope_path: &env_path,
        state_dir: dir.path(),
        model_path: Some(&bad_model),
        allow_existing_positions: false,
        public_client: pub_cli.as_ref(),
        private_client: priv_cli.as_ref(),
        clock: clock.as_ref(),
    })
    .await;
    assert!(pre_bad.is_err());
}
