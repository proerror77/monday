use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, Notify};

use crate::bybit_v5::{
    ExchangeOpenOrder, ExchangePosition, IocExitOrderRequest, PostOnlyOrderRequest,
    PrivateExecutionApi, PublicMarketApi, ENTRY_LINK_PREFIX, EXIT_LINK_PREFIX, TP_LINK_PREFIX,
};
use crate::envelope::{load_envelope, parse_iso_utc, LiveSmallEnvelope};
use crate::gbdt_runtime::{load_verified_strategy_b_v2_model, GbdtLiveRuntime};
use crate::spec::{
    spec_for_profile, spec_sha256, DeepWickSpec, ExecutionMode, StrategyProfile, SPEC_VERSION,
};
use crate::storage::{
    acquire_state_lock, append_jsonl, atomic_write_json, safe_read_text, verify_jsonl_writable,
};
use crate::strategy::{
    account_exit_order_fill_on_pos, quantize_down, quantize_up, slice_qty_for_order_cap,
    ArmedEntryOrder, Bar1m, DeepWickEngine, EntryEvalOptions, ExitFillAccountParams,
    InstrumentMeta, MarketRegimeSnapshot, RuntimeState,
};
use crate::ws_client::{BybitPublicWsClient, ALLOWED_BYBIT_WS_HOSTS, BYBIT_PUBLIC_LINEAR_WS_URL};
use crate::{random_hex, round_n, utc_day_str, utc_iso_str, Clock, DeepWickError, DwResult};

pub const PRE_EXPIRY_ENTRY_STOP_SECONDS: f64 = 7200.0;
pub const PRE_EXPIRY_FLATTEN_SECONDS: f64 = 900.0;
pub const RECONCILE_STALE_MS: i64 = 15_000;
/// For GBDT v2 profiles, after 30m underwater decay passive TP target down to entry + 20bp
/// (verified on Dec 7-22 OOS `E3b_decay30` to slash TTL losses and drawdown while staying maker).
pub const GBDT_TP_DECAY_AFTER_MS: i64 = 1_800_000;
pub const GBDT_TP_DECAY_TARGET_BPS: f64 = 20.0;

pub fn unique_link_id(prefix: &str, tag: &str) -> DwResult<String> {
    let clean_tag: String = tag
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .take(10)
        .collect();
    let nonce = random_hex(8)?;
    let base = if clean_tag.is_empty() {
        format!("{prefix}{nonce}")
    } else {
        format!("{prefix}{clean_tag}-{nonce}")
    };
    Ok(base.chars().take(36).collect())
}

pub fn load_or_init_state(
    state_dir: &Path,
    profile: StrategyProfile,
    mode: ExecutionMode,
    now_ms: i64,
) -> DwResult<RuntimeState> {
    let state_path = state_dir.join("state.json");
    if state_path.exists() || state_path.symlink_metadata().is_ok() {
        let text = safe_read_text(&state_path)?;
        let st: RuntimeState = serde_json::from_str(&text)
            .map_err(|err| DeepWickError::Envelope(format!("parse state.json failed: {err}")))?;
        if st.profile != profile.as_str() {
            return Err(DeepWickError::Envelope(format!(
                "state.json profile '{}' != requested '{}'",
                st.profile,
                profile.as_str()
            )));
        }
        if st.mode != mode.as_str() {
            return Err(DeepWickError::Envelope(format!(
                "state.json mode '{}' != requested '{}'; use a separate state_dir per mode",
                st.mode,
                mode.as_str()
            )));
        }
        return Ok(st);
    }
    Ok(RuntimeState::new(
        profile.as_str(),
        mode.as_str(),
        utc_day_str(now_ms),
        utc_iso_str(now_ms),
    ))
}

struct StatusContext<'a> {
    now_ms: i64,
    cb_active: bool,
    cb_reason: Option<&'a str>,
    cb_metrics: &'a BTreeMap<String, f64>,
    market_regime: MarketRegimeSnapshot,
    ledger_healthy: bool,
    ledger_last_error: Option<&'a str>,
    reconcile_healthy: bool,
}

fn build_status_payload(
    engine: &DeepWickEngine,
    spec: &DeepWickSpec,
    ctx: &StatusContext<'_>,
) -> DwResult<Value> {
    let now_ms = ctx.now_ms;
    let st = &engine.state;
    let day_pnl = if st.day_start_equity_usd > 0.0 {
        st.equity_usd - st.day_start_equity_usd
    } else {
        0.0
    };
    let dd_pct = if st.peak_equity_usd > 0.0 {
        (1.0 - st.equity_usd / st.peak_equity_usd).max(0.0) * 100.0
    } else {
        0.0
    };
    let (ok_warm, warm_counts) = engine.is_warmed_up(Some(now_ms));

    let mut open_notional = 0.0;
    let mut open_pos_summary = serde_json::Map::new();
    for (sym, pos) in &st.open_positions {
        let mark = engine
            .tickers
            .get(sym)
            .filter(|tq| tq.last_px > 0.0)
            .map_or(pos.entry_price, |tq| tq.last_px);
        let notional = pos.qty * mark;
        open_notional += notional;
        open_pos_summary.insert(
            sym.clone(),
            json!({
                "age_sec": ((now_ms - pos.opened_at_ms) / 1000).max(0),
                "entry_price": pos.entry_price,
                "mark_price": mark,
                "notional_usd": round_n(notional, 2),
                "qty": pos.qty,
                "sl_price": round_n(pos.sl_price, 6),
                "tp_order_id": pos.tp_order_id,
                "tp_price": pos.tp_price,
                "ttl_left_sec": ((pos.deadline_ms - now_ms) / 1000).max(0),
            }),
        );
    }

    let armed_entries: Vec<Value> = st
        .armed_entries
        .values()
        .map(|o| {
            json!({
                "limit_price": o.limit_price,
                "qty": o.qty,
                "symbol": o.symbol,
                "ttl_left_sec": ((o.expires_at_ms - now_ms) / 1000).max(0),
            })
        })
        .collect();

    let prof: StrategyProfile = spec.profile.parse()?;
    let sha = spec_sha256(prof)?;

    Ok(json!({
        "account_dd_pct": round_n(dd_pct, 3),
        "armed_entries": armed_entries,
        "armed_entries_count": st.armed_entries.len(),
        "available_balance_usd": round_n(st.available_balance_usd, 4),
        "cb_active": ctx.cb_active,
        "cb_metrics": ctx.cb_metrics,
        "cb_reason": ctx.cb_reason,
        "cumulative_realized_pnl_usd": round_n(st.cumulative_realized_pnl_usd, 4),
        "cumulative_volume_usd": round_n(st.cumulative_volume_usd, 2),
        "day_halt_reason": st.day_halt_reason,
        "day_new_entry_halted": st.day_new_entry_halted,
        "day_pnl_usd": round_n(day_pnl, 4),
        "day_start_equity_usd": round_n(st.day_start_equity_usd, 4),
        "day_utc": st.day_utc,
        "emergency_pause_reason": st.emergency_pause_reason,
        "emergency_paused": st.emergency_paused,
        "equity_usd": round_n(st.equity_usd, 4),
        "gbdt_v2": engine.gbdt.as_ref().map(|g| {
            let snap = g.status_snapshot();
            json!({
                "cb_triggered": snap.cb_triggered,
                "last_scored_bar_close_utc": snap.last_scored_bar_close_ms.map(utc_iso_str),
                "model_id": snap.model_id,
                "model_sha256": snap.model_sha256,
                "q50_threshold_120": snap.q50_threshold_120,
                "q50_threshold_200": snap.q50_threshold_200,
                "ring_min_bars": snap.ring_min_bars,
                "ring_ready": snap.ring_ready,
                "rolling_samples_120": snap.rolling_samples_120,
                "rolling_samples_200": snap.rolling_samples_200,
                "secondary_120_allowed_now": snap.secondary_120_allowed_now,
            })
        }),
        "ledger_healthy": ctx.ledger_healthy,
        "ledger_last_error": ctx.ledger_last_error,
        "market_regime": {
            "btc_r60m_bps": ctx.market_regime.btc_r60m_bps,
            "cs_frac_down_60m_50bp": ctx.market_regime.cs_frac_down_60m_50bp,
            "cs_med_r60m_bps": ctx.market_regime.cs_med_r60m_bps,
            "cs_n_down_60m_100bp": ctx.market_regime.cs_n_down_60m_100bp,
            "ready_symbols": ctx.market_regime.ready_symbols,
            "regime": ctx.market_regime.regime.as_str(),
            "slot_mult": ctx.market_regime.slot_mult,
        },
        "mode": st.mode,
        "open_notional_usd": round_n(open_notional, 2),
        "open_positions": Value::Object(open_pos_summary),
        "open_positions_count": st.open_positions.len(),
        "peak_equity_usd": round_n(st.peak_equity_usd, 4),
        "profile": spec.profile,
        "reconcile_healthy": ctx.reconcile_healthy,
        "schema": SPEC_VERSION,
        "sl_hits": st.sl_hits,
        "spec_sha256": sha,
        "started_at_utc": st.started_at_utc,
        "total_trades": st.total_trades,
        "tp_hits": st.tp_hits,
        "ttl_hits": st.ttl_hits,
        "updated_utc": utc_iso_str(now_ms),
        "warmed_up": ok_warm,
        "warmup_counts": {
            "btc_bars": warm_counts.btc_bars,
            "btc_contiguous": warm_counts.btc_contiguous,
            "ready_alts": warm_counts.ready_alts,
        },
        "win_trades": st.win_trades,
        "ws_age_ms": if st.ws_last_msg_ms > 0 { (now_ms - st.ws_last_msg_ms).max(0) } else { -1 },
    }))
}

fn persist_all(
    state_dir: &Path,
    engine: &DeepWickEngine,
    spec: &DeepWickSpec,
    ctx: &StatusContext<'_>,
) -> DwResult<Value> {
    let rounded = engine.state.rounded_for_persistence();
    atomic_write_json(&state_dir.join("state.json"), &rounded, 0o600)?;
    let status = build_status_payload(engine, spec, ctx)?;
    atomic_write_json(&state_dir.join("status.json"), &status, 0o644)?;
    Ok(status)
}

pub struct RunnerConfig {
    pub profile: StrategyProfile,
    pub mode: ExecutionMode,
    pub state_dir: PathBuf,
    pub model_path: Option<PathBuf>,
    pub public_client: Arc<dyn PublicMarketApi>,
    pub private_client: Option<Arc<dyn PrivateExecutionApi>>,
    pub envelope: Option<LiveSmallEnvelope>,
    pub ws_url: String,
    pub ws_allowed_hosts: Vec<String>,
    pub reconcile_interval: Duration,
    pub clock: Arc<dyn Clock>,
}

impl RunnerConfig {
    pub fn default_ws_url() -> String {
        BYBIT_PUBLIC_LINEAR_WS_URL.to_string()
    }

    pub fn default_ws_allowed_hosts() -> Vec<String> {
        ALLOWED_BYBIT_WS_HOSTS
            .iter()
            .map(|h| (*h).to_string())
            .collect()
    }
}

struct RunnerCore {
    engine: DeepWickEngine,
    cb_active: bool,
    cb_reason: Option<String>,
    cb_metrics: BTreeMap<String, f64>,
    market_regime: MarketRegimeSnapshot,
    reconcile_healthy: bool,
    in_flight: BTreeSet<String>,
    unsettled_short_symbols: BTreeSet<String>,
    shadow_last_mtm_eq: f64,
    last_backfill_attempt_ms: i64,
    backfill_running: bool,
}

pub struct DeepWickRunner {
    spec: DeepWickSpec,
    mode: ExecutionMode,
    state_dir: PathBuf,
    ledger_path: PathBuf,
    public_client: Arc<dyn PublicMarketApi>,
    private_client: Option<Arc<dyn PrivateExecutionApi>>,
    envelope: Option<LiveSmallEnvelope>,
    ws_url: String,
    ws_allowed_hosts: Vec<String>,
    reconcile_interval: Duration,
    clock: Arc<dyn Clock>,
    order_lock: Mutex<()>,
    core: Mutex<RunnerCore>,
    ledger_healthy: AtomicBool,
    ledger_last_error: std::sync::Mutex<Option<String>>,
    stop_flag: AtomicBool,
    stop_notify: Notify,
}

impl DeepWickRunner {
    pub fn new(cfg: RunnerConfig) -> DwResult<Self> {
        if cfg.mode == ExecutionMode::LiveSmall
            && (cfg.private_client.is_none() || cfg.envelope.is_none())
        {
            return Err(DeepWickError::Envelope(
                "LIVE_SMALL mode requires private_client and signed envelope".to_string(),
            ));
        }
        let spec = spec_for_profile(cfg.profile);
        let now_ms = cfg.clock.now_ms();
        let state = load_or_init_state(&cfg.state_dir, cfg.profile, cfg.mode, now_ms)?;
        let initial_shadow_eq = state.equity_usd;
        let ring_len = if spec.requires_gbdt_model() {
            1_600
        } else {
            150
        };
        let mut engine = DeepWickEngine::new(spec, state, BTreeMap::new(), ring_len);
        if let Some(expected_sha) = spec.gbdt_model_sha256 {
            let model_path = cfg.model_path.as_deref().ok_or_else(|| {
                DeepWickError::Envelope(format!(
                    "profile '{}' requires --model-path pointing to frozen Strategy B v2 model JSON",
                    spec.profile
                ))
            })?;
            let ensemble = load_verified_strategy_b_v2_model(model_path, expected_sha)?;
            let runtime = GbdtLiveRuntime::new(
                spec,
                ensemble,
                &engine.state.gbdt_rolling_scores_200,
                &engine.state.gbdt_rolling_scores_120,
            )?;
            engine.attach_gbdt(runtime);
        }
        let ledger_path = cfg.state_dir.join("ledger.jsonl");

        Ok(Self {
            spec,
            mode: cfg.mode,
            state_dir: cfg.state_dir,
            ledger_path,
            public_client: cfg.public_client,
            private_client: cfg.private_client,
            envelope: cfg.envelope,
            ws_url: cfg.ws_url,
            ws_allowed_hosts: cfg.ws_allowed_hosts,
            reconcile_interval: cfg.reconcile_interval,
            clock: cfg.clock,
            order_lock: Mutex::new(()),
            core: Mutex::new(RunnerCore {
                engine,
                cb_active: true,
                cb_reason: Some("initializing".to_string()),
                cb_metrics: BTreeMap::new(),
                market_regime: MarketRegimeSnapshot::default(),
                reconcile_healthy: false,
                in_flight: BTreeSet::new(),
                unsettled_short_symbols: BTreeSet::new(),
                shadow_last_mtm_eq: initial_shadow_eq,
                last_backfill_attempt_ms: 0,
                backfill_running: false,
            }),
            ledger_healthy: AtomicBool::new(true),
            ledger_last_error: std::sync::Mutex::new(None),
            stop_flag: AtomicBool::new(false),
            stop_notify: Notify::new(),
        })
    }

    pub fn is_ledger_healthy(&self) -> bool {
        self.ledger_healthy.load(Ordering::SeqCst)
    }

    pub fn ledger_last_error(&self) -> Option<String> {
        self.ledger_last_error.lock().ok().and_then(|g| g.clone())
    }

    pub fn request_stop(&self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        self.stop_notify.notify_waiters();
    }

    fn is_stopped(&self) -> bool {
        self.stop_flag.load(Ordering::SeqCst)
    }

    fn eff_max_concurrent(&self) -> usize {
        match &self.envelope {
            Some(env) => self.spec.max_concurrent.min(env.max_concurrent),
            None => self.spec.max_concurrent,
        }
    }

    fn eff_max_order_usd(&self) -> f64 {
        match &self.envelope {
            Some(env) => self.spec.max_order_usd_cap.min(env.max_order_usd),
            None => self.spec.max_order_usd_cap,
        }
    }

    fn eff_daily_halt_usd(&self) -> f64 {
        match &self.envelope {
            Some(env) => self
                .spec
                .daily_new_entry_halt_usd
                .min(env.daily_new_entry_halt_usd),
            None => self.spec.daily_new_entry_halt_usd,
        }
    }

    fn eff_max_slippage_bps(&self) -> f64 {
        match &self.envelope {
            Some(env) => self.spec.max_slippage_bps.min(env.max_slippage_bps),
            None => self.spec.max_slippage_bps,
        }
    }

    fn envelope_expiry_state(&self, now_ms: i64) -> (bool, bool) {
        let Some(env) = &self.envelope else {
            return (false, false);
        };
        let Ok(exp_dt) = parse_iso_utc(&env.expires_at_utc) else {
            return (true, true);
        };
        let rem_sec = (exp_dt.timestamp_millis() - now_ms) as f64 / 1000.0;
        (
            rem_sec <= PRE_EXPIRY_ENTRY_STOP_SECONDS,
            rem_sec <= PRE_EXPIRY_FLATTEN_SECONDS,
        )
    }

    fn record_ledger_fault(&self, err: &DeepWickError, record: Option<&Value>, now_ms: i64) {
        let msg = truncate_str(&err.to_string(), 300);
        self.ledger_healthy.store(false, Ordering::SeqCst);
        if let Ok(mut guard) = self.ledger_last_error.lock() {
            *guard = Some(msg.clone());
        }
        eprintln!(
            "{}",
            json!({
                "error": msg,
                "event": "ledger_write_failed",
                "failed_record": record,
                "ledger_path": self.ledger_path.display().to_string(),
                "timestamp_utc": utc_iso_str(now_ms),
            })
        );
    }

    fn log_ledger(&self, record: &Value) -> DwResult<()> {
        match append_jsonl(&self.ledger_path, record) {
            Ok(()) => Ok(()),
            Err(err) => {
                self.record_ledger_fault(&err, Some(record), self.clock.now_ms());
                Err(err)
            }
        }
    }

    fn log_ledger_best_effort(&self, record: &Value) -> bool {
        self.log_ledger(record).is_ok()
    }

    fn check_ledger_writable(&self, now_ms: i64) -> DwResult<()> {
        if !self.ledger_healthy.load(Ordering::SeqCst) {
            return Err(DeepWickError::Storage(
                self.ledger_last_error()
                    .unwrap_or_else(|| "ledger write previously failed".to_string()),
            ));
        }
        match verify_jsonl_writable(&self.ledger_path) {
            Ok(()) => Ok(()),
            Err(err) => {
                self.record_ledger_fault(&err, None, now_ms);
                Err(err)
            }
        }
    }

    fn persist_core_all(&self, core: &RunnerCore, now_ms: i64) -> DwResult<Value> {
        let ledger_healthy = self.ledger_healthy.load(Ordering::SeqCst);
        let ledger_err = self.ledger_last_error();
        let ctx = StatusContext {
            now_ms,
            cb_active: core.cb_active,
            cb_reason: core.cb_reason.as_deref(),
            cb_metrics: &core.cb_metrics,
            market_regime: core.market_regime,
            ledger_healthy,
            ledger_last_error: ledger_err.as_deref(),
            reconcile_healthy: core.reconcile_healthy && ledger_healthy,
        };
        persist_all(&self.state_dir, &core.engine, &self.spec, &ctx)
    }

    fn persist_state_only(&self, state: &RuntimeState) {
        let rounded = state.rounded_for_persistence();
        if let Err(err) = atomic_write_json(&self.state_dir.join("state.json"), &rounded, 0o600) {
            eprintln!(
                "{}",
                json!({
                    "error": truncate_str(&err.to_string(), 300),
                    "event": "state_write_failed",
                    "timestamp_utc": utc_iso_str(self.clock.now_ms()),
                })
            );
        }
    }

    pub async fn warmup(&self) -> DwResult<Value> {
        let mut acct_id = String::new();
        let mut eq = 0.0;
        let mut avail = 0.0;
        let mut cancelled_stale_entries = 0_usize;

        if self.mode == ExecutionMode::LiveSmall {
            let priv_cli = self
                .private_client
                .as_ref()
                .ok_or_else(|| DeepWickError::Envelope("missing private_client".to_string()))?;
            let (id, e, a) = priv_cli.verify_account_and_envelope(true).await?;
            acct_id = id;
            eq = e;
            avail = a;
            cancelled_stale_entries = priv_cli.cancel_all_open_orders(true).await?;
            let mut core = self.core.lock().await;
            core.engine.state.armed_entries.clear();
            self.persist_state_only(&core.engine.state);
        }

        let mut all_syms = Vec::with_capacity(self.spec.universe.len() + 1);
        all_syms.push(self.spec.market_ref_symbol.to_string());
        for sym in self.spec.universe {
            if *sym != self.spec.market_ref_symbol {
                all_syms.push((*sym).to_string());
            }
        }

        let insts = self.public_client.fetch_instruments_info(&all_syms).await?;
        if !insts.contains_key(self.spec.market_ref_symbol) {
            return Err(DeepWickError::Envelope(format!(
                "market reference symbol {} missing on Bybit",
                self.spec.market_ref_symbol
            )));
        }
        let tickers = self.public_client.fetch_tickers(&all_syms).await?;
        let mut eligible_alts = 0_usize;
        for sym in self.spec.universe {
            if let (Some(inst), Some(tk)) = (insts.get(*sym), tickers.get(*sym)) {
                let mid = 0.5 * (tk.0 + tk.1);
                let min_usd = (inst.min_order_qty * mid).max(inst.min_notional_usd);
                if min_usd <= self.spec.clip_usd {
                    eligible_alts += 1;
                }
            }
        }
        if eligible_alts < self.spec.min_ready_universe_symbols {
            return Err(DeepWickError::Envelope(format!(
                "eligible universe {eligible_alts} < min {}",
                self.spec.min_ready_universe_symbols
            )));
        }

        let now_ms = self.clock.now_ms();
        let fetch_limit = if self.spec.requires_gbdt_model() {
            1_460
        } else {
            150
        };
        let mut kline_batches = Vec::with_capacity(all_syms.len());
        for sym in &all_syms {
            let bars = self
                .public_client
                .fetch_closed_1m_klines(sym, now_ms, fetch_limit)
                .await?;
            kline_batches.push((sym.clone(), bars));
        }

        let mut core = self.core.lock().await;
        core.engine.instruments = insts;
        for (sym, (bid1, ask1, last_px)) in &tickers {
            core.engine
                .update_ticker(sym, *bid1, *ask1, *last_px, now_ms, true);
        }
        for (sym, bars) in kline_batches {
            for bar in bars {
                core.engine.append_closed_bar(&sym, bar);
            }
        }
        core.engine.rebuild_gbdt_ring_from_bars()?;

        let cb_replayed = core.engine.replay_recent_systemic_cb(now_ms);
        let cb = core.engine.evaluate_systemic_cb(now_ms);
        core.cb_active = cb.active;
        core.cb_reason = cb.reason.clone();
        core.cb_metrics = cb.metrics.clone();
        core.market_regime = core.engine.evaluate_market_regime(now_ms);

        self.check_ledger_writable(now_ms)?;

        if self.mode == ExecutionMode::LiveSmall {
            core.engine.check_day_rollover_and_equity_halts(
                eq,
                avail,
                now_ms,
                Some(self.eff_daily_halt_usd()),
            );
            self.log_ledger(&json!({
                "account_id": acct_id,
                "cancelled_stale_entries": cancelled_stale_entries,
                "cb_active": cb.active,
                "cb_reason": cb.reason,
                "cb_replayed_reason": cb_replayed.as_ref().map(|(_, r)| r.as_str()),
                "cb_replayed_until_utc": cb_replayed.as_ref().map(|(ts, _)| utc_iso_str(*ts)),
                "eligible_alts": eligible_alts,
                "equity_usd": round_n(eq, 4),
                "event": "startup_warmup_ok",
                "market_regime": core.market_regime.regime.as_str(),
                "regime_slot_mult": core.market_regime.slot_mult,
                "timestamp_utc": utc_iso_str(now_ms),
            }))?;
        } else {
            if core.engine.state.shadow_cash_balance_usd <= 0.0 {
                core.engine.state.shadow_cash_balance_usd = if core.engine.state.equity_usd > 0.0 {
                    core.engine.state.equity_usd
                } else {
                    100.0
                };
            }
            let mtm_eq = compute_shadow_mtm_equity(&mut core);
            let avail_shadow = core.engine.state.shadow_cash_balance_usd;
            core.engine.check_day_rollover_and_equity_halts(
                mtm_eq,
                avail_shadow,
                now_ms,
                Some(self.eff_daily_halt_usd()),
            );
            core.shadow_last_mtm_eq = core.engine.state.equity_usd;
        }
        core.engine.state.last_reconcile_ms = now_ms;
        core.reconcile_healthy = self.ledger_healthy.load(Ordering::SeqCst);
        self.persist_core_all(&core, now_ms)
    }

    pub async fn backfill_klines(
        &self,
        symbols: Option<Vec<String>>,
        now_override: Option<i64>,
    ) -> DwResult<usize> {
        let ts_now = now_override.unwrap_or_else(|| self.clock.now_ms());
        let targets = match symbols {
            Some(list) => list,
            None => {
                let core = self.core.lock().await;
                core.engine.symbols_needing_backfill(ts_now)
            }
        };
        if targets.is_empty() {
            return Ok(0);
        }
        let mut total_added = 0_usize;
        let mut failed_symbols = Vec::new();
        let mut first_err: Option<DeepWickError> = None;

        let fetch_limit = if self.spec.requires_gbdt_model() {
            1_460
        } else {
            150
        };
        for sym in &targets {
            match self
                .public_client
                .fetch_closed_1m_klines(sym, ts_now, fetch_limit)
                .await
            {
                Ok(bars) => {
                    let mut core = self.core.lock().await;
                    total_added += core.engine.merge_backfilled_bars(sym, &bars);
                }
                Err(err) => {
                    failed_symbols.push(sym.clone());
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                }
            }
        }

        let (cb_active, cb_reason, cb_replayed) = {
            let mut core = self.core.lock().await;
            let _ = core.engine.rebuild_gbdt_ring_from_bars();
            let replayed = core.engine.replay_recent_systemic_cb(ts_now);
            let cb = core.engine.evaluate_systemic_cb(ts_now);
            core.cb_active = cb.active;
            core.cb_reason = cb.reason.clone();
            core.cb_metrics = cb.metrics.clone();
            core.market_regime = core.engine.evaluate_market_regime(ts_now);
            (cb.active, cb.reason, replayed)
        };
        if !self.log_ledger_best_effort(&json!({
            "bars_added": total_added,
            "cb_active": cb_active,
            "cb_reason": cb_reason,
            "cb_replayed_reason": cb_replayed.as_ref().map(|(_, r)| r.as_str()),
            "cb_replayed_until_utc": cb_replayed.as_ref().map(|(ts, _)| utc_iso_str(*ts)),
            "event": "kline_backfill_completed",
            "failed_symbols": failed_symbols,
            "symbols_count": targets.len(),
            "timestamp_utc": utc_iso_str(ts_now),
        })) {
            let mut core = self.core.lock().await;
            core.reconcile_healthy = false;
            let _ = self.persist_core_all(&core, ts_now);
        }
        if let Some(err) = first_err {
            return Err(err);
        }
        Ok(total_added)
    }

    fn spawn_backfill_if_idle(self: &Arc<Self>, symbols: Option<Vec<String>>) {
        let this = Arc::clone(self);
        tokio::spawn(async move {
            {
                let mut core = this.core.lock().await;
                if this.is_stopped() || core.engine.state.emergency_paused || core.backfill_running
                {
                    return;
                }
                core.backfill_running = true;
            }
            if let Err(err) = this.backfill_klines(symbols, None).await {
                let now_ms = this.clock.now_ms();
                if !this.log_ledger_best_effort(&json!({
                    "error": truncate_str(&err.to_string(), 200),
                    "event": "kline_backfill_error",
                    "timestamp_utc": utc_iso_str(now_ms),
                })) {
                    let mut core = this.core.lock().await;
                    core.reconcile_healthy = false;
                    let _ = this.persist_core_all(&core, now_ms);
                }
            }
            let mut core = this.core.lock().await;
            core.backfill_running = false;
        });
    }

    async fn resolve_exit_meta(
        &self,
        sym: &str,
        now_ms: i64,
    ) -> DwResult<(Option<InstrumentMeta>, f64, f64)> {
        let (cached_inst, cached_tq) = {
            let core = self.core.lock().await;
            (
                core.engine.instruments.get(sym).cloned(),
                core.engine.tickers.get(sym).copied(),
            )
        };
        let inst = match cached_inst {
            Some(i) => Some(i),
            None => {
                let fetched = self
                    .public_client
                    .fetch_instruments_info(&[sym.to_string()])
                    .await?;
                let found = fetched.get(sym).cloned();
                if let Some(ref i) = found {
                    let mut core = self.core.lock().await;
                    core.engine.instruments.insert(sym.to_string(), i.clone());
                }
                found
            }
        };
        if let Some(tq) = cached_tq {
            if tq.is_valid() && (now_ms - tq.updated_ms) <= self.spec.ticker_stale_ms {
                return Ok((inst, tq.bid1, tq.ask1));
            }
        }
        let fetched_tks = self.public_client.fetch_tickers(&[sym.to_string()]).await?;
        if let Some((bid1, ask1, last_px)) = fetched_tks.get(sym).copied() {
            let mut core = self.core.lock().await;
            core.engine
                .update_ticker(sym, bid1, ask1, last_px, now_ms, false);
            return Ok((inst, bid1, ask1));
        }
        if let Some(tq) = cached_tq {
            if tq.is_valid() {
                return Ok((inst, tq.bid1, tq.ask1));
            }
        }
        Ok((inst, 0.0, 0.0))
    }

    async fn ensure_open_position_tracked(
        &self,
        sym: &str,
        pos_snap: &ExchangePosition,
        now_ms: i64,
    ) -> bool {
        if pos_snap.signed_qty <= 0.0 {
            return false;
        }
        let mut core = self.core.lock().await;
        if core.engine.state.open_positions.contains_key(sym) {
            return true;
        }
        let entry_px = if pos_snap.avg_entry_price > 0.0 {
            pos_snap.avg_entry_price
        } else {
            pos_snap.mark_price
        };
        if !(entry_px.is_finite() && entry_px > 0.0) {
            return false;
        }
        let armed_meta = core.engine.state.armed_entries.get(sym).cloned();
        let tp_bps_opt = armed_meta
            .as_ref()
            .filter(|a| a.tp_bps > 0.0)
            .map(|a| a.tp_bps);
        let pos = core.engine.build_open_position_with_tp(
            sym,
            pos_snap.signed_qty,
            entry_px,
            now_ms,
            tp_bps_opt,
        );
        if let Some(armed) = &armed_meta {
            if let Some(score) = armed.gbdt_score {
                let _ = core.engine.record_gbdt_entry_fill(armed.depth_bps, score);
            }
        }
        let log_rec = json!({
            "deadline_utc": utc_iso_str(pos.deadline_ms),
            "depth_bps": armed_meta.as_ref().filter(|a| a.depth_bps > 0.0).map(|a| a.depth_bps),
            "entry_price": pos.entry_price,
            "event": "position_opened",
            "gbdt_score": armed_meta.as_ref().and_then(|a| a.gbdt_score),
            "qty": pos.qty,
            "sl_price": round_n(pos.sl_price, 6),
            "symbol": sym,
            "timestamp_utc": utc_iso_str(now_ms),
            "tp_bps": pos.tp_bps,
            "tp_price": pos.tp_price,
        });
        core.engine.clear_expired_arm_backoff(sym);
        core.engine
            .state
            .open_positions
            .insert(sym.to_string(), pos);
        drop(core);
        let _ = self.log_ledger_best_effort(&log_rec);
        true
    }

    async fn poll_pending_ioc_exit_fills(
        &self,
        priv_cli: &dyn PrivateExecutionApi,
        sym: &str,
        qty_step: f64,
    ) -> DwResult<f64> {
        let oids: Vec<String> = {
            let core = self.core.lock().await;
            core.engine
                .state
                .open_positions
                .get(sym)
                .map(|p| p.exit_order_accounted_qty.keys().cloned().collect())
                .unwrap_or_default()
        };
        let mut applied_total = 0.0;
        for oid in oids {
            let rem_avail = {
                let core = self.core.lock().await;
                core.engine
                    .state
                    .open_positions
                    .get(sym)
                    .map_or(0.0, |p| p.qty + p.unattributed_closed_qty)
            };
            if rem_avail <= 0.0 {
                break;
            }
            let snap = priv_cli.fetch_order_status(sym, &oid).await?;
            let mut core = self.core.lock().await;
            if let Some(pos) = core.engine.state.open_positions.get_mut(sym) {
                applied_total += account_exit_order_fill_on_pos(
                    pos,
                    &ExitFillAccountParams {
                        order_id: &oid,
                        exec_qty: snap.exec_qty,
                        avg_px: snap.avg_price,
                        is_taker: true,
                        qty_step,
                    },
                );
            }
        }
        Ok(applied_total)
    }

    async fn reconcile_closed_positions(
        &self,
        priv_cli: &dyn PrivateExecutionApi,
        ex_positions: &BTreeMap<String, ExchangePosition>,
        ex_tp_by_sym: &BTreeMap<String, Vec<ExchangeOpenOrder>>,
        now_ms: i64,
    ) -> bool {
        let tracked_syms: Vec<String> = {
            let core = self.core.lock().await;
            core.engine.state.open_positions.keys().cloned().collect()
        };
        let mut all_ok = true;
        for sym in tracked_syms {
            let still_open = ex_positions
                .get(&sym)
                .is_some_and(|p| p.signed_qty.abs() > 0.0);
            if still_open {
                continue;
            }
            let res: DwResult<()> = async {
                let (qty_step, mut pos_copy, ticker_last) = {
                    let core = self.core.lock().await;
                    let Some(pos) = core.engine.state.open_positions.get(&sym).cloned() else {
                        return Ok(());
                    };
                    let step = core
                        .engine
                        .instruments
                        .get(&sym)
                        .map_or(1e-8, |i| i.qty_step);
                    let last = core.engine.tickers.get(&sym).map_or(0.0, |t| t.last_px);
                    (step, pos, last)
                };

                if let Some(leftovers) = ex_tp_by_sym.get(&sym) {
                    for o in leftovers {
                        priv_cli.cancel_order(&sym, &o.order_id).await?;
                    }
                }
                let mut close_reason = pos_copy
                    .pending_exit_reason
                    .clone()
                    .unwrap_or_else(|| "external_or_tp".to_string());
                let is_taker_exit = pos_copy.pending_exit_reason.is_some();

                if (pos_copy.qty + pos_copy.unattributed_closed_qty) > 0.0
                    && !pos_copy.exit_order_accounted_qty.is_empty()
                {
                    let oids: Vec<String> =
                        pos_copy.exit_order_accounted_qty.keys().cloned().collect();
                    for oid in oids {
                        if (pos_copy.qty + pos_copy.unattributed_closed_qty) <= 0.0 {
                            break;
                        }
                        let snap = priv_cli.fetch_order_status(&sym, &oid).await?;
                        account_exit_order_fill_on_pos(
                            &mut pos_copy,
                            &ExitFillAccountParams {
                                order_id: &oid,
                                exec_qty: snap.exec_qty,
                                avg_px: snap.avg_price,
                                is_taker: true,
                                qty_step,
                            },
                        );
                    }
                }

                let mut fallback_exit_px = pos_copy.tp_price;
                let mut tp_filled = false;
                let residual_qty = pos_copy.qty + pos_copy.unattributed_closed_qty;
                if residual_qty > 0.0 {
                    if let (true, Some(ref last_oid)) =
                        (is_taker_exit, &pos_copy.last_exit_order_id)
                    {
                        let snap = priv_cli.fetch_order_status(&sym, last_oid).await?;
                        if snap.exec_qty > 0.0 && snap.avg_price > 0.0 {
                            fallback_exit_px = snap.avg_price;
                        } else if ticker_last > 0.0 {
                            fallback_exit_px = ticker_last;
                        }
                    } else if let (false, Some(ref tp_oid)) = (is_taker_exit, &pos_copy.tp_order_id)
                    {
                        let snap = priv_cli.fetch_order_status(&sym, tp_oid).await?;
                        if snap.exec_qty > 0.0 && snap.avg_price > 0.0 {
                            close_reason = "tp_passive_filled".to_string();
                            fallback_exit_px = snap.avg_price;
                            tp_filled = true;
                        } else if ticker_last > 0.0 {
                            fallback_exit_px = ticker_last;
                        }
                    } else if ticker_last > 0.0 {
                        fallback_exit_px = ticker_last;
                    }

                    let exit_fee_rate = if is_taker_exit { 0.00055 } else { 0.0002 };
                    let final_entry_cost = residual_qty * pos_copy.entry_price;
                    let final_exit_notional = residual_qty * fallback_exit_px;
                    let final_fee = final_entry_cost * 0.0002 + final_exit_notional * exit_fee_rate;
                    pos_copy.cum_closed_qty += residual_qty;
                    pos_copy.cum_entry_cost_closed_usd += final_entry_cost;
                    pos_copy.cum_exit_notional_usd += final_exit_notional;
                    pos_copy.cum_exit_fee_usd += final_fee;
                    pos_copy.qty = 0.0;
                    pos_copy.unattributed_closed_qty = 0.0;
                }

                let total_closed_qty = pos_copy.cum_closed_qty;
                let total_entry_cost = pos_copy.cum_entry_cost_closed_usd;
                let total_exit_notional = pos_copy.cum_exit_notional_usd;
                let total_fee = pos_copy.cum_exit_fee_usd;
                let eff_exit_px = if total_closed_qty > 0.0 {
                    total_exit_notional / total_closed_qty
                } else {
                    fallback_exit_px
                };
                let est_net = (total_exit_notional - total_entry_cost) - total_fee;
                let total_vol = total_entry_cost + total_exit_notional;

                {
                    let mut core = self.core.lock().await;
                    match pos_copy.pending_exit_reason.as_deref() {
                        Some("catastrophic_sl") => core.engine.state.sl_hits += 1,
                        Some("ttl_60m") => core.engine.state.ttl_hits += 1,
                        _ if tp_filled => core.engine.state.tp_hits += 1,
                        _ => {}
                    }
                    core.engine.state.total_trades += 1;
                    if est_net > 0.0 {
                        core.engine.state.win_trades += 1;
                    }
                    core.engine.state.cumulative_volume_usd += total_vol;
                    core.engine.state.cumulative_realized_pnl_usd += est_net;
                    core.engine.state.symbol_cooldown_until_ms.insert(
                        sym.clone(),
                        now_ms + self.spec.symbol_cooldown_seconds * 1000,
                    );
                    core.engine.state.open_positions.remove(&sym);
                }

                let _ = self.log_ledger_best_effort(&json!({
                    "entry_price": pos_copy.entry_price,
                    "est_net_usd": round_n(est_net, 4),
                    "event": "position_closed",
                    "exit_price": round_n(eff_exit_px, 8),
                    "hold_sec": ((now_ms - pos_copy.opened_at_ms) / 1000).max(0),
                    "qty": total_closed_qty,
                    "reason": close_reason,
                    "symbol": sym,
                    "timestamp_utc": utc_iso_str(now_ms),
                    "volume_usd": round_n(total_vol, 4),
                }));
                Ok(())
            }
            .await;

            if let Err(err) = res {
                all_ok = false;
                let mut core = self.core.lock().await;
                core.reconcile_healthy = false;
                drop(core);
                let _ = self.log_ledger_best_effort(&json!({
                    "error": truncate_str(&err.to_string(), 200),
                    "event": "symbol_reconcile_error",
                    "phase": "closed_position",
                    "symbol": sym,
                    "timestamp_utc": utc_iso_str(now_ms),
                }));
            }
        }
        all_ok
    }

    async fn submit_chunked_ioc_exit_with_tracking(
        &self,
        priv_cli: &dyn PrivateExecutionApi,
        req: &ChunkedExitParams<'_>,
    ) -> DwResult<usize> {
        let slip = self.eff_max_slippage_bps() * 1e-4;
        let cap_ref_px = req.bid1.max(req.ask1) * (1.0 + slip) + req.inst.tick_size;
        let chunks =
            slice_qty_for_order_cap(req.qty, cap_ref_px, req.inst, self.eff_max_order_usd())?;
        let mut count = 0_usize;
        for (idx, ch_qty) in chunks.into_iter().enumerate() {
            let sym_prefix: String = req.sym.chars().take(5).collect();
            let tag_prefix: String = req.link_tag.chars().take(3).collect();
            let link_id =
                unique_link_id(EXIT_LINK_PREFIX, &format!("{tag_prefix}{idx}{sym_prefix}"))?;
            let snap = priv_cli
                .place_ioc_reduce_only(&IocExitOrderRequest {
                    symbol: req.sym,
                    side: req.side,
                    qty: ch_qty,
                    bid1: req.bid1,
                    ask1: req.ask1,
                    inst: req.inst,
                    order_link_id: &link_id,
                    nav_usd: req.nav_usd,
                })
                .await?;
            count += 1;
            if req.track_on_open_position {
                let mut core = self.core.lock().await;
                if let Some(pos) = core.engine.state.open_positions.get_mut(req.sym) {
                    pos.last_exit_order_id = Some(snap.order_id.clone());
                    account_exit_order_fill_on_pos(
                        pos,
                        &ExitFillAccountParams {
                            order_id: &snap.order_id,
                            exec_qty: snap.exec_qty,
                            avg_px: snap.avg_price,
                            is_taker: true,
                            qty_step: req.inst.qty_step,
                        },
                    );
                }
                self.persist_state_only(&core.engine.state);
            }
            let mut ev = json!({
                "avg_price": snap.avg_price,
                "event": req.ledger_event,
                "exec_qty": snap.exec_qty,
                "order_id": snap.order_id,
                "reason": req.reason,
                "status": snap.status,
                "symbol": req.sym,
                "timestamp_utc": utc_iso_str(req.now_ms),
            });
            if let Some(extra_side) = req.log_side {
                ev["side"] = json!(extra_side);
            }
            if let Some(cancelled) = req.log_cancelled_open_orders {
                ev["cancelled_open_orders"] = json!(cancelled);
            }
            let _ = self.log_ledger_best_effort(&ev);
        }
        Ok(count)
    }

    pub async fn reconcile_live_once(&self, now_ms: i64) -> DwResult<()> {
        let priv_cli = self
            .private_client
            .as_ref()
            .ok_or_else(|| DeepWickError::Envelope("missing private_client".to_string()))?;

        let (wallet_ok, eq, mut day_halted, mut emerg_paused) =
            match priv_cli.fetch_wallet_equity().await {
                Ok((live_eq, avail)) => {
                    let mut core = self.core.lock().await;
                    let (dh, ep) = core.engine.check_day_rollover_and_equity_halts(
                        live_eq,
                        avail,
                        now_ms,
                        Some(self.eff_daily_halt_usd()),
                    );
                    (true, live_eq, dh, ep)
                }
                Err(wallet_exc) => {
                    let fallback_eq = {
                        let mut core = self.core.lock().await;
                        core.reconcile_healthy = false;
                        if core.engine.state.equity_usd > 0.0 {
                            core.engine.state.equity_usd
                        } else {
                            self.envelope.as_ref().map_or(100.0, |e| e.max_nav_usd)
                        }
                    };
                    let ep = {
                        let core = self.core.lock().await;
                        core.engine.state.emergency_paused
                    };
                    let _ = self.log_ledger_best_effort(&json!({
                        "error": truncate_str(&wallet_exc.to_string(), 200),
                        "event": "wallet_equity_query_error",
                        "timestamp_utc": utc_iso_str(now_ms),
                    }));
                    (false, fallback_eq, true, ep)
                }
            };

        let (env_block_entries, env_force_flatten) = self.envelope_expiry_state(now_ms);
        let (cb_active, cb_reason, _cb_metrics, ws_stale) = {
            let mut core = self.core.lock().await;
            let _ = core.engine.flush_gbdt_grace(now_ms);
            let cb = core.engine.evaluate_systemic_cb(now_ms);
            core.cb_active = cb.active;
            core.cb_reason = cb.reason.clone();
            core.cb_metrics = cb.metrics.clone();
            core.market_regime = core.engine.evaluate_market_regime(now_ms);
            if env_force_flatten && !core.engine.state.emergency_paused {
                core.engine.state.emergency_paused = true;
                core.engine.state.emergency_pause_reason =
                    Some("envelope_pre_expiry_winddown".to_string());
                core.engine.state.day_new_entry_halted = true;
                core.engine.state.day_halt_reason =
                    Some("envelope_pre_expiry_winddown".to_string());
                emerg_paused = true;
                day_halted = true;
            }
            let stale = core.engine.state.ws_last_msg_ms <= 0
                || (now_ms - core.engine.state.ws_last_msg_ms) > self.spec.ws_stale_ms;
            (cb.active, cb.reason, cb.metrics, stale)
        };

        let mut ex_positions = priv_cli.fetch_open_positions().await?;
        let mut ex_orders = priv_cli.fetch_open_orders(None).await?;
        let mut reconcile_clean = wallet_ok;

        if emerg_paused {
            let cancelled = priv_cli.cancel_all_open_orders(false).await?;
            {
                let mut core = self.core.lock().await;
                core.engine.state.armed_entries.clear();
            }
            ex_positions = priv_cli.fetch_open_positions().await?;
            for (sym, pos_snap) in &ex_positions {
                if pos_snap.signed_qty > 0.0 {
                    self.ensure_open_position_tracked(sym, pos_snap, now_ms)
                        .await;
                }
            }
            let mut submitted_any = false;
            for (sym, pos_snap) in &ex_positions {
                let sym_res: DwResult<()> = async {
                    let (inst_opt, bid1, ask1) = self.resolve_exit_meta(sym, now_ms).await?;
                    let Some(inst) = inst_opt else {
                        return Ok(());
                    };
                    if bid1 <= 0.0 || ask1 <= 0.0 {
                        return Ok(());
                    }
                    let side = if pos_snap.signed_qty > 0.0 {
                        "Sell"
                    } else {
                        "Buy"
                    };
                    let (has_tracked, tp_oid_opt, emg_reason) = {
                        let mut core = self.core.lock().await;
                        let rsn = core
                            .engine
                            .state
                            .emergency_pause_reason
                            .clone()
                            .unwrap_or_else(|| "emergency_flatten".to_string());
                        if pos_snap.signed_qty > 0.0 {
                            if let Some(pos) = core.engine.state.open_positions.get_mut(sym) {
                                if pos.pending_exit_reason.is_none() {
                                    pos.pending_exit_reason = Some(rsn.clone());
                                }
                                let tp = pos.tp_order_id.take();
                                (true, tp, rsn)
                            } else {
                                (false, None, rsn)
                            }
                        } else {
                            (false, None, rsn)
                        }
                    };
                    if let (true, Some(tp_oid)) = (has_tracked, tp_oid_opt) {
                        let tp_snap = priv_cli.fetch_order_status(sym, &tp_oid).await?;
                        if tp_snap.exec_qty > 0.0 && tp_snap.avg_price > 0.0 {
                            let mut core = self.core.lock().await;
                            if let Some(pos) = core.engine.state.open_positions.get_mut(sym) {
                                account_exit_order_fill_on_pos(
                                    pos,
                                    &ExitFillAccountParams {
                                        order_id: &tp_oid,
                                        exec_qty: tp_snap.exec_qty,
                                        avg_px: tp_snap.avg_price,
                                        is_taker: false,
                                        qty_step: inst.qty_step,
                                    },
                                );
                            }
                        }
                    }
                    let submitted = self
                        .submit_chunked_ioc_exit_with_tracking(
                            priv_cli.as_ref(),
                            &ChunkedExitParams {
                                sym,
                                side,
                                qty: pos_snap.signed_qty.abs(),
                                bid1,
                                ask1,
                                inst: &inst,
                                link_tag: "emg",
                                nav_usd: eq,
                                now_ms,
                                track_on_open_position: has_tracked,
                                ledger_event: "emergency_flatten_order",
                                reason: &emg_reason,
                                log_side: Some(side),
                                log_cancelled_open_orders: Some(cancelled),
                            },
                        )
                        .await?;
                    if submitted > 0 {
                        submitted_any = true;
                    }
                    Ok(())
                }
                .await;

                if let Err(err) = sym_res {
                    reconcile_clean = false;
                    let mut core = self.core.lock().await;
                    core.reconcile_healthy = false;
                    drop(core);
                    let _ = self.log_ledger_best_effort(&json!({
                        "error": truncate_str(&err.to_string(), 200),
                        "event": "symbol_reconcile_error",
                        "phase": "emergency_flatten",
                        "symbol": sym,
                        "timestamp_utc": utc_iso_str(now_ms),
                    }));
                }
            }
            if submitted_any {
                ex_positions = priv_cli.fetch_open_positions().await?;
            }
            let empty_tps = BTreeMap::new();
            if !self
                .reconcile_closed_positions(priv_cli.as_ref(), &ex_positions, &empty_tps, now_ms)
                .await
            {
                reconcile_clean = false;
            }
            for (sym, pos_snap) in &ex_positions {
                if pos_snap.signed_qty <= 0.0 {
                    continue;
                }
                let maybe_step = {
                    let core = self.core.lock().await;
                    match (
                        core.engine.state.open_positions.get(sym),
                        core.engine.instruments.get(sym),
                    ) {
                        (Some(p), Some(inst))
                            if pos_snap.signed_qty < p.qty - inst.qty_step * 0.5 =>
                        {
                            Some(inst.qty_step)
                        }
                        _ => None,
                    }
                };
                if let Some(step) = maybe_step {
                    if let Err(err) = self
                        .poll_pending_ioc_exit_fills(priv_cli.as_ref(), sym, step)
                        .await
                    {
                        reconcile_clean = false;
                        let mut core = self.core.lock().await;
                        core.reconcile_healthy = false;
                        drop(core);
                        let _ = self.log_ledger_best_effort(&json!({
                            "error": truncate_str(&err.to_string(), 200),
                            "event": "symbol_reconcile_error",
                            "phase": "emergency_poll_exit",
                            "symbol": sym,
                            "timestamp_utc": utc_iso_str(now_ms),
                        }));
                    }
                    let mut core = self.core.lock().await;
                    if let Some(p) = core.engine.state.open_positions.get_mut(sym) {
                        if pos_snap.signed_qty < p.qty - step * 0.5 {
                            p.unattributed_closed_qty += p.qty - pos_snap.signed_qty;
                            p.qty = pos_snap.signed_qty;
                        }
                    }
                }
            }
            let ledger_ok = self.check_ledger_writable(now_ms).is_ok();
            let mut core = self.core.lock().await;
            if reconcile_clean && ledger_ok {
                core.engine.state.last_reconcile_ms = now_ms;
                core.reconcile_healthy = true;
            } else if !ledger_ok {
                core.reconcile_healthy = false;
            }
            self.persist_core_all(&core, now_ms)?;
            return Ok(());
        }

        let ledger_ok = self.check_ledger_writable(now_ms).is_ok();
        let nav_out_of_bounds = eq < self.spec.min_nav_usd
            || self.envelope.as_ref().is_some_and(|e| eq > e.max_nav_usd);
        if day_halted
            || cb_active
            || ws_stale
            || env_block_entries
            || nav_out_of_bounds
            || !ledger_ok
        {
            let has_armed = {
                let core = self.core.lock().await;
                !core.engine.state.armed_entries.is_empty()
            };
            let has_ex_entry = ex_orders
                .iter()
                .any(|o| !o.reduce_only || o.order_link_id.starts_with(ENTRY_LINK_PREFIX));
            if has_armed || has_ex_entry {
                let cancelled = priv_cli.cancel_all_open_orders(true).await?;
                ex_positions = priv_cli.fetch_open_positions().await?;
                ex_orders = priv_cli.fetch_open_orders(None).await?;
                let ex_by_link_guard: BTreeMap<String, String> = ex_orders
                    .iter()
                    .filter(|o| !o.order_link_id.is_empty())
                    .map(|o| (o.order_link_id.clone(), o.order_id.clone()))
                    .collect();
                let armed_list: Vec<ArmedEntryOrder> = {
                    let core = self.core.lock().await;
                    core.engine.state.armed_entries.values().cloned().collect()
                };
                for mut armed in armed_list {
                    let sym = armed.symbol.clone();
                    let g_res: DwResult<()> = async {
                        if armed.order_id.is_empty() {
                            if let Some(found_id) = ex_by_link_guard.get(&armed.order_link_id) {
                                armed.order_id = found_id.clone();
                                let mut core = self.core.lock().await;
                                if let Some(entry) = core.engine.state.armed_entries.get_mut(&sym) {
                                    entry.order_id = found_id.clone();
                                }
                            }
                        }
                        if let Some(pos_snap) = ex_positions.get(&sym) {
                            if pos_snap.signed_qty.abs() > 0.0 {
                                if pos_snap.signed_qty > 0.0 {
                                    self.ensure_open_position_tracked(&sym, pos_snap, now_ms)
                                        .await;
                                }
                                let mut core = self.core.lock().await;
                                core.engine.state.armed_entries.remove(&sym);
                                return Ok(());
                            }
                        }
                        if !armed.order_id.is_empty() {
                            let snap = priv_cli.fetch_order_status(&sym, &armed.order_id).await?;
                            if snap.exec_qty <= 0.0
                                && matches!(
                                    snap.status.as_str(),
                                    "Cancelled" | "Rejected" | "Deactivated"
                                )
                            {
                                let mut core = self.core.lock().await;
                                core.engine.state.armed_entries.remove(&sym);
                            }
                        } else if !armed.order_link_id.is_empty() {
                            let snap = priv_cli
                                .fetch_order_status_by_link_id(&sym, &armed.order_link_id)
                                .await?;
                            if !snap.order_id.is_empty() {
                                let mut core = self.core.lock().await;
                                if let Some(entry) = core.engine.state.armed_entries.get_mut(&sym) {
                                    entry.order_id = snap.order_id.clone();
                                }
                            }
                            if snap.exec_qty <= 0.0
                                && matches!(
                                    snap.status.as_str(),
                                    "Cancelled" | "Rejected" | "Deactivated" | "NotFound"
                                )
                            {
                                let mut core = self.core.lock().await;
                                core.engine.state.armed_entries.remove(&sym);
                            }
                        }
                        Ok(())
                    }
                    .await;
                    if let Err(err) = g_res {
                        reconcile_clean = false;
                        let mut core = self.core.lock().await;
                        core.reconcile_healthy = false;
                        drop(core);
                        let _ = self.log_ledger_best_effort(&json!({
                            "error": truncate_str(&err.to_string(), 200),
                            "event": "symbol_reconcile_error",
                            "phase": "guard_entry",
                            "symbol": sym,
                            "timestamp_utc": utc_iso_str(now_ms),
                        }));
                    }
                }
                let _ = self.log_ledger_best_effort(&json!({
                    "cancelled_count": cancelled,
                    "cb_active": cb_active,
                    "cb_reason": cb_reason,
                    "day_halted": day_halted,
                    "env_block_entries": env_block_entries,
                    "event": "entries_cancelled_guard",
                    "ledger_healthy": ledger_ok,
                    "timestamp_utc": utc_iso_str(now_ms),
                    "ws_stale": ws_stale,
                }));
            }
        }

        let mut ex_order_by_id: BTreeMap<String, ExchangeOpenOrder> = ex_orders
            .iter()
            .filter(|o| !o.order_id.is_empty())
            .map(|o| (o.order_id.clone(), o.clone()))
            .collect();
        let ex_order_by_link: BTreeMap<String, String> = ex_orders
            .iter()
            .filter(|o| !o.order_link_id.is_empty())
            .map(|o| (o.order_link_id.clone(), o.order_id.clone()))
            .collect();

        let armed_list: Vec<ArmedEntryOrder> = {
            let core = self.core.lock().await;
            core.engine.state.armed_entries.values().cloned().collect()
        };
        let mut need_pos_refresh = false;
        for mut armed in armed_list {
            let sym = armed.symbol.clone();
            let a_res: DwResult<()> = async {
                if armed.order_id.is_empty() {
                    if let Some(found_id) = ex_order_by_link.get(&armed.order_link_id) {
                        armed.order_id = found_id.clone();
                        let mut core = self.core.lock().await;
                        if let Some(entry) = core.engine.state.armed_entries.get_mut(&sym) {
                            entry.order_id = found_id.clone();
                        }
                    }
                }
                let in_ex_pos = ex_positions
                    .get(&sym)
                    .is_some_and(|p| p.signed_qty.abs() > 0.0);
                let expired = now_ms >= armed.expires_at_ms;
                let still_open =
                    !armed.order_id.is_empty() && ex_order_by_id.contains_key(&armed.order_id);
                if in_ex_pos {
                    if let Some(pos_snap) = ex_positions.get(&sym) {
                        if pos_snap.signed_qty > 0.0 {
                            self.ensure_open_position_tracked(&sym, pos_snap, now_ms)
                                .await;
                        }
                    }
                    if still_open {
                        priv_cli.cancel_order(&sym, &armed.order_id).await?;
                        ex_order_by_id.remove(&armed.order_id);
                        need_pos_refresh = true;
                    }
                    let mut core = self.core.lock().await;
                    core.engine.state.armed_entries.remove(&sym);
                } else if expired || !still_open {
                    if still_open {
                        priv_cli.cancel_order(&sym, &armed.order_id).await?;
                        ex_order_by_id.remove(&armed.order_id);
                    }
                    let snap = if !armed.order_id.is_empty() {
                        priv_cli.fetch_order_status(&sym, &armed.order_id).await?
                    } else {
                        let s = priv_cli
                            .fetch_order_status_by_link_id(&sym, &armed.order_link_id)
                            .await?;
                        if !s.order_id.is_empty() {
                            armed.order_id = s.order_id.clone();
                            {
                                let mut core = self.core.lock().await;
                                if let Some(entry) = core.engine.state.armed_entries.get_mut(&sym) {
                                    entry.order_id = s.order_id.clone();
                                }
                            }
                            if expired && matches!(s.status.as_str(), "New" | "Untriggered") {
                                priv_cli.cancel_order(&sym, &s.order_id).await?;
                                priv_cli.fetch_order_status(&sym, &s.order_id).await?
                            } else {
                                s
                            }
                        } else {
                            s
                        }
                    };
                    if snap.exec_qty > 0.0
                        || matches!(snap.status.as_str(), "Filled" | "PartiallyFilled")
                    {
                        need_pos_refresh = true;
                    } else if matches!(
                        snap.status.as_str(),
                        "Cancelled" | "Rejected" | "Deactivated" | "NotFound"
                    ) {
                        let arm_cooldown_until = {
                            let mut core = self.core.lock().await;
                            core.engine.state.armed_entries.remove(&sym);
                            if expired {
                                core.engine.record_expired_arm(&sym, now_ms)
                            } else {
                                None
                            }
                        };
                        if expired {
                            let _ = self.log_ledger_best_effort(&json!({
                                "arm_cooldown_until_utc": arm_cooldown_until.map(utc_iso_str),
                                "event": "entry_quote_expired",
                                "limit_price": armed.limit_price,
                                "order_id": armed.order_id,
                                "symbol": sym,
                                "timestamp_utc": utc_iso_str(now_ms),
                            }));
                        }
                    } else {
                        need_pos_refresh = true;
                    }
                }
                Ok(())
            }
            .await;

            if let Err(err) = a_res {
                reconcile_clean = false;
                let mut core = self.core.lock().await;
                core.reconcile_healthy = false;
                drop(core);
                let _ = self.log_ledger_best_effort(&json!({
                    "error": truncate_str(&err.to_string(), 200),
                    "event": "symbol_reconcile_error",
                    "phase": "armed_entry",
                    "symbol": sym,
                    "timestamp_utc": utc_iso_str(now_ms),
                }));
            }
        }

        if need_pos_refresh {
            match priv_cli.fetch_open_positions().await {
                Ok(refreshed) => ex_positions = refreshed,
                Err(err) => {
                    reconcile_clean = false;
                    let mut core = self.core.lock().await;
                    core.reconcile_healthy = false;
                    drop(core);
                    let _ = self.log_ledger_best_effort(&json!({
                        "error": truncate_str(&err.to_string(), 200),
                        "event": "symbol_reconcile_error",
                        "phase": "refresh_positions",
                        "symbol": "*",
                        "timestamp_utc": utc_iso_str(now_ms),
                    }));
                }
            }
            let armed_syms: Vec<String> = {
                let core = self.core.lock().await;
                core.engine.state.armed_entries.keys().cloned().collect()
            };
            for sym in armed_syms {
                if let Some(pos_snap) = ex_positions.get(&sym) {
                    if pos_snap.signed_qty.abs() > 0.0 {
                        if pos_snap.signed_qty > 0.0 {
                            self.ensure_open_position_tracked(&sym, pos_snap, now_ms)
                                .await;
                        }
                        let mut core = self.core.lock().await;
                        core.engine.state.armed_entries.remove(&sym);
                    }
                }
            }
        }

        for (sym, pos_snap) in &ex_positions {
            if pos_snap.signed_qty > 0.0 {
                self.ensure_open_position_tracked(sym, pos_snap, now_ms)
                    .await;
            }
        }

        let (tracked_entry_ids, tracked_entry_links): (BTreeSet<String>, BTreeSet<String>) = {
            let core = self.core.lock().await;
            let ids = core
                .engine
                .state
                .armed_entries
                .values()
                .filter(|o| !o.order_id.is_empty())
                .map(|o| o.order_id.clone())
                .collect();
            let links = core
                .engine
                .state
                .armed_entries
                .values()
                .filter(|o| !o.order_link_id.is_empty())
                .map(|o| o.order_link_id.clone())
                .collect();
            (ids, links)
        };
        let orphan_entries: Vec<(String, String)> = ex_order_by_id
            .iter()
            .filter(|(oid, o)| {
                o.order_link_id.starts_with(ENTRY_LINK_PREFIX)
                    && !tracked_entry_ids.contains(*oid)
                    && !tracked_entry_links.contains(&o.order_link_id)
            })
            .map(|(oid, o)| (oid.clone(), o.symbol.clone()))
            .collect();
        for (oid, sym) in orphan_entries {
            match priv_cli.cancel_order(&sym, &oid).await {
                Ok(_) => {
                    ex_order_by_id.remove(&oid);
                }
                Err(err) => {
                    reconcile_clean = false;
                    let mut core = self.core.lock().await;
                    core.reconcile_healthy = false;
                    drop(core);
                    let _ = self.log_ledger_best_effort(&json!({
                        "error": truncate_str(&err.to_string(), 200),
                        "event": "symbol_reconcile_error",
                        "phase": "orphan_entry",
                        "symbol": sym,
                        "timestamp_utc": utc_iso_str(now_ms),
                    }));
                }
            }
        }

        let mut ex_tp_by_sym: BTreeMap<String, Vec<ExchangeOpenOrder>> = BTreeMap::new();
        for o in ex_order_by_id.values() {
            if o.reduce_only && o.side == "Sell" {
                ex_tp_by_sym
                    .entry(o.symbol.clone())
                    .or_default()
                    .push(o.clone());
            }
        }

        if !self
            .reconcile_closed_positions(priv_cli.as_ref(), &ex_positions, &ex_tp_by_sym, now_ms)
            .await
        {
            reconcile_clean = false;
        }

        let short_syms: BTreeSet<String> = ex_positions
            .iter()
            .filter(|(_, p)| p.signed_qty < 0.0)
            .map(|(s, _)| s.clone())
            .collect();
        {
            let mut core = self.core.lock().await;
            core.unsettled_short_symbols = short_syms;
        }

        let mut short_flatten_attempted = false;
        for (sym, pos_snap) in &ex_positions {
            let p_res: DwResult<()> = async {
                let (inst_opt, bid1, ask1) = self.resolve_exit_meta(sym, now_ms).await?;
                let Some(inst) = inst_opt else {
                    return Ok(());
                };
                if pos_snap.signed_qty < 0.0 {
                    if bid1 > 0.0 && ask1 > 0.0 {
                        short_flatten_attempted = true;
                        self.submit_chunked_ioc_exit_with_tracking(
                            priv_cli.as_ref(),
                            &ChunkedExitParams {
                                sym,
                                side: "Buy",
                                qty: pos_snap.signed_qty.abs(),
                                bid1,
                                ask1,
                                inst: &inst,
                                link_tag: "sht",
                                nav_usd: eq,
                                now_ms,
                                track_on_open_position: false,
                                ledger_event: "unexpected_short_flatten_order",
                                reason: "unexpected_short",
                                log_side: Some("Buy"),
                                log_cancelled_open_orders: None,
                            },
                        )
                        .await?;
                    }
                    return Ok(());
                }

                let entry_px = if pos_snap.avg_entry_price > 0.0 {
                    pos_snap.avg_entry_price
                } else {
                    pos_snap.mark_price
                };
                if !self
                    .ensure_open_position_tracked(sym, pos_snap, now_ms)
                    .await
                {
                    return Ok(());
                }

                let has_exit_orders = {
                    let core = self.core.lock().await;
                    core.engine.state.open_positions.get(sym).is_some_and(|p| {
                        !p.exit_order_accounted_qty.is_empty()
                            && (p.qty + p.unattributed_closed_qty) > 0.0
                    })
                };
                if has_exit_orders {
                    self.poll_pending_ioc_exit_fills(priv_cli.as_ref(), sym, inst.qty_step)
                        .await?;
                }

                let qty_mismatch = {
                    let core = self.core.lock().await;
                    core.engine.state.open_positions.get(sym).map(|p| {
                        (
                            (pos_snap.signed_qty - p.qty).abs() > inst.qty_step * 0.5,
                            pos_snap.signed_qty < p.qty,
                            p.qty,
                            p.pending_exit_reason.is_some()
                                || !p.exit_order_accounted_qty.is_empty(),
                            p.tp_order_id.clone(),
                        )
                    })
                };
                if let Some((true, shrank, old_qty, has_ioc_exit, tp_oid_opt)) = qty_mismatch {
                    if shrank {
                        let delta_closed = old_qty - pos_snap.signed_qty;
                        let mut tp_part_px = None;
                        if !has_ioc_exit {
                            if let Some(tp_oid) = tp_oid_opt {
                                let snap = priv_cli.fetch_order_status(sym, &tp_oid).await?;
                                if snap.exec_qty > 0.0 && snap.avg_price > 0.0 {
                                    tp_part_px = Some(snap.avg_price);
                                }
                            }
                        }
                        let mut core = self.core.lock().await;
                        if let Some(pos) = core.engine.state.open_positions.get_mut(sym) {
                            if let Some(avg_part) = tp_part_px {
                                let part_entry = delta_closed * pos.entry_price;
                                let part_exit = delta_closed * avg_part;
                                let part_fee = part_entry * 0.0002 + part_exit * 0.0002;
                                pos.cum_closed_qty += delta_closed;
                                pos.cum_entry_cost_closed_usd += part_entry;
                                pos.cum_exit_notional_usd += part_exit;
                                pos.cum_exit_fee_usd += part_fee;
                            } else {
                                pos.unattributed_closed_qty += delta_closed;
                            }
                            pos.qty = pos_snap.signed_qty;
                        }
                    } else if !has_ioc_exit {
                        let mut core = self.core.lock().await;
                        if let Some(pos) = core.engine.state.open_positions.get_mut(sym) {
                            pos.qty = pos_snap.signed_qty;
                        }
                    }
                    {
                        let mut core = self.core.lock().await;
                        if let Some(pos) = core.engine.state.open_positions.get_mut(sym) {
                            let eff_tp_bps = if pos.tp_bps > 0.0 {
                                pos.tp_bps
                            } else {
                                self.spec.tp_bps
                            };
                            pos.entry_price = entry_px;
                            pos.tp_price =
                                quantize_up(entry_px * (1.0 + eff_tp_bps * 1e-4), inst.tick_size);
                            pos.sl_price = entry_px * (1.0 - self.spec.catastrophic_sl_bps * 1e-4);
                            pos.tp_order_id = None;
                        }
                    }
                    if let Some(tps) = ex_tp_by_sym.get(sym) {
                        for tp_o in tps {
                            priv_cli.cancel_order(sym, &tp_o.order_id).await?;
                        }
                    }
                    ex_tp_by_sym.insert(sym.clone(), Vec::new());
                }

                let (pos_qty, exit_reason, tracked_tp_id) = {
                    let core = self.core.lock().await;
                    let Some(pos) = core.engine.state.open_positions.get(sym) else {
                        return Ok(());
                    };
                    if pos.qty <= 0.0 {
                        return Ok(());
                    }
                    let reason = pos.pending_exit_reason.clone().or_else(|| {
                        core.engine
                            .evaluate_position_exit(
                                pos,
                                now_ms,
                                (bid1 > 0.0).then_some(bid1),
                                (pos_snap.mark_price > 0.0).then_some(pos_snap.mark_price),
                            )
                            .map(str::to_string)
                    });
                    (pos.qty, reason, pos.tp_order_id.clone())
                };
                if pos_qty <= 0.0 {
                    return Ok(());
                }

                if let Some(reason) = exit_reason {
                    {
                        let mut core = self.core.lock().await;
                        if let Some(pos) = core.engine.state.open_positions.get_mut(sym) {
                            pos.pending_exit_reason = Some(reason.clone());
                        }
                    }
                    let mut tp_ids_to_reconcile = Vec::new();
                    if let Some(tps) = ex_tp_by_sym.get(sym) {
                        for tp_o in tps {
                            priv_cli.cancel_order(sym, &tp_o.order_id).await?;
                            if !tp_ids_to_reconcile.contains(&tp_o.order_id) {
                                tp_ids_to_reconcile.push(tp_o.order_id.clone());
                            }
                        }
                    }
                    if let Some(tid) = tracked_tp_id {
                        if !tp_ids_to_reconcile.contains(&tid) {
                            tp_ids_to_reconcile.push(tid);
                        }
                    }
                    for tid in tp_ids_to_reconcile {
                        let tp_snap = priv_cli.fetch_order_status(sym, &tid).await?;
                        if tp_snap.exec_qty > 0.0 && tp_snap.avg_price > 0.0 {
                            let mut core = self.core.lock().await;
                            if let Some(pos) = core.engine.state.open_positions.get_mut(sym) {
                                account_exit_order_fill_on_pos(
                                    pos,
                                    &ExitFillAccountParams {
                                        order_id: &tid,
                                        exec_qty: tp_snap.exec_qty,
                                        avg_px: tp_snap.avg_price,
                                        is_taker: false,
                                        qty_step: inst.qty_step,
                                    },
                                );
                            }
                        }
                    }
                    let rem_qty = {
                        let mut core = self.core.lock().await;
                        if let Some(pos) = core.engine.state.open_positions.get_mut(sym) {
                            pos.tp_order_id = None;
                            pos.qty
                        } else {
                            0.0
                        }
                    };
                    if rem_qty <= 0.0 || bid1 <= 0.0 || ask1 <= 0.0 {
                        return Ok(());
                    }
                    let tag: String = reason.chars().take(3).collect();
                    self.submit_chunked_ioc_exit_with_tracking(
                        priv_cli.as_ref(),
                        &ChunkedExitParams {
                            sym,
                            side: "Sell",
                            qty: rem_qty,
                            bid1,
                            ask1,
                            inst: &inst,
                            link_tag: &tag,
                            nav_usd: eq,
                            now_ms,
                            track_on_open_position: true,
                            ledger_event: "position_exit_submitted",
                            reason: &reason,
                            log_side: None,
                            log_cancelled_open_orders: None,
                        },
                    )
                    .await?;
                    return Ok(());
                }

                let (pos_tp_price, cur_pos_qty, tracked_tp_price) = {
                    let mut core = self.core.lock().await;
                    let Some(pos) = core.engine.state.open_positions.get_mut(sym) else {
                        return Ok(());
                    };
                    if self.spec.requires_gbdt_model()
                        && (now_ms - pos.opened_at_ms) >= GBDT_TP_DECAY_AFTER_MS
                    {
                        let decayed_raw =
                            pos.entry_price * (1.0 + GBDT_TP_DECAY_TARGET_BPS * 1e-4);
                        let decayed_px = quantize_up(decayed_raw, inst.tick_size);
                        if decayed_px > 0.0 && decayed_px < pos.tp_price {
                            pos.tp_price = decayed_px;
                            pos.tp_bps = GBDT_TP_DECAY_TARGET_BPS;
                        }
                    }
                    (pos.tp_price, pos.qty, pos.tp_order_price)
                };
                let eff_tp_px = if ask1 > 0.0 {
                    pos_tp_price.max(quantize_up(ask1, inst.tick_size))
                } else {
                    pos_tp_price
                };
                let max_tp_qty = quantize_down(self.eff_max_order_usd() / eff_tp_px, inst.qty_step);
                let target_tp_raw = if max_tp_qty > 0.0 {
                    cur_pos_qty.min(max_tp_qty)
                } else {
                    cur_pos_qty
                };
                let target_tp_qty = quantize_down(target_tp_raw, inst.qty_step);
                let active_tps = ex_tp_by_sym.get(sym).cloned().unwrap_or_default();
                let price_matches = tracked_tp_price
                    .is_none_or(|tp_px| (tp_px - eff_tp_px).abs() <= inst.tick_size * 0.5);
                let has_matching_tp = price_matches
                    && active_tps
                        .iter()
                        .any(|o| (o.leaves_qty - target_tp_qty).abs() <= inst.qty_step * 0.5);
                if target_tp_qty > 0.0 && !has_matching_tp {
                    for stale_tp in &active_tps {
                        priv_cli.cancel_order(sym, &stale_tp.order_id).await?;
                    }
                    let link_id = unique_link_id(TP_LINK_PREFIX, sym)?;
                    let (oid, st_str) = priv_cli
                        .place_post_only_limit(&PostOnlyOrderRequest {
                            symbol: sym,
                            side: "Sell",
                            qty: target_tp_qty,
                            price: eff_tp_px,
                            reduce_only: true,
                            order_link_id: &link_id,
                            inst: &inst,
                            nav_usd: eq,
                        })
                        .await?;
                    if !matches!(st_str.as_str(), "Cancelled" | "Rejected") {
                        let mut core = self.core.lock().await;
                        if let Some(pos) = core.engine.state.open_positions.get_mut(sym) {
                            pos.tp_order_id = Some(oid.clone());
                            pos.tp_order_price = Some(eff_tp_px);
                            pos.tp_order_qty = target_tp_qty;
                        }
                    }
                    let _ = self.log_ledger_best_effort(&json!({
                        "event": "tp_order_submitted",
                        "order_id": oid,
                        "price": eff_tp_px,
                        "qty": target_tp_qty,
                        "status": st_str,
                        "symbol": sym,
                        "timestamp_utc": utc_iso_str(now_ms),
                    }));
                }
                Ok(())
            }
            .await;

            if let Err(err) = p_res {
                reconcile_clean = false;
                let mut core = self.core.lock().await;
                core.reconcile_healthy = false;
                drop(core);
                let _ = self.log_ledger_best_effort(&json!({
                    "error": truncate_str(&err.to_string(), 200),
                    "event": "symbol_reconcile_error",
                    "phase": "open_position",
                    "symbol": sym,
                    "timestamp_utc": utc_iso_str(now_ms),
                }));
            }
        }

        if short_flatten_attempted {
            let post_short = priv_cli.fetch_open_positions().await?;
            let rem_shorts: BTreeSet<String> = post_short
                .into_iter()
                .filter(|(_, p)| p.signed_qty < 0.0)
                .map(|(s, _)| s)
                .collect();
            let mut core = self.core.lock().await;
            core.unsettled_short_symbols = rem_shorts;
        }

        let ledger_healthy = self.ledger_healthy.load(Ordering::SeqCst);
        let mut core = self.core.lock().await;
        if reconcile_clean && ledger_healthy {
            core.engine.state.last_reconcile_ms = now_ms;
            core.reconcile_healthy = true;
        } else if !ledger_healthy {
            core.reconcile_healthy = false;
        }
        self.persist_core_all(&core, now_ms)?;
        Ok(())
    }

    pub async fn reconcile_shadow_once(&self, now_ms: i64) -> DwResult<()> {
        let mut core = self.core.lock().await;
        let mtm_eq = compute_shadow_mtm_equity(&mut core);
        let avail_shadow = core.engine.state.shadow_cash_balance_usd;
        core.engine.check_day_rollover_and_equity_halts(
            mtm_eq,
            avail_shadow,
            now_ms,
            Some(self.eff_daily_halt_usd()),
        );
        core.shadow_last_mtm_eq = core.engine.state.equity_usd;

        let _ = core.engine.flush_gbdt_grace(now_ms);
        let cb = core.engine.evaluate_systemic_cb(now_ms);
        core.cb_active = cb.active;
        core.cb_reason = cb.reason.clone();
        core.cb_metrics = cb.metrics.clone();
        core.market_regime = core.engine.evaluate_market_regime(now_ms);
        if cb.active || core.engine.state.day_new_entry_halted || core.engine.state.emergency_paused
        {
            core.engine.state.armed_entries.clear();
        }
        for expired in core.engine.expired_armed_entries(now_ms) {
            core.engine.state.armed_entries.remove(&expired.symbol);
            core.engine.record_expired_arm(&expired.symbol, now_ms);
        }

        let armed_syms: Vec<String> = core.engine.state.armed_entries.keys().cloned().collect();
        let mut logs = Vec::new();
        for sym in armed_syms {
            let filled = {
                let armed = core.engine.state.armed_entries.get(&sym);
                let tq = core.engine.tickers.get(&sym);
                match (armed, tq) {
                    (Some(a), Some(t)) if t.is_valid() && t.last_px < a.limit_price => {
                        Some(a.clone())
                    }
                    _ => None,
                }
            };
            if let Some(armed) = filled {
                core.engine.state.armed_entries.remove(&sym);
                core.engine.clear_expired_arm_backoff(&sym);
                let tp_bps_opt = (armed.tp_bps > 0.0).then_some(armed.tp_bps);
                let pos = core.engine.build_open_position_with_tp(
                    &sym,
                    armed.qty,
                    armed.limit_price,
                    now_ms,
                    tp_bps_opt,
                );
                if let Some(score) = armed.gbdt_score {
                    let _ = core.engine.record_gbdt_entry_fill(armed.depth_bps, score);
                }
                logs.push(json!({
                    "depth_bps": (armed.depth_bps > 0.0).then_some(armed.depth_bps),
                    "entry_price": pos.entry_price,
                    "event": "shadow_position_opened",
                    "gbdt_score": armed.gbdt_score,
                    "qty": pos.qty,
                    "symbol": sym,
                    "timestamp_utc": utc_iso_str(now_ms),
                    "tp_bps": pos.tp_bps,
                    "tp_price": pos.tp_price,
                }));
                core.engine.state.open_positions.insert(sym, pos);
            }
        }

        let open_syms: Vec<String> = core.engine.state.open_positions.keys().cloned().collect();
        let mut closed_any = false;
        for sym in open_syms {
            let Some(mut pos) = core.engine.state.open_positions.get(&sym).cloned() else {
                continue;
            };
            if self.spec.requires_gbdt_model()
                && (now_ms - pos.opened_at_ms) >= GBDT_TP_DECAY_AFTER_MS
            {
                let decayed_raw = pos.entry_price * (1.0 + GBDT_TP_DECAY_TARGET_BPS * 1e-4);
                let decayed_px = match core.engine.instruments.get(&sym) {
                    Some(inst) => quantize_up(decayed_raw, inst.tick_size),
                    None => decayed_raw,
                };
                if decayed_px > 0.0 && decayed_px < pos.tp_price {
                    pos.tp_price = decayed_px;
                    pos.tp_bps = GBDT_TP_DECAY_TARGET_BPS;
                    if let Some(live_p) = core.engine.state.open_positions.get_mut(&sym) {
                        live_p.tp_price = decayed_px;
                        live_p.tp_bps = GBDT_TP_DECAY_TARGET_BPS;
                    }
                }
            }
            let Some(tq) = core.engine.tickers.get(&sym).copied() else {
                continue;
            };
            if !tq.is_valid() {
                continue;
            }
            let mut closed_px: Option<f64> = None;
            let mut reason: Option<String> = None;
            let mut fee_rate = 0.00075;
            if core.engine.state.emergency_paused {
                reason = Some(
                    core.engine
                        .state
                        .emergency_pause_reason
                        .clone()
                        .unwrap_or_else(|| "emergency_flatten".to_string()),
                );
                closed_px = Some(tq.bid1);
            } else {
                let eval_reason = core.engine.evaluate_position_exit(&pos, now_ms, None, None);
                if eval_reason == Some("catastrophic_sl") {
                    reason = Some("catastrophic_sl".to_string());
                    closed_px = Some(tq.bid1.min(pos.sl_price));
                    core.engine.state.sl_hits += 1;
                } else if tq.last_px > pos.tp_price {
                    reason = Some("tp_passive".to_string());
                    closed_px = Some(pos.tp_price);
                    fee_rate = 0.0004;
                    core.engine.state.tp_hits += 1;
                } else if eval_reason == Some("ttl_60m") {
                    reason = Some("ttl_60m".to_string());
                    closed_px = Some(tq.bid1);
                    core.engine.state.ttl_hits += 1;
                }
            }
            if let (Some(c_px), Some(rsn)) = (closed_px, reason) {
                closed_any = true;
                core.engine.state.open_positions.remove(&sym);
                let gross = pos.qty * (c_px - pos.entry_price);
                let fee = pos.qty * pos.entry_price * fee_rate;
                let net = gross - fee;
                core.engine.state.total_trades += 1;
                if net > 0.0 {
                    core.engine.state.win_trades += 1;
                }
                core.engine.state.cumulative_volume_usd += pos.qty * (pos.entry_price + c_px);
                core.engine.state.cumulative_realized_pnl_usd += net;
                core.engine.state.symbol_cooldown_until_ms.insert(
                    sym.clone(),
                    now_ms + self.spec.symbol_cooldown_seconds * 1000,
                );
                core.engine.state.shadow_cash_balance_usd =
                    (core.engine.state.shadow_cash_balance_usd + net).max(1.0);
                logs.push(json!({
                    "entry_price": pos.entry_price,
                    "event": "shadow_position_closed",
                    "exit_price": c_px,
                    "net_usd": round_n(net, 4),
                    "reason": rsn,
                    "symbol": sym,
                    "timestamp_utc": utc_iso_str(now_ms),
                }));
            }
        }
        if closed_any {
            let mtm_after = compute_shadow_mtm_equity(&mut core);
            let avail_after = core.engine.state.shadow_cash_balance_usd;
            core.engine.check_day_rollover_and_equity_halts(
                mtm_after,
                avail_after,
                now_ms,
                Some(self.eff_daily_halt_usd()),
            );
            core.shadow_last_mtm_eq = core.engine.state.equity_usd;
        }
        drop(core);
        let _ = self.check_ledger_writable(now_ms);
        for rec in logs {
            let _ = self.log_ledger_best_effort(&rec);
        }
        let ledger_healthy = self.ledger_healthy.load(Ordering::SeqCst);
        let mut core = self.core.lock().await;
        if ledger_healthy {
            core.engine.state.last_reconcile_ms = now_ms;
            core.reconcile_healthy = true;
        } else {
            core.engine.state.armed_entries.clear();
            core.reconcile_healthy = false;
        }
        self.persist_core_all(&core, now_ms)?;
        Ok(())
    }

    pub async fn maybe_arm_entry(&self, sym: &str, now_ms: i64) {
        if self.is_stopped() {
            return;
        }
        let Ok(_order_guard) = self.order_lock.try_lock() else {
            return;
        };
        if self.is_stopped() {
            return;
        }
        let (env_block, _) = self.envelope_expiry_state(now_ms);
        if env_block {
            return;
        }
        if self.check_ledger_writable(now_ms).is_err() {
            let mut core = self.core.lock().await;
            core.reconcile_healthy = false;
            let _ = self.persist_core_all(&core, now_ms);
            return;
        }

        let (intent, inst_opt, eq_usd, link_id) = {
            let mut core = self.core.lock().await;
            let rec_fresh = core.reconcile_healthy
                && self.ledger_healthy.load(Ordering::SeqCst)
                && core.engine.state.last_reconcile_ms > 0
                && (now_ms - core.engine.state.last_reconcile_ms) <= RECONCILE_STALE_MS;
            if !rec_fresh || !core.unsettled_short_symbols.is_empty() {
                return;
            }
            if self.mode == ExecutionMode::LiveSmall {
                let eq = core.engine.state.equity_usd;
                if eq < self.spec.min_nav_usd
                    || self.envelope.as_ref().is_some_and(|e| eq > e.max_nav_usd)
                {
                    return;
                }
            }
            let mut blocked: BTreeSet<String> = core.in_flight.clone();
            for s in &core.unsettled_short_symbols {
                blocked.insert(s.clone());
            }
            let Some(intent) = core.engine.evaluate_entry_candidate(
                sym,
                now_ms,
                &EntryEvalOptions {
                    max_concurrent_cap: Some(self.eff_max_concurrent()),
                    max_order_usd_cap: Some(self.eff_max_order_usd()),
                    in_flight_symbols: &blocked,
                },
            ) else {
                return;
            };
            let Ok(link_id) = unique_link_id(ENTRY_LINK_PREFIX, sym) else {
                return;
            };
            core.in_flight.insert(sym.to_string());
            let inst_opt = core.engine.instruments.get(sym).cloned();
            let eq = core.engine.state.equity_usd;

            if self.mode == ExecutionMode::LiveSmall {
                core.engine.state.armed_entries.insert(
                    sym.to_string(),
                    ArmedEntryOrder {
                        symbol: sym.to_string(),
                        order_id: String::new(),
                        order_link_id: link_id.clone(),
                        limit_price: intent.limit_price,
                        qty: intent.qty,
                        anchor_mid: intent.anchor_mid,
                        armed_at_ms: now_ms,
                        expires_at_ms: intent.expires_at_ms,
                        depth_bps: intent.depth_bps,
                        tp_bps: intent.tp_bps,
                        gbdt_score: intent.gbdt_score,
                        gbdt_threshold: intent.gbdt_threshold,
                    },
                );
            } else {
                core.engine.state.armed_entries.insert(
                    sym.to_string(),
                    ArmedEntryOrder {
                        symbol: sym.to_string(),
                        order_id: format!("shadow-{link_id}"),
                        order_link_id: link_id.clone(),
                        limit_price: intent.limit_price,
                        qty: intent.qty,
                        anchor_mid: intent.anchor_mid,
                        armed_at_ms: now_ms,
                        expires_at_ms: intent.expires_at_ms,
                        depth_bps: intent.depth_bps,
                        tp_bps: intent.tp_bps,
                        gbdt_score: intent.gbdt_score,
                        gbdt_threshold: intent.gbdt_threshold,
                    },
                );
                core.in_flight.remove(sym);
            }
            (intent, inst_opt, eq, link_id)
        };

        if self.mode != ExecutionMode::LiveSmall {
            if self
                .log_ledger(&json!({
                    "depth_bps": intent.depth_bps,
                    "event": "shadow_entry_armed",
                    "expires_at_utc": utc_iso_str(intent.expires_at_ms),
                    "gbdt_score": intent.gbdt_score,
                    "gbdt_threshold": intent.gbdt_threshold,
                    "limit_price": intent.limit_price,
                    "market_regime": intent.regime.as_str(),
                    "qty": intent.qty,
                    "regime_slot_mult": intent.regime_slot_mult,
                    "symbol": sym,
                    "timestamp_utc": utc_iso_str(now_ms),
                    "tp_bps": intent.tp_bps,
                    "trigger_drop_bps": intent.trigger_drop_bps,
                }))
                .is_err()
            {
                let mut core = self.core.lock().await;
                core.engine.state.armed_entries.remove(sym);
                core.reconcile_healthy = false;
                let _ = self.persist_core_all(&core, now_ms);
            }
            return;
        }

        let (Some(priv_cli), Some(inst)) = (&self.private_client, inst_opt) else {
            let mut core = self.core.lock().await;
            core.in_flight.remove(sym);
            return;
        };

        let create_res = priv_cli
            .place_post_only_limit(&PostOnlyOrderRequest {
                symbol: sym,
                side: "Buy",
                qty: intent.qty,
                price: intent.limit_price,
                reduce_only: false,
                order_link_id: &link_id,
                inst: &inst,
                nav_usd: eq_usd,
            })
            .await;

        let mut core = self.core.lock().await;
        core.in_flight.remove(sym);
        match create_res {
            Err(err) => {
                core.reconcile_healthy = false;
                drop(core);
                if !self.log_ledger_best_effort(&json!({
                    "error": truncate_str(&err.to_string(), 200),
                    "event": "entry_create_outcome_unknown",
                    "order_link_id": link_id,
                    "symbol": sym,
                    "timestamp_utc": utc_iso_str(now_ms),
                })) {
                    let core = self.core.lock().await;
                    let _ = self.persist_core_all(&core, now_ms);
                }
            }
            Ok((oid, st_str)) => {
                if matches!(st_str.as_str(), "Cancelled" | "Rejected") {
                    core.engine.state.armed_entries.remove(sym);
                } else if let Some(entry) = core.engine.state.armed_entries.get_mut(sym) {
                    entry.order_id = oid.clone();
                }
                drop(core);
                if !self.log_ledger_best_effort(&json!({
                    "anchor_mid": intent.anchor_mid,
                    "depth_bps": intent.depth_bps,
                    "event": "entry_quote_armed",
                    "expires_at_utc": utc_iso_str(intent.expires_at_ms),
                    "gbdt_score": intent.gbdt_score,
                    "gbdt_threshold": intent.gbdt_threshold,
                    "limit_price": intent.limit_price,
                    "market_regime": intent.regime.as_str(),
                    "notional_usd": intent.notional_usd,
                    "order_id": oid,
                    "qty": intent.qty,
                    "regime_slot_mult": intent.regime_slot_mult,
                    "status": st_str,
                    "symbol": sym,
                    "timestamp_utc": utc_iso_str(now_ms),
                    "tp_bps": intent.tp_bps,
                    "trigger_drop_bps": intent.trigger_drop_bps,
                })) {
                    let mut core = self.core.lock().await;
                    core.reconcile_healthy = false;
                    let _ = self.persist_core_all(&core, now_ms);
                }
            }
        }
    }

    pub async fn handle_ws_message(&self, raw_text: &str) {
        let Ok(msg) = serde_json::from_str::<Value>(raw_text) else {
            return;
        };
        let topic = msg.get("topic").and_then(Value::as_str).unwrap_or("");
        let Some(data) = msg.get("data") else {
            return;
        };
        if topic.is_empty() {
            return;
        }
        let now_ms = self.clock.now_ms();

        if let Some(sym) = topic.strip_prefix("tickers.") {
            if let Some(obj) = data.as_object() {
                let bid1 = parse_num_opt(obj.get("bid1Price"));
                let ask1 = parse_num_opt(obj.get("ask1Price"));
                let last_px = parse_num_opt(obj.get("lastPrice"));
                let is_hot = {
                    let mut core = self.core.lock().await;
                    core.engine
                        .update_ticker(sym, bid1, ask1, last_px, now_ms, true);
                    (bid1 > 0.0 || ask1 > 0.0 || last_px > 0.0)
                        && core.engine.is_entry_price_trigger_hot(sym, now_ms)
                };
                if is_hot {
                    self.maybe_arm_entry(sym, now_ms).await;
                }
            }
        } else if let Some(sym) = topic.strip_prefix("kline.1.") {
            let rows: Vec<&Value> = match data {
                Value::Array(arr) => arr.iter().collect(),
                single => vec![single],
            };
            let mut core = self.core.lock().await;
            let mut appended = false;
            for row in rows {
                let confirmed = row.get("confirm").and_then(Value::as_bool).unwrap_or(false);
                if !confirmed {
                    continue;
                }
                let bar = Bar1m {
                    ts_ms: parse_i64_opt(row.get("start")),
                    open: parse_num_opt(row.get("open")),
                    high: parse_num_opt(row.get("high")),
                    low: parse_num_opt(row.get("low")),
                    close: parse_num_opt(row.get("close")),
                    volume: parse_num_opt(row.get("volume")),
                    turnover: parse_num_opt(row.get("turnover")),
                };
                if core.engine.append_closed_bar(sym, bar) {
                    let _ = core.engine.on_live_gbdt_bar(sym, bar);
                    appended = true;
                }
            }
            if appended {
                core.engine.state.ws_last_msg_ms = now_ms;
                let _ = core.engine.flush_gbdt_grace(now_ms);
                let cb = core.engine.evaluate_systemic_cb(now_ms);
                core.cb_active = cb.active;
                core.cb_reason = cb.reason;
                core.cb_metrics = cb.metrics;
                core.market_regime = core.engine.evaluate_market_regime(now_ms);
            }
        }
    }

    async fn ws_loop(self: Arc<Self>) {
        let topics: Vec<String> = {
            let core = self.core.lock().await;
            let mut list = Vec::with_capacity(core.engine.all_tracked.len() * 2);
            for sym in &core.engine.all_tracked {
                list.push(format!("tickers.{sym}"));
                list.push(format!("kline.1.{sym}"));
            }
            list
        };
        let allowed_refs: Vec<&str> = self.ws_allowed_hosts.iter().map(String::as_str).collect();
        let mut backoff_secs = 1.0_f64;
        let mut had_disconnect = false;

        while !self.is_stopped() {
            match BybitPublicWsClient::connect(&self.ws_url, &allowed_refs, Duration::from_secs(10))
                .await
            {
                Ok(mut ws) => {
                    let mut sub_ok = true;
                    for chunk in topics.chunks(10) {
                        let payload = json!({"op": "subscribe", "args": chunk}).to_string();
                        if let Err(err) = ws.send_text(payload).await {
                            had_disconnect = true;
                            let _ = self.log_ledger_best_effort(&json!({
                                "error": truncate_str(&err.to_string(), 200),
                                "event": "ws_disconnected",
                                "timestamp_utc": utc_iso_str(self.clock.now_ms()),
                            }));
                            sub_ok = false;
                            break;
                        }
                    }
                    if sub_ok {
                        let need_backfill = {
                            let now_ms = self.clock.now_ms();
                            let mut core = self.core.lock().await;
                            let warm = core.engine.is_warmed_up(Some(now_ms)).0;
                            if had_disconnect || !warm {
                                core.last_backfill_attempt_ms = now_ms;
                                Some(core.engine.all_tracked.clone())
                            } else {
                                None
                            }
                        };
                        if let Some(syms) = need_backfill {
                            self.spawn_backfill_if_idle(Some(syms));
                            had_disconnect = false;
                        }
                        backoff_secs = 1.0;
                        let mut last_ping = tokio::time::Instant::now();
                        while !self.is_stopped() {
                            if last_ping.elapsed() >= Duration::from_secs(18) {
                                if let Err(err) = ws.send_text(r#"{"op":"ping"}"#.to_string()).await
                                {
                                    had_disconnect = true;
                                    let _ = self.log_ledger_best_effort(&json!({
                                        "error": truncate_str(&err.to_string(), 200),
                                        "event": "ws_disconnected",
                                        "timestamp_utc": utc_iso_str(self.clock.now_ms()),
                                    }));
                                    break;
                                }
                                last_ping = tokio::time::Instant::now();
                            }
                            match ws.recv_text(Duration::from_secs(5)).await {
                                Ok(Some(txt)) => self.handle_ws_message(&txt).await,
                                Ok(None) => continue,
                                Err(err) => {
                                    had_disconnect = true;
                                    let _ = self.log_ledger_best_effort(&json!({
                                        "error": truncate_str(&err.to_string(), 200),
                                        "event": "ws_disconnected",
                                        "timestamp_utc": utc_iso_str(self.clock.now_ms()),
                                    }));
                                    break;
                                }
                            }
                        }
                    }
                    ws.close().await;
                }
                Err(err) => {
                    had_disconnect = true;
                    let _ = self.log_ledger_best_effort(&json!({
                        "error": truncate_str(&err.to_string(), 200),
                        "event": "ws_disconnected",
                        "timestamp_utc": utc_iso_str(self.clock.now_ms()),
                    }));
                }
            }

            if self.is_stopped() {
                break;
            }
            let _ = tokio::time::timeout(
                Duration::from_secs_f64(backoff_secs),
                self.stop_notify.notified(),
            )
            .await;
            backoff_secs = (backoff_secs * 2.0).min(15.0);
        }
    }

    async fn reconcile_loop(self: Arc<Self>) {
        while !self.is_stopped() {
            let rec_res: DwResult<()> = async {
                let _order_guard = self.order_lock.lock().await;
                if self.is_stopped() {
                    return Ok(());
                }
                let now_ms = self.clock.now_ms();
                if self.mode == ExecutionMode::LiveSmall {
                    self.reconcile_live_once(now_ms).await
                } else {
                    self.reconcile_shadow_once(now_ms).await
                }
            }
            .await;

            if let Err(err) = rec_res {
                let mut core = self.core.lock().await;
                core.reconcile_healthy = false;
                drop(core);
                let _ = self.log_ledger_best_effort(&json!({
                    "error": truncate_str(&err.to_string(), 300),
                    "event": "reconcile_error",
                    "timestamp_utc": utc_iso_str(self.clock.now_ms()),
                }));
            }

            let should_backfill = {
                let now_ms = self.clock.now_ms();
                let mut core = self.core.lock().await;
                if !self.is_stopped()
                    && !core.engine.state.emergency_paused
                    && !core.engine.is_warmed_up(Some(now_ms)).0
                    && (now_ms - core.last_backfill_attempt_ms) >= 30_000
                {
                    core.last_backfill_attempt_ms = now_ms;
                    true
                } else {
                    false
                }
            };
            if should_backfill {
                self.spawn_backfill_if_idle(None);
            }

            let _ =
                tokio::time::timeout(self.reconcile_interval, self.stop_notify.notified()).await;
        }
    }

    pub async fn run(self: Arc<Self>, max_runtime_seconds: Option<f64>) -> DwResult<Value> {
        self.warmup().await?;

        let ws_runner = Arc::clone(&self);
        let rec_runner = Arc::clone(&self);
        let ws_handle = tokio::spawn(async move { ws_runner.ws_loop().await });
        let rec_handle = tokio::spawn(async move { rec_runner.reconcile_loop().await });

        let sig_runner = Arc::clone(&self);
        let sig_handle = tokio::spawn(async move {
            wait_for_shutdown_signal().await;
            sig_runner.request_stop();
        });

        let timeout_fut = async {
            if let Some(secs) = max_runtime_seconds {
                if secs > 0.0 && secs.is_finite() {
                    tokio::time::sleep(Duration::from_secs_f64(secs)).await;
                    return;
                }
            }
            std::future::pending::<()>().await;
        };

        let mut task_failure: Option<String> = None;
        tokio::select! {
            _ = self.stop_notify.notified() => {},
            _ = timeout_fut => {
                self.request_stop();
            },
            res = ws_handle => {
                if !self.is_stopped() {
                    let msg = match res {
                        Ok(()) => "background task deep_wick_ws_loop exited unexpectedly".to_string(),
                        Err(err) => format!("background task deep_wick_ws_loop panicked: {err}"),
                    };
                    task_failure = Some(msg.clone());
                    self.request_stop();
                    let _ = self.log_ledger_best_effort(&json!({
                        "error": truncate_str(&msg, 300),
                        "event": "background_task_failed",
                        "task": "deep_wick_ws_loop",
                        "timestamp_utc": utc_iso_str(self.clock.now_ms()),
                    }));
                }
            },
            res = rec_handle => {
                if !self.is_stopped() {
                    let msg = match res {
                        Ok(()) => "background task deep_wick_reconcile_loop exited unexpectedly".to_string(),
                        Err(err) => format!("background task deep_wick_reconcile_loop panicked: {err}"),
                    };
                    task_failure = Some(msg.clone());
                    self.request_stop();
                    let _ = self.log_ledger_best_effort(&json!({
                        "error": truncate_str(&msg, 300),
                        "event": "background_task_failed",
                        "task": "deep_wick_reconcile_loop",
                        "timestamp_utc": utc_iso_str(self.clock.now_ms()),
                    }));
                }
            },
        }
        sig_handle.abort();
        self.request_stop();

        let now_ms = self.clock.now_ms();
        let _order_guard = self.order_lock.lock().await;
        if self.mode == ExecutionMode::LiveSmall {
            if let Some(priv_cli) = &self.private_client {
                let cancelled = priv_cli.cancel_all_open_orders(true).await?;
                self.reconcile_live_once(now_ms).await?;
                let protected = {
                    let mut core = self.core.lock().await;
                    core.engine.state.armed_entries.clear();
                    core.engine.state.open_positions.len()
                };
                let _ = self.log_ledger_best_effort(&json!({
                    "cancelled_entry_orders": cancelled,
                    "event": "graceful_shutdown",
                    "open_positions_protected": protected,
                    "timestamp_utc": utc_iso_str(now_ms),
                }));
            }
        }
        let final_status = {
            let core = self.core.lock().await;
            self.persist_core_all(&core, now_ms)?
        };

        if let Some(err_msg) = task_failure {
            return Err(DeepWickError::Runtime(err_msg));
        }
        Ok(final_status)
    }
}

struct ChunkedExitParams<'a> {
    sym: &'a str,
    side: &'a str,
    qty: f64,
    bid1: f64,
    ask1: f64,
    inst: &'a InstrumentMeta,
    link_tag: &'a str,
    nav_usd: f64,
    now_ms: i64,
    track_on_open_position: bool,
    ledger_event: &'a str,
    reason: &'a str,
    log_side: Option<&'a str>,
    log_cancelled_open_orders: Option<usize>,
}

fn compute_shadow_mtm_equity(core: &mut RunnerCore) -> f64 {
    if core.engine.state.shadow_cash_balance_usd <= 0.0 {
        core.engine.state.shadow_cash_balance_usd = if core.engine.state.equity_usd > 0.0 {
            core.engine.state.equity_usd
        } else {
            100.0
        };
    } else if core.shadow_last_mtm_eq > 0.0
        && (core.engine.state.equity_usd - core.shadow_last_mtm_eq).abs() > 1e-6
    {
        core.engine.state.shadow_cash_balance_usd = core.engine.state.equity_usd;
    }
    let mut unrealized = 0.0;
    for (sym, pos) in &core.engine.state.open_positions {
        let mark_px = match core.engine.tickers.get(sym) {
            Some(tq) if tq.is_valid() => tq.bid1,
            Some(tq) if tq.last_px > 0.0 => tq.last_px,
            _ => pos.entry_price,
        };
        unrealized += pos.qty * (mark_px - pos.entry_price);
    }
    (core.engine.state.shadow_cash_balance_usd + unrealized).max(1.0)
}

fn parse_num_opt(v: Option<&Value>) -> f64 {
    match v {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => s.trim().parse::<f64>().unwrap_or(0.0),
        _ => 0.0,
    }
}

fn parse_i64_opt(v: Option<&Value>) -> i64 {
    match v {
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
        _ => 0,
    }
}

fn truncate_str(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

#[cfg(unix)]
async fn wait_for_shutdown_signal() {
    use tokio::signal::unix::{signal, SignalKind};
    let mut sigterm = signal(SignalKind::terminate()).ok();
    let ctrl_c = tokio::signal::ctrl_c();
    match sigterm.as_mut() {
        Some(term) => {
            tokio::select! {
                _ = ctrl_c => {},
                _ = term.recv() => {},
            }
        }
        None => {
            let _ = ctrl_c.await;
        }
    }
}

#[cfg(not(unix))]
async fn wait_for_shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
}

pub struct PreflightRequest<'a> {
    pub profile: StrategyProfile,
    pub envelope_path: &'a Path,
    pub state_dir: &'a Path,
    pub model_path: Option<&'a Path>,
    pub allow_existing_positions: bool,
    pub public_client: &'a dyn PublicMarketApi,
    pub private_client: &'a dyn PrivateExecutionApi,
    pub clock: &'a dyn Clock,
}

pub async fn run_preflight(req: &PreflightRequest<'_>) -> DwResult<Value> {
    let spec = spec_for_profile(req.profile);
    let verified_model = if let Some(expected_sha) = spec.gbdt_model_sha256 {
        let mpath = req.model_path.ok_or_else(|| {
            DeepWickError::Envelope(format!(
                "preflight rejected: profile '{}' requires --model-path",
                spec.profile
            ))
        })?;
        Some(load_verified_strategy_b_v2_model(mpath, expected_sha)?)
    } else {
        None
    };
    let env = load_envelope(req.envelope_path)?;
    let state_path = req.state_dir.join("state.json");
    if state_path.exists() || state_path.symlink_metadata().is_ok() {
        let st: RuntimeState = serde_json::from_str(&safe_read_text(&state_path)?)
            .map_err(|err| DeepWickError::Envelope(format!("parse state.json: {err}")))?;
        if st.profile != req.profile.as_str() {
            return Err(DeepWickError::Envelope(format!(
                "state.json profile '{}' != expected '{}'",
                st.profile,
                req.profile.as_str()
            )));
        }
        if st.mode != ExecutionMode::LiveSmall.as_str() {
            return Err(DeepWickError::Envelope(format!(
                "state.json mode '{}' != expected '{}'; refuse cross-mode state reuse",
                st.mode,
                ExecutionMode::LiveSmall.as_str()
            )));
        }
        if st.emergency_paused {
            return Err(DeepWickError::Envelope(format!(
                "state.json is emergency_paused ({:?}); resolve before activating",
                st.emergency_pause_reason
            )));
        }
    }

    let (acct_id, eq, avail) = req
        .private_client
        .verify_account_and_envelope(false)
        .await?;
    let open_orders = req.private_client.fetch_open_orders(None).await?;
    let open_positions = req.private_client.fetch_open_positions().await?;
    if !open_orders.is_empty() {
        return Err(DeepWickError::Envelope(format!(
            "preflight rejected: {} open linear orders on account",
            open_orders.len()
        )));
    }
    if !open_positions.is_empty() && !req.allow_existing_positions {
        return Err(DeepWickError::Envelope(format!(
            "preflight rejected: {} open linear positions on account",
            open_positions.len()
        )));
    }

    let mut all_syms = Vec::with_capacity(spec.universe.len() + 1);
    all_syms.push(spec.market_ref_symbol.to_string());
    for sym in spec.universe {
        if *sym != spec.market_ref_symbol {
            all_syms.push((*sym).to_string());
        }
    }
    let insts = req.public_client.fetch_instruments_info(&all_syms).await?;
    let tickers = req.public_client.fetch_tickers(&all_syms).await?;
    if !insts.contains_key(spec.market_ref_symbol) || !tickers.contains_key(spec.market_ref_symbol)
    {
        return Err(DeepWickError::Envelope(format!(
            "preflight rejected: {} unavailable on Bybit",
            spec.market_ref_symbol
        )));
    }
    let eligible_count = spec
        .universe
        .iter()
        .filter(|sym| {
            matches!((insts.get(**sym), tickers.get(**sym)), (Some(inst), Some(tk)) if {
                let mid = 0.5 * (tk.0 + tk.1);
                (inst.min_order_qty * mid).max(inst.min_notional_usd) <= spec.clip_usd
            })
        })
        .count();
    if eligible_count < spec.min_ready_universe_symbols {
        return Err(DeepWickError::Envelope(format!(
            "preflight rejected: eligible universe {eligible_count} < {}",
            spec.min_ready_universe_symbols
        )));
    }

    Ok(json!({
        "account_id": acct_id,
        "available_balance_usd": round_n(avail, 4),
        "daily_new_entry_halt_usd": env.daily_new_entry_halt_usd,
        "eligible_universe_count": eligible_count,
        "envelope_id": env.envelope_id,
        "event": "deep_wick_live_small_preflight_ok",
        "live_equity_usd": round_n(eq, 4),
        "live_orders_submitted": 0,
        "max_concurrent": env.max_concurrent,
        "max_nav_usd": env.max_nav_usd,
        "max_order_usd": env.max_order_usd,
        "model_id": verified_model.as_ref().map(|m| m.model_id()),
        "model_sha256": verified_model.as_ref().map(|m| m.model_sha256()),
        "one_way_mode_verified": true,
        "open_orders_count": open_orders.len(),
        "open_positions_count": open_positions.len(),
        "profile": req.profile.as_str(),
        "spec_sha256": spec_sha256(req.profile)?,
        "timestamp_utc": utc_iso_str(req.clock.now_ms()),
    }))
}

pub struct FlattenRequest<'a> {
    pub profile: StrategyProfile,
    pub envelope_path: &'a Path,
    pub state_dir: &'a Path,
    pub confirm_live_small: bool,
    pub reason: &'a str,
    pub public_client: &'a dyn PublicMarketApi,
    pub private_client: &'a dyn PrivateExecutionApi,
    pub clock: &'a dyn Clock,
    pub retry_delay: Duration,
}

pub async fn run_flatten(req: &FlattenRequest<'_>) -> DwResult<Value> {
    if !req.confirm_live_small {
        return Err(DeepWickError::Envelope(
            "flatten requires --confirm-live-small".to_string(),
        ));
    }
    let spec = spec_for_profile(req.profile);
    let env = load_envelope(req.envelope_path)?;
    let (acct_id, eq, _avail) = req.private_client.verify_account_and_envelope(true).await?;

    let _lock = acquire_state_lock(req.state_dir)?;
    let now_init = req.clock.now_ms();
    let mut st = load_or_init_state(
        req.state_dir,
        req.profile,
        ExecutionMode::LiveSmall,
        now_init,
    )?;
    let cancelled_total = req.private_client.cancel_all_open_orders(false).await?;
    st.armed_entries.clear();

    let mut submitted = 0_usize;
    let mut ledger_err: Option<DeepWickError> = None;
    let ledger_path = req.state_dir.join("ledger.jsonl");
    let mut last_insts: BTreeMap<String, InstrumentMeta> = BTreeMap::new();
    let mut last_tickers: BTreeMap<String, (f64, f64, f64)> = BTreeMap::new();
    for _attempt in 0..3 {
        let ex_pos = req.private_client.fetch_open_positions().await?;
        if ex_pos.is_empty() {
            break;
        }
        let syms: Vec<String> = ex_pos.keys().cloned().collect();
        let insts = req.public_client.fetch_instruments_info(&syms).await?;
        let tickers = req.public_client.fetch_tickers(&syms).await?;
        last_insts.extend(insts.clone());
        last_tickers.extend(tickers.clone());

        for (sym, pos_snap) in &ex_pos {
            let (Some(inst), Some(tk)) = (insts.get(sym), tickers.get(sym)) else {
                continue;
            };
            let side = if pos_snap.signed_qty > 0.0 {
                "Sell"
            } else {
                "Buy"
            };
            if pos_snap.signed_qty > 0.0 {
                if let Some(tracked) = st.open_positions.get_mut(sym) {
                    if tracked.pending_exit_reason.is_none() {
                        tracked.pending_exit_reason = Some(req.reason.to_string());
                    }
                }
            }
            let slip = spec.max_slippage_bps.min(env.max_slippage_bps) * 1e-4;
            let cap_ref_px = tk.0.max(tk.1) * (1.0 + slip) + inst.tick_size;
            let chunks = slice_qty_for_order_cap(
                pos_snap.signed_qty.abs(),
                cap_ref_px,
                inst,
                spec.max_order_usd_cap.min(env.max_order_usd),
            )?;
            for (idx, ch_qty) in chunks.into_iter().enumerate() {
                let sym_tag: String = sym.chars().take(5).collect();
                let link_id = unique_link_id(EXIT_LINK_PREFIX, &format!("flt{idx}{sym_tag}"))?;
                let snap = req
                    .private_client
                    .place_ioc_reduce_only(&IocExitOrderRequest {
                        symbol: sym,
                        side,
                        qty: ch_qty,
                        bid1: tk.0,
                        ask1: tk.1,
                        inst,
                        order_link_id: &link_id,
                        nav_usd: eq,
                    })
                    .await?;
                submitted += 1;
                if pos_snap.signed_qty > 0.0 {
                    if let Some(tracked) = st.open_positions.get_mut(sym) {
                        tracked.last_exit_order_id = Some(snap.order_id.clone());
                        account_exit_order_fill_on_pos(
                            tracked,
                            &ExitFillAccountParams {
                                order_id: &snap.order_id,
                                exec_qty: snap.exec_qty,
                                avg_px: snap.avg_price,
                                is_taker: true,
                                qty_step: inst.qty_step,
                            },
                        );
                        atomic_write_json(
                            &req.state_dir.join("state.json"),
                            &st.rounded_for_persistence(),
                            0o600,
                        )?;
                    }
                }
                let rec = json!({
                    "avg_price": snap.avg_price,
                    "event": "operator_flatten_order",
                    "exec_qty": snap.exec_qty,
                    "order_id": snap.order_id,
                    "reason": req.reason,
                    "side": side,
                    "status": snap.status,
                    "symbol": sym,
                    "timestamp_utc": utc_iso_str(req.clock.now_ms()),
                });
                if let Err(err) = append_jsonl(&ledger_path, &rec) {
                    eprintln!(
                        "{}",
                        json!({
                            "error": truncate_str(&err.to_string(), 300),
                            "event": "ledger_write_failed",
                            "failed_record": rec,
                            "ledger_path": ledger_path.display().to_string(),
                            "timestamp_utc": utc_iso_str(req.clock.now_ms()),
                        })
                    );
                    if ledger_err.is_none() {
                        ledger_err = Some(err);
                    }
                }
            }
        }
        if !req.retry_delay.is_zero() {
            tokio::time::sleep(req.retry_delay).await;
        }
    }

    let rem_orders = req.private_client.fetch_open_orders(None).await?;
    let rem_pos = req.private_client.fetch_open_positions().await?;
    let (eq_after, avail_after) = req.private_client.fetch_wallet_equity().await?;

    let now_close_ms = req.clock.now_ms();
    let tracked_syms: Vec<String> = st.open_positions.keys().cloned().collect();
    for sym in tracked_syms {
        if let Some(rp) = rem_pos.get(&sym) {
            if rp.signed_qty.abs() > 0.0 {
                if let Some(p) = st.open_positions.get_mut(&sym) {
                    if rp.signed_qty > 0.0 && rp.signed_qty < p.qty {
                        p.unattributed_closed_qty += p.qty - rp.signed_qty;
                        p.qty = rp.signed_qty;
                    }
                }
                continue;
            }
        }
        let Some(mut pos) = st.open_positions.get(&sym).cloned() else {
            continue;
        };
        let qty_step = last_insts.get(&sym).map_or(1e-8, |i| i.qty_step);
        let oids: Vec<String> = pos.exit_order_accounted_qty.keys().cloned().collect();
        for oid in oids {
            if (pos.qty + pos.unattributed_closed_qty) <= 0.0 {
                break;
            }
            let snap = req.private_client.fetch_order_status(&sym, &oid).await?;
            account_exit_order_fill_on_pos(
                &mut pos,
                &ExitFillAccountParams {
                    order_id: &oid,
                    exec_qty: snap.exec_qty,
                    avg_px: snap.avg_price,
                    is_taker: true,
                    qty_step,
                },
            );
        }
        let residual_qty = pos.qty + pos.unattributed_closed_qty;
        let mut fallback_px = last_tickers
            .get(&sym)
            .filter(|t| t.2 > 0.0)
            .map_or(pos.entry_price, |t| t.2);
        if residual_qty > 0.0 {
            if let Some(ref last_oid) = pos.last_exit_order_id {
                let snap = req
                    .private_client
                    .fetch_order_status(&sym, last_oid)
                    .await?;
                if snap.exec_qty > 0.0 && snap.avg_price > 0.0 {
                    fallback_px = snap.avg_price;
                }
            }
            let entry_cost = residual_qty * pos.entry_price;
            let exit_notional = residual_qty * fallback_px;
            let fee = entry_cost * 0.0002 + exit_notional * 0.00055;
            pos.cum_closed_qty += residual_qty;
            pos.cum_entry_cost_closed_usd += entry_cost;
            pos.cum_exit_notional_usd += exit_notional;
            pos.cum_exit_fee_usd += fee;
            pos.qty = 0.0;
            pos.unattributed_closed_qty = 0.0;
        }
        let total_closed_qty = pos.cum_closed_qty;
        let total_entry_cost = pos.cum_entry_cost_closed_usd;
        let total_exit_notional = pos.cum_exit_notional_usd;
        let total_fee = pos.cum_exit_fee_usd;
        let eff_exit_px = if total_closed_qty > 0.0 {
            total_exit_notional / total_closed_qty
        } else {
            fallback_px
        };
        let est_net = (total_exit_notional - total_entry_cost) - total_fee;
        let total_vol = total_entry_cost + total_exit_notional;
        st.total_trades += 1;
        if est_net > 0.0 {
            st.win_trades += 1;
        }
        st.cumulative_volume_usd += total_vol;
        st.cumulative_realized_pnl_usd += est_net;
        st.symbol_cooldown_until_ms.insert(
            sym.clone(),
            now_close_ms + spec.symbol_cooldown_seconds * 1000,
        );
        st.open_positions.remove(&sym);
        let rec = json!({
            "entry_price": pos.entry_price,
            "est_net_usd": round_n(est_net, 4),
            "event": "position_closed",
            "exit_price": round_n(eff_exit_px, 8),
            "hold_sec": ((now_close_ms - pos.opened_at_ms) / 1000).max(0),
            "qty": total_closed_qty,
            "reason": pos.pending_exit_reason.as_deref().unwrap_or(req.reason),
            "symbol": sym,
            "timestamp_utc": utc_iso_str(now_close_ms),
            "volume_usd": round_n(total_vol, 4),
        });
        if let Err(err) = append_jsonl(&ledger_path, &rec) {
            eprintln!(
                "{}",
                json!({
                    "error": truncate_str(&err.to_string(), 300),
                    "event": "ledger_write_failed",
                    "failed_record": rec,
                    "ledger_path": ledger_path.display().to_string(),
                    "timestamp_utc": utc_iso_str(now_close_ms),
                })
            );
            if ledger_err.is_none() {
                ledger_err = Some(err);
            }
        }
    }

    st.equity_usd = eq_after;
    st.available_balance_usd = avail_after;
    st.emergency_paused = true;
    st.emergency_pause_reason = Some(req.reason.to_string());
    st.day_new_entry_halted = true;
    st.day_halt_reason = Some(req.reason.to_string());
    atomic_write_json(
        &req.state_dir.join("state.json"),
        &st.rounded_for_persistence(),
        0o600,
    )?;

    let summary = json!({
        "account_id": acct_id,
        "available_balance_usd": round_n(avail_after, 4),
        "cancelled_open_orders": cancelled_total,
        "emergency_paused": true,
        "equity_usd": round_n(eq_after, 4),
        "event": "deep_wick_live_small_flattened",
        "flatten_orders_submitted": submitted,
        "ledger_healthy": ledger_err.is_none(),
        "ledger_last_error": ledger_err.as_ref().map(|e| truncate_str(&e.to_string(), 300)),
        "profile": req.profile.as_str(),
        "reason": req.reason,
        "remaining_open_orders": rem_orders.len(),
        "remaining_open_positions": rem_pos.len(),
        "timestamp_utc": utc_iso_str(req.clock.now_ms()),
    });
    atomic_write_json(&req.state_dir.join("status.json"), &summary, 0o644)?;
    if !rem_orders.is_empty() || !rem_pos.is_empty() {
        return Err(DeepWickError::Envelope(format!(
            "flatten incomplete: {} open orders, {} open positions remaining",
            rem_orders.len(),
            rem_pos.len()
        )));
    }
    if let Some(err) = ledger_err {
        return Err(err);
    }
    Ok(summary)
}
