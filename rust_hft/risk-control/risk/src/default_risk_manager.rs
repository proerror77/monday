//! Unified canonical pre-trade risk manager.
//!
//! Combines baseline pre-trade controls (precision normalization, venue minimums,
//! position/notional caps, per-symbol rate & cooldown, daily loss, drawdown) with
//! optional policy sections (circuit breaker, inference/market-data staleness,
//! UTC trading window, global/minute/hour rate limits, per-order notional cap).
//!
//! All time-dependent checks accept an explicit `now_us: Timestamp` (microseconds
//! since UNIX epoch) or read from a zero-sized monomorphized [`RiskClock`] at trait
//! boundaries. Duration calculations use `saturating_sub` and fail closed on
//! backward clock jumps so NTP steps never panic or bypass guards.

use crate::fast_hash::FnvHashMap;
use crate::reject_policy::SubmitRejectPolicy;
use chrono::{DateTime, Datelike, Timelike, Utc, Weekday};
use hft_core::{HftError, InstrumentSlot, Price, Quantity, Side, Symbol, Timestamp, VenueId};
use ports::{
    AccountView, ExecutionEvent, OrderIntent, Position, RejectEscalationOutcome,
    RiskConfigSnapshot, RiskConfigUpdate, RiskManager, RiskMetrics, SubmitRejectContext, VenueSpec,
};
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::{Decimal, RoundingStrategy};
use std::collections::HashMap;
use tracing::{debug, error, info, warn};

/// Zero-cost monomorphized clock abstraction for deterministic risk evaluation.
///
/// Production code uses the zero-sized [`SystemClock`]; replay and unit tests can
/// supply a deterministic clock or call the explicit `*_at(..., now_us)` entrypoints.
pub trait RiskClock: Send + Sync {
    /// Current timestamp in microseconds since the UNIX epoch.
    fn now_us(&self) -> Timestamp;
}

/// Production wall-clock adapter (zero-sized type, monomorphized at compile time).
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl RiskClock for SystemClock {
    #[inline]
    fn now_us(&self) -> Timestamp {
        hft_core::now_micros()
    }
}

/// Optional circuit-breaker policy for automatic halts and timed recovery.
#[derive(Debug, Clone)]
pub struct CircuitBreakerPolicy {
    /// Daily equity loss threshold (`starting_balance - equity > threshold`).
    pub daily_loss_threshold: Decimal,
    /// Peak-to-current equity drawdown percentage threshold (`> threshold`).
    pub drawdown_threshold_pct: f64,
    /// Consecutive losing balance updates before tripping (`0` disables this trigger).
    pub consecutive_losses: u32,
    /// Recovery wait duration (minutes) after an automatic trip.
    pub recovery_time_minutes: u64,
    /// Starting equity baseline used for daily-loss and peak-balance tracking.
    pub starting_balance: Decimal,
}

impl Default for CircuitBreakerPolicy {
    fn default() -> Self {
        Self {
            daily_loss_threshold: Decimal::from(3_000),
            drawdown_threshold_pct: 2.0,
            consecutive_losses: 3,
            recovery_time_minutes: 15,
            starting_balance: Decimal::ZERO,
        }
    }
}

/// Optional staleness policy (microseconds) for market data, inference, and execution reports.
#[derive(Debug, Clone)]
pub struct StalenessPolicy {
    /// Maximum allowed age of market data per symbol (microseconds).
    pub market_data_staleness_us: u64,
    /// Maximum allowed age of model inference output (microseconds).
    pub inference_staleness_us: u64,
    /// Maximum allowed age of execution reports (microseconds).
    pub execution_report_staleness_us: u64,
}

impl Default for StalenessPolicy {
    fn default() -> Self {
        Self {
            market_data_staleness_us: 5_000,
            inference_staleness_us: 10_000,
            execution_report_staleness_us: 3_000,
        }
    }
}

/// Optional UTC trading window restriction.
#[derive(Debug, Clone)]
pub struct TradingWindow {
    pub start_hour_utc: u8,
    pub end_hour_utc: u8,
    pub allowed_weekdays: Vec<Weekday>,
    pub market_holidays: Vec<DateTime<Utc>>,
}

/// Live circuit-breaker state.
#[derive(Debug, Clone, Default)]
pub struct CircuitBreakerState {
    pub is_active: bool,
    pub trigger_time: Option<Timestamp>,
    pub trigger_reason: Option<String>,
    pub recovery_time: Option<Timestamp>,
    pub trigger_count_today: u32,
}

/// Structured risk summary report.
#[derive(Debug, Clone)]
pub struct RiskReport {
    pub total_orders_today: u64,
    pub total_rejected_today: u64,
    pub rejection_rate: f64,
    pub rejection_reasons: HashMap<String, u64>,
    pub daily_pnl: Decimal,
    pub consecutive_losses: u32,
    pub circuit_breaker_triggers_today: u32,
    pub is_circuit_breaker_active: bool,
}

/// Unified pre-trade risk configuration.
#[derive(Debug, Clone)]
pub struct PreTradeRiskConfig {
    /// 单品种最大持仓量
    pub max_position_per_symbol: Quantity,
    /// 全局最大名义价值
    pub max_global_notional: Decimal,
    /// 单笔订单最大名义价值（可选）
    pub max_order_notional: Option<Decimal>,
    /// 每秒最大下单数
    pub max_orders_per_second: u32,
    /// 每分钟全局最大下单数（可选）
    pub max_orders_per_minute: Option<u32>,
    /// 每小时全局最大下单数（可选）
    pub max_orders_per_hour: Option<u32>,
    /// 单品种下单后冷却期（毫秒）
    pub order_cooldown_ms: u64,
    /// 全局下单冷却期（毫秒，0 表示禁用）
    pub global_order_cooldown_ms: u64,
    /// 失败订单惩罚冷却期（毫秒，0 表示禁用）
    pub failed_order_penalty_ms: u64,
    /// 数据陈旧度阈值（微秒）
    pub staleness_threshold_us: u64,
    /// 最大日内亏损限额
    pub max_daily_loss: Decimal,
    /// 最大权益回撤百分比
    pub max_drawdown_pct: f64,
    /// Optional explicit starting balance baseline (when None, initialized lazily from first positive equity).
    pub starting_balance: Option<Decimal>,
    /// Optional portfolio-wide cap on distinct symbols with open or opening positions.
    pub max_concurrent_positions: Option<usize>,
    /// Optional explicit notional cap for passive resting PostOnly opening orders separated from
    /// filled-position `max_global_notional`.
    pub max_pending_order_notional: Option<Decimal>,
    /// 是否启用激进模式（跳过速率与冷却检查）
    pub aggressive_mode: bool,
    /// 演练模式（仅记录违规，不拦截订单）
    pub dry_run_mode: bool,
    /// 可选熔断策略
    pub circuit_breaker: Option<CircuitBreakerPolicy>,
    /// 可选行情/推理陈旧度策略
    pub staleness_policy: Option<StalenessPolicy>,
    /// 可选 UTC 交易时间窗口
    pub trading_window: Option<TradingWindow>,
}

impl Default for PreTradeRiskConfig {
    fn default() -> Self {
        Self {
            max_position_per_symbol: Quantity::from_f64(100.0).unwrap(),
            max_global_notional: Decimal::from(1_000_000),
            max_order_notional: None,
            max_orders_per_second: 10,
            max_orders_per_minute: None,
            max_orders_per_hour: None,
            order_cooldown_ms: 100,
            global_order_cooldown_ms: 0,
            failed_order_penalty_ms: 0,
            staleness_threshold_us: 5_000,
            max_daily_loss: Decimal::from(10_000),
            max_drawdown_pct: 5.0,
            starting_balance: None,
            max_concurrent_positions: None,
            max_pending_order_notional: None,
            aggressive_mode: false,
            dry_run_mode: false,
            circuit_breaker: None,
            staleness_policy: None,
            trading_window: None,
        }
    }
}

/// 品种风控状态
#[derive(Debug, Default)]
struct SymbolRiskState {
    /// 最后下单时间戳（微秒）
    last_order_time_us: Option<Timestamp>,
    /// 当前秒内下单计数
    orders_this_second: u32,
    /// 当前秒的时间戳（秒）
    current_second: Option<u64>,
    /// 累计拒单数
    rejected_count: u64,
}

/// Copy-only summary of the last observed `AccountView` metrics, avoiding
/// per-review `AccountView` heap clones on the risk hot path.
#[derive(Debug, Clone, Copy)]
struct AccountMetricsSummary {
    realized_pnl: Decimal,
    unrealized_pnl: Decimal,
    total_pnl: Decimal,
    equity: Decimal,
    drawdown_pct: f64,
    max_drawdown_pct: f64,
}

impl AccountMetricsSummary {
    #[inline]
    fn from_account_with_equity(account: &AccountView, equity: Decimal) -> Self {
        Self {
            realized_pnl: account.realized_pnl,
            unrealized_pnl: account.unrealized_pnl,
            total_pnl: account.total_pnl(),
            equity,
            drawdown_pct: account.drawdown_pct,
            max_drawdown_pct: account.max_drawdown_pct,
        }
    }
}

#[inline]
fn position_abs_notional(position: &Position) -> Decimal {
    (position.avg_price.0 * position.quantity.0 + position.unrealized_pnl).abs()
}

/// Cached projected position entry indexed directly by [`InstrumentSlot`].
#[derive(Clone)]
struct ProjectedSlotPosition {
    position: Position,
    abs_notional: Decimal,
}

/// Reusable O(1) slot-indexed scratch buffer for intra-batch projected position overlays.
/// Touched slots are tracked in `dirty` so cleanup between batches is O(batch_symbols)
/// with zero heap allocation or hash probing after warmup.
#[derive(Default)]
struct OverlayScratch {
    slots: Vec<Option<ProjectedSlotPosition>>,
    dirty: Vec<usize>,
}

impl OverlayScratch {
    #[inline]
    fn clear_dirty(&mut self) {
        for idx in self.dirty.drain(..) {
            if let Some(slot) = self.slots.get_mut(idx) {
                *slot = None;
            }
        }
    }

    #[inline]
    fn ensure_len(&mut self, len: usize) {
        if self.slots.len() < len {
            self.slots.resize_with(len, || None);
        }
    }
}

/// Zero-`AccountView`-clone, slot-indexed overlay tracking intra-batch projected fills and O(1)
/// aggregate notional and active-symbol counts without per-intent hash lookups.
///
/// Every position from `account.positions` is loaded into `scratch.slots[slot]` once at batch
/// start (alongside its precomputed `abs_notional`), so per-intent `position_at` and
/// `record_fill_at` never touch `account.positions` (SipHash) again.
struct ProjectedPositionOverlay {
    scratch: OverlayScratch,
    base_equity: Decimal,
    total_position_notional: Decimal,
    active_position_count: usize,
}

impl ProjectedPositionOverlay {
    fn from_account(
        account: &AccountView,
        mut scratch: OverlayScratch,
        mut resolve_slot: impl FnMut(&Symbol) -> InstrumentSlot,
    ) -> Self {
        scratch.clear_dirty();
        let mut equity_positions = Decimal::ZERO;
        let mut total_position_notional = Decimal::ZERO;
        let mut active_position_count = 0usize;
        if !account.positions.is_empty() {
            for (symbol, position) in &account.positions {
                let signed_val =
                    position.avg_price.0 * position.quantity.0 + position.unrealized_pnl;
                let abs_notional = signed_val.abs();
                equity_positions += signed_val;
                total_position_notional += abs_notional;
                if position.quantity.0 != Decimal::ZERO {
                    active_position_count += 1;
                }
                let slot = resolve_slot(symbol);
                let idx = slot.index();
                scratch.ensure_len(idx + 1);
                scratch.slots[idx] = Some(ProjectedSlotPosition {
                    position: position.clone(),
                    abs_notional,
                });
                scratch.dirty.push(idx);
            }
        }
        Self {
            scratch,
            base_equity: account.cash_balance + equity_positions,
            total_position_notional,
            active_position_count,
        }
    }

    #[cfg(test)]
    fn new_readonly(account: &AccountView) -> Self {
        let mut equity_positions = Decimal::ZERO;
        let mut total_position_notional = Decimal::ZERO;
        let mut active_position_count = 0usize;
        for position in account.positions.values() {
            let signed_val = position.avg_price.0 * position.quantity.0 + position.unrealized_pnl;
            equity_positions += signed_val;
            total_position_notional += signed_val.abs();
            if position.quantity.0 != Decimal::ZERO {
                active_position_count += 1;
            }
        }
        Self {
            scratch: OverlayScratch::default(),
            base_equity: account.cash_balance + equity_positions,
            total_position_notional,
            active_position_count,
        }
    }

    #[inline]
    fn into_scratch(mut self) -> OverlayScratch {
        self.scratch.clear_dirty();
        self.scratch
    }

    /// O(1) direct slice lookup returning `(position, cached_abs_notional)` with zero hashing.
    #[inline]
    fn position_at(&self, slot: InstrumentSlot) -> (Option<&Position>, Option<Decimal>) {
        if let Some(Some(entry)) = self.scratch.slots.get(slot.index()) {
            return (Some(&entry.position), Some(entry.abs_notional));
        }
        (None, None)
    }

    #[inline]
    fn other_notional_with_pos(
        &self,
        current_pos: Option<&Position>,
        cached_abs_notional: Option<Decimal>,
    ) -> Decimal {
        let sym_notional = cached_abs_notional
            .unwrap_or_else(|| current_pos.map_or(Decimal::ZERO, position_abs_notional));
        self.total_position_notional - sym_notional
    }

    fn record_fill_at(
        &mut self,
        slot: InstrumentSlot,
        approved: &OrderIntent,
        precomputed_new_abs: Option<Decimal>,
    ) {
        let idx = slot.index();
        self.scratch.ensure_len(idx + 1);
        let signed_quantity = match approved.side {
            Side::Buy => approved.quantity.0,
            Side::Sell => -approved.quantity.0,
        };
        if let Some(entry) = self.scratch.slots[idx].as_mut() {
            let old_abs = entry.abs_notional;
            let was_active = entry.position.quantity.0 != Decimal::ZERO;
            entry.position.quantity.0 += signed_quantity;
            if let Some(price) = approved.price {
                entry.position.avg_price = price;
            }
            let new_abs = match precomputed_new_abs {
                Some(abs) if entry.position.unrealized_pnl.is_zero() => abs,
                _ => position_abs_notional(&entry.position),
            };
            entry.abs_notional = new_abs;
            let is_active = entry.position.quantity.0 != Decimal::ZERO;
            self.total_position_notional = self.total_position_notional - old_abs + new_abs;
            if !was_active && is_active {
                self.active_position_count += 1;
            } else if was_active && !is_active {
                self.active_position_count = self.active_position_count.saturating_sub(1);
            }
            return;
        }
        let pos = Position {
            symbol: approved.symbol.clone(),
            quantity: Quantity(signed_quantity),
            avg_price: approved.price.unwrap_or_else(Price::zero),
            unrealized_pnl: Decimal::ZERO,
            realized_pnl: Decimal::ZERO,
        };
        let new_abs = precomputed_new_abs.unwrap_or_else(|| position_abs_notional(&pos));
        let is_active = pos.quantity.0 != Decimal::ZERO;
        self.total_position_notional += new_abs;
        if is_active {
            self.active_position_count += 1;
        }
        self.scratch.slots[idx] = Some(ProjectedSlotPosition {
            position: pos,
            abs_notional: new_abs,
        });
        self.scratch.dirty.push(idx);
    }
}

/// Precomputed batch-invariant checks shared across all intents reviewed at the same
/// `(real_account, now_us)` without altering error wording or side effects.
struct BatchRiskContext {
    now_us: Timestamp,
    now_second: u64,
    base_equity: Decimal,
    cb_ok: Option<bool>,
    trading_window_err: Option<String>,
    daily_loss_err: Option<String>,
    drawdown_err: Option<String>,
    inference_staleness_err: Option<String>,
}

/// Single canonical pre-trade risk manager parameterized by a zero-sized monomorphized clock.
pub struct DefaultRiskManager<C: RiskClock = SystemClock> {
    config: PreTradeRiskConfig,
    clock: C,
    /// Compact symbol interning table mapping `Symbol -> InstrumentSlot` for O(1) dense indexing.
    symbol_slots: FnvHashMap<Symbol, InstrumentSlot>,
    symbol_states: Vec<SymbolRiskState>,
    orders_this_second: u32,
    orders_this_minute: u32,
    orders_this_hour: u32,
    current_second: Option<u64>,
    current_minute: Option<u64>,
    current_hour: Option<u64>,
    last_global_order_time_us: Option<Timestamp>,
    last_failed_order_time_us: Option<Timestamp>,
    last_account_metrics: Option<AccountMetricsSummary>,
    last_account_update_us: Timestamp,
    daily_realized_pnl: Decimal,
    starting_balance: Decimal,
    balance_initialized: bool,
    current_utc_day: Option<u64>,
    peak_balance: Decimal,
    consecutive_losses: u32,
    last_loss_time_us: Option<Timestamp>,
    last_market_data_time: Vec<Option<Timestamp>>,
    has_market_data_timestamps: bool,
    last_inference_time: Option<Timestamp>,
    circuit_breaker: CircuitBreakerState,
    total_orders_today: u64,
    total_rejected_today: u64,
    rejection_reasons: FnvHashMap<String, u64>,
    submit_reject_policy: SubmitRejectPolicy,
    /// Reused intra-batch slot-indexed projected position overlay (zero heap alloc after warmup).
    overlay_scratch: OverlayScratch,
}

impl DefaultRiskManager<SystemClock> {
    pub fn new(config: PreTradeRiskConfig) -> Self {
        Self::with_clock(config, SystemClock)
    }
}

impl<C: RiskClock> DefaultRiskManager<C> {
    pub fn with_clock(config: PreTradeRiskConfig, clock: C) -> Self {
        let configured_balance = config
            .starting_balance
            .filter(|bal| *bal > Decimal::ZERO)
            .or_else(|| {
                config
                    .circuit_breaker
                    .as_ref()
                    .map(|cb| cb.starting_balance)
                    .filter(|bal| *bal > Decimal::ZERO)
            });
        let (starting_balance, balance_initialized) = match configured_balance {
            Some(bal) => (bal, true),
            None => (Decimal::ZERO, false),
        };
        Self {
            config,
            clock,
            symbol_slots: FnvHashMap::default(),
            symbol_states: Vec::new(),
            orders_this_second: 0,
            orders_this_minute: 0,
            orders_this_hour: 0,
            current_second: None,
            current_minute: None,
            current_hour: None,
            last_global_order_time_us: None,
            last_failed_order_time_us: None,
            last_account_metrics: None,
            last_account_update_us: 0,
            daily_realized_pnl: Decimal::ZERO,
            starting_balance,
            balance_initialized,
            current_utc_day: None,
            peak_balance: starting_balance,
            consecutive_losses: 0,
            last_loss_time_us: None,
            last_market_data_time: Vec::new(),
            has_market_data_timestamps: false,
            last_inference_time: None,
            circuit_breaker: CircuitBreakerState::default(),
            total_orders_today: 0,
            total_rejected_today: 0,
            rejection_reasons: FnvHashMap::default(),
            submit_reject_policy: SubmitRejectPolicy::default(),
            overlay_scratch: OverlayScratch::default(),
        }
    }

    /// Pre-registers `symbol` and returns its dense [`InstrumentSlot`] index.
    #[inline]
    pub fn register_symbol_slot(&mut self, symbol: &Symbol) -> InstrumentSlot {
        self.resolve_or_insert_symbol_slot(symbol)
    }

    /// Looks up the dense [`InstrumentSlot`] assigned to `symbol`, if already registered.
    #[inline]
    pub fn symbol_slot(&self, symbol: &Symbol) -> Option<InstrumentSlot> {
        self.symbol_slots.get(symbol).copied()
    }

    #[inline]
    fn resolve_or_insert_symbol_slot(&mut self, symbol: &Symbol) -> InstrumentSlot {
        if let Some(&slot) = self.symbol_slots.get(symbol) {
            return slot;
        }
        let slot = InstrumentSlot::new(
            u32::try_from(self.symbol_states.len()).expect("risk symbol slot count exceeds u32"),
        );
        self.symbol_slots.insert(symbol.clone(), slot);
        self.symbol_states.push(SymbolRiskState::default());
        self.last_market_data_time.push(None);
        slot
    }

    fn build_projected_overlay(&mut self, account: &AccountView) -> ProjectedPositionOverlay {
        let scratch = std::mem::take(&mut self.overlay_scratch);
        ProjectedPositionOverlay::from_account(account, scratch, |sym| {
            self.resolve_or_insert_symbol_slot(sym)
        })
    }

    pub fn clock(&self) -> &C {
        &self.clock
    }

    pub fn circuit_breaker_state(&self) -> &CircuitBreakerState {
        &self.circuit_breaker
    }

    fn effective_market_data_staleness_us(&self) -> u64 {
        self.config
            .staleness_policy
            .as_ref()
            .map_or(self.config.staleness_threshold_us, |policy| {
                policy.market_data_staleness_us
            })
    }

    fn effective_inference_staleness_us(&self) -> u64 {
        self.config
            .staleness_policy
            .as_ref()
            .map_or(self.config.staleness_threshold_us, |policy| {
                policy.inference_staleness_us
            })
    }

    #[inline]
    fn advance_global_buckets(&mut self, now_us: Timestamp) -> u64 {
        let now_second = now_us / 1_000_000;
        let now_minute = now_second / 60;
        let now_hour = now_minute / 60;

        if self.current_second.is_none_or(|prev| now_second > prev) {
            self.current_second = Some(now_second);
            self.orders_this_second = 0;
        }
        if self.current_minute.is_none_or(|prev| now_minute > prev) {
            self.current_minute = Some(now_minute);
            self.orders_this_minute = 0;
        }
        if self.current_hour.is_none_or(|prev| now_hour > prev) {
            self.current_hour = Some(now_hour);
            self.orders_this_hour = 0;
        }
        now_second
    }

    #[inline]
    fn advance_symbol_bucket_slot(
        &mut self,
        slot: InstrumentSlot,
        now_second: u64,
    ) -> &mut SymbolRiskState {
        let state = &mut self.symbol_states[slot.index()];
        if state.current_second.is_none_or(|prev| now_second > prev) {
            state.current_second = Some(now_second);
            state.orders_this_second = 0;
        }
        state
    }

    /// 检查熔断器状态（显式时间戳，绝不读取墙钟）。
    pub fn check_circuit_breaker_at(
        &mut self,
        account: &AccountView,
        now_us: Timestamp,
    ) -> Result<(), String> {
        self.check_circuit_breaker_with_equity(account.equity(), now_us)
    }

    fn check_circuit_breaker_with_equity(
        &mut self,
        current_balance: Decimal,
        now_us: Timestamp,
    ) -> Result<(), String> {
        if let Some(recovery_time) = self.circuit_breaker.recovery_time {
            if now_us < recovery_time {
                let remaining_mins = recovery_time.saturating_sub(now_us) / 60_000_000;
                return Err(format!("熔断器激活中，恢复时间：{}分钟后", remaining_mins));
            }
            self.circuit_breaker.is_active = false;
            self.circuit_breaker.recovery_time = None;
            info!("熔断器已恢复正常");
        }

        if self.circuit_breaker.is_active {
            return Err("熔断器已激活，禁止交易".to_string());
        }

        let Some(policy) = self.config.circuit_breaker.as_ref() else {
            return Ok(());
        };

        if !self.balance_initialized && current_balance > Decimal::ZERO {
            self.starting_balance = current_balance;
            self.peak_balance = current_balance;
            self.balance_initialized = true;
        }
        let (daily_loss, drawdown_pct) = if self.balance_initialized {
            let daily_loss = self.starting_balance - current_balance;
            let drawdown_pct = if self.peak_balance > Decimal::ZERO
                && current_balance < self.peak_balance
            {
                hft_core::decimal_to_f64_fast(
                    (self.peak_balance - current_balance) / self.peak_balance * Decimal::from(100),
                )
                .unwrap_or(0.0)
            } else {
                0.0
            };
            (daily_loss, drawdown_pct)
        } else {
            (Decimal::ZERO, 0.0)
        };

        let trigger_reason = if self.balance_initialized && daily_loss > policy.daily_loss_threshold
        {
            Some(format!("日内亏损超限: {}", daily_loss))
        } else if self.balance_initialized && drawdown_pct > policy.drawdown_threshold_pct {
            Some(format!("回撤超限: {:.2}%", drawdown_pct))
        } else if policy.consecutive_losses > 0
            && self.consecutive_losses >= policy.consecutive_losses
        {
            Some(format!("连续亏损: {}", self.consecutive_losses))
        } else {
            None
        };

        if let Some(reason) = trigger_reason {
            let recovery_minutes = policy.recovery_time_minutes;
            self.trigger_circuit_breaker(reason, recovery_minutes, now_us);
            return Err("触发熔断器，停止交易".to_string());
        }

        Ok(())
    }

    fn trigger_circuit_breaker(
        &mut self,
        reason: String,
        recovery_time_minutes: u64,
        now_us: Timestamp,
    ) {
        let recovery_duration_us = recovery_time_minutes
            .saturating_mul(60)
            .saturating_mul(1_000_000);
        self.circuit_breaker.is_active = true;
        self.circuit_breaker.trigger_time = Some(now_us);
        self.circuit_breaker.trigger_reason = Some(reason.clone());
        self.circuit_breaker.recovery_time = Some(now_us.saturating_add(recovery_duration_us));
        self.circuit_breaker.trigger_count_today =
            self.circuit_breaker.trigger_count_today.saturating_add(1);

        error!("🔴 风控熔断器激活: {}", reason);
        *self
            .rejection_reasons
            .entry("circuit_breaker".to_string())
            .or_insert(0) += 1;
    }

    /// 检查 UTC 交易时间窗口（完全基于显式 `now_us` 推导，绝不读取系统墙钟）。
    pub fn check_trading_window_at(&self, now_us: Timestamp) -> Result<(), String> {
        let Some(ref window) = self.config.trading_window else {
            return Ok(());
        };
        let secs =
            i64::try_from(now_us / 1_000_000).map_err(|_| "交易时间窗口时间戳溢出".to_string())?;
        let nsecs = ((now_us % 1_000_000) * 1_000) as u32;
        let now = DateTime::<Utc>::from_timestamp(secs, nsecs)
            .ok_or_else(|| "交易时间窗口时间戳无效".to_string())?;

        let current_hour = now.hour() as u8;
        let current_weekday = now.weekday();

        if !window.allowed_weekdays.contains(&current_weekday) {
            return Err("非交易日".to_string());
        }
        if current_hour < window.start_hour_utc || current_hour >= window.end_hour_utc {
            return Err("非交易时间".to_string());
        }
        let today = now.date_naive();
        for holiday in &window.market_holidays {
            if holiday.date_naive() == today {
                return Err("市场假期".to_string());
            }
        }
        Ok(())
    }

    /// 检查下单频率与冷却期（显式时间戳 + `saturating_sub` 防下溢）。
    pub fn check_rate_limit_at(
        &mut self,
        symbol: &Symbol,
        now_us: Timestamp,
    ) -> Result<(), String> {
        let now_second = self.advance_global_buckets(now_us);
        let slot = self.resolve_or_insert_symbol_slot(symbol);
        self.check_rate_limit_slot(slot, now_us, now_second)
    }

    fn check_rate_limit_slot(
        &mut self,
        slot: InstrumentSlot,
        now_us: Timestamp,
        now_second: u64,
    ) -> Result<(), String> {
        let (symbol_orders_this_second, last_order_time_us) = {
            let state = self.advance_symbol_bucket_slot(slot, now_second);
            (state.orders_this_second, state.last_order_time_us)
        };

        if symbol_orders_this_second >= self.config.max_orders_per_second {
            return Err(format!(
                "超过每秒下单限制: {} >= {}",
                symbol_orders_this_second, self.config.max_orders_per_second
            ));
        }

        if let Some(max_per_minute) = self.config.max_orders_per_minute {
            if self.orders_this_minute >= max_per_minute {
                return Err(format!(
                    "超过每分钟下单限制: {} >= {}",
                    self.orders_this_minute, max_per_minute
                ));
            }
        }

        if let Some(max_per_hour) = self.config.max_orders_per_hour {
            if self.orders_this_hour >= max_per_hour {
                return Err(format!(
                    "超过每小时下单限制: {} >= {}",
                    self.orders_this_hour, max_per_hour
                ));
            }
        }

        if self.config.global_order_cooldown_ms > 0 {
            if let Some(last_global_us) = self.last_global_order_time_us {
                let cooldown_us = self.config.global_order_cooldown_ms.saturating_mul(1_000);
                let elapsed_us = now_us.saturating_sub(last_global_us);
                if elapsed_us < cooldown_us {
                    let remaining_ms = cooldown_us.saturating_sub(elapsed_us) / 1_000;
                    return Err(format!(
                        "全局冷却期未结束: {}ms < {}ms (剩余{}ms)",
                        elapsed_us / 1_000,
                        self.config.global_order_cooldown_ms,
                        remaining_ms
                    ));
                }
            }
        }

        if self.config.failed_order_penalty_ms > 0 {
            if let Some(last_failed_us) = self.last_failed_order_time_us {
                let penalty_us = self.config.failed_order_penalty_ms.saturating_mul(1_000);
                let elapsed_us = now_us.saturating_sub(last_failed_us);
                if elapsed_us < penalty_us {
                    let remaining_ms = penalty_us.saturating_sub(elapsed_us) / 1_000;
                    return Err(format!(
                        "失败订单惩罚冷却期未结束: {}ms < {}ms (剩余{}ms)",
                        elapsed_us / 1_000,
                        self.config.failed_order_penalty_ms,
                        remaining_ms
                    ));
                }
            }
        }

        if self.config.order_cooldown_ms > 0 {
            if let Some(last_order_us) = last_order_time_us {
                let cooldown_us = self.config.order_cooldown_ms.saturating_mul(1_000);
                let elapsed_us = now_us.saturating_sub(last_order_us);
                if elapsed_us < cooldown_us {
                    let remaining_ms = cooldown_us.saturating_sub(elapsed_us) / 1_000;
                    return Err(format!(
                        "冷却期未结束: {}ms < {}ms (剩余{}ms)",
                        elapsed_us / 1_000,
                        self.config.order_cooldown_ms,
                        remaining_ms
                    ));
                }
            }
        }

        Ok(())
    }

    #[inline]
    fn check_market_staleness_slot(
        &self,
        slot: InstrumentSlot,
        now_us: Timestamp,
    ) -> Result<(), String> {
        if !self.has_market_data_timestamps {
            return Ok(());
        }
        if let Some(last_market_us) = self.last_market_data_time[slot.index()] {
            if now_us < last_market_us {
                let skew_us = last_market_us.saturating_sub(now_us);
                return Err(format!("行情数据时间戳超前当前时钟: {}μs", skew_us));
            }
            let threshold_us = self.effective_market_data_staleness_us();
            let staleness_us = now_us.saturating_sub(last_market_us);
            if staleness_us > threshold_us {
                return Err(format!(
                    "行情数据过期: {}μs > {}μs",
                    staleness_us, threshold_us
                ));
            }
        }
        Ok(())
    }

    #[inline]
    fn check_market_staleness_at(&self, symbol: &Symbol, now_us: Timestamp) -> Result<(), String> {
        if !self.has_market_data_timestamps {
            return Ok(());
        }
        if let Some(slot) = self.symbol_slot(symbol) {
            return self.check_market_staleness_slot(slot, now_us);
        }
        Ok(())
    }

    #[inline]
    fn check_inference_staleness_at(&self, now_us: Timestamp) -> Result<(), String> {
        if let Some(last_inference_us) = self.last_inference_time {
            if now_us < last_inference_us {
                let skew_us = last_inference_us.saturating_sub(now_us);
                return Err(format!("推理数据时间戳超前当前时钟: {}μs", skew_us));
            }
            let threshold_us = self.effective_inference_staleness_us();
            let staleness_us = now_us.saturating_sub(last_inference_us);
            if staleness_us > threshold_us {
                return Err(format!(
                    "推理数据过期: {}μs > {}μs",
                    staleness_us, threshold_us
                ));
            }
        }
        Ok(())
    }

    /// 检查行情与推理数据陈旧度（时钟回拨或超前时间戳按 fail-closed 拒绝）。
    pub fn check_staleness_at(&self, symbol: &Symbol, now_us: Timestamp) -> Result<(), String> {
        self.check_market_staleness_at(symbol, now_us)?;
        self.check_inference_staleness_at(now_us)
    }

    /// 检查单笔订单名义价值限额（若已配置），复用已计算的 `order_notional`。
    #[inline]
    fn check_order_notional_precomputed(
        &self,
        order_notional: Option<Decimal>,
    ) -> Result<(), String> {
        let Some(max_order_notional) = self.config.max_order_notional else {
            return Ok(());
        };
        if let Some(notional) = order_notional {
            if notional > max_order_notional {
                return Err(format!(
                    "单笔订单金额超限: {} > {}",
                    notional, max_order_notional
                ));
            }
        }
        Ok(())
    }

    /// 检查持仓限额（O(1) 增量叠加视图）
    #[cfg(test)]
    fn check_position_limits(
        &self,
        intent: &OrderIntent,
        account: &AccountView,
    ) -> Result<(), String> {
        let overlay = ProjectedPositionOverlay::new_readonly(account);
        let current_pos = account.positions.get(&intent.symbol);
        let order_notional = intent.price.map(|p| p.0 * intent.quantity.0);
        self.check_position_limits_with_pos(intent, current_pos, None, &overlay, order_notional)
            .map(|_| ())
    }

    /// Returns `Ok(Some(new_sym_notional))` when `intent.price.is_some()` and exposure did not
    /// shrink (reused directly by `ProjectedPositionOverlay::record_fill_at` when `unrealized_pnl == 0`),
    /// or `Ok(None)` when reducing exposure or using non-price fallback.
    fn check_position_limits_with_pos(
        &self,
        intent: &OrderIntent,
        current_pos: Option<&Position>,
        cached_abs_notional: Option<Decimal>,
        overlay: &ProjectedPositionOverlay,
        order_notional: Option<Decimal>,
    ) -> Result<Option<Decimal>, String> {
        let current_position = current_pos.map_or(Quantity::zero(), |p| p.quantity);

        let new_position = match intent.side {
            hft_core::Side::Buy => Quantity(current_position.0 + intent.quantity.0),
            hft_core::Side::Sell => Quantity(current_position.0 - intent.quantity.0),
        };

        if new_position.0.abs() > self.config.max_position_per_symbol.0 {
            return Err(format!(
                "超过单品种持仓限额: {:.4} > {:.4}",
                new_position.0, self.config.max_position_per_symbol.0
            ));
        }

        // Orders that strictly reduce signed exposure must remain available even
        // when another position has already pushed the account over its cap.
        if new_position.0.abs() < current_position.0.abs() {
            return Ok(None);
        }

        let new_sym_notional = if current_position.0.is_zero() {
            if let Some(notional) = order_notional {
                notional.abs()
            } else {
                return Err("无法计算无价格新敞口的全局名义价值".to_string());
            }
        } else {
            let reference_price = intent
                .price
                .map(|price| price.0)
                .or_else(|| {
                    current_pos.and_then(|position| {
                        if position.quantity.0 == Decimal::ZERO {
                            None
                        } else {
                            Some(
                                position.avg_price.0
                                    + position.unrealized_pnl / position.quantity.0,
                            )
                        }
                    })
                })
                .ok_or_else(|| "无法计算无价格新敞口的全局名义价值".to_string())?;
            reference_price.abs() * new_position.0.abs()
        };
        let other_notional = overlay.other_notional_with_pos(current_pos, cached_abs_notional);
        let projected_notional = other_notional + new_sym_notional;

        if projected_notional > self.config.max_global_notional {
            return Err(format!(
                "超过全局名义价值限额: {:.2} > {:.2}",
                projected_notional, self.config.max_global_notional
            ));
        }

        Ok(intent.price.map(|_| new_sym_notional))
    }

    #[inline]
    fn check_max_concurrent_positions_with_pos(
        &self,
        current_pos: Option<&Position>,
        overlay: &ProjectedPositionOverlay,
    ) -> Result<(), String> {
        let Some(cap) = self.config.max_concurrent_positions else {
            return Ok(());
        };
        let has_existing_position = current_pos.is_some_and(|p| p.quantity.0 != Decimal::ZERO);
        if has_existing_position {
            return Ok(());
        }
        if overlay.active_position_count >= cap {
            return Err(format!(
                "超过最大并发持仓品种数: {} >= {}",
                overlay.active_position_count, cap
            ));
        }
        Ok(())
    }

    #[inline]
    fn is_valid_reduce_only_close_with_pos(
        intent: &OrderIntent,
        current_pos: Option<&Position>,
    ) -> bool {
        let current_qty = current_pos.map_or(Decimal::ZERO, |p| p.quantity.0);
        if current_qty == Decimal::ZERO || intent.quantity.0 <= Decimal::ZERO {
            return false;
        }
        let opposite_side = (current_qty > Decimal::ZERO && intent.side == hft_core::Side::Sell)
            || (current_qty < Decimal::ZERO && intent.side == hft_core::Side::Buy);
        opposite_side && intent.quantity.0 <= current_qty.abs()
    }

    /// 检查日内亏损
    fn check_daily_loss(&self, account: &AccountView) -> Result<(), String> {
        if self.config.max_daily_loss < Decimal::ZERO {
            return Err("最大日内亏损配置不能为负数".to_string());
        }
        let total_pnl = account.realized_pnl + account.unrealized_pnl;

        if total_pnl <= -self.config.max_daily_loss {
            return Err(format!(
                "超过日内最大亏损: {:.2} <= -{:.2}",
                total_pnl, self.config.max_daily_loss
            ));
        }

        Ok(())
    }

    fn check_drawdown(&self, account: &AccountView) -> Result<(), String> {
        if !self.config.max_drawdown_pct.is_finite()
            || !(0.0..=100.0).contains(&self.config.max_drawdown_pct)
        {
            return Err("最大回撤配置必须在 0 到 100 之间".to_string());
        }
        if !account.drawdown_pct.is_finite() || account.drawdown_pct >= self.config.max_drawdown_pct
        {
            return Err(format!(
                "超过最大回撤: {:.4}% >= {:.4}%",
                account.drawdown_pct, self.config.max_drawdown_pct
            ));
        }

        Ok(())
    }

    /// 更新风控状态（显式时间戳）。
    pub fn update_state_at(&mut self, symbol: &Symbol, now_us: Timestamp) {
        let now_second = self.advance_global_buckets(now_us);
        let slot = self.resolve_or_insert_symbol_slot(symbol);
        self.update_state_slot(slot, now_us, now_second);
    }

    #[inline]
    fn update_state_slot(&mut self, slot: InstrumentSlot, now_us: Timestamp, now_second: u64) {
        let state = self.advance_symbol_bucket_slot(slot, now_second);
        state.last_order_time_us = Some(
            state
                .last_order_time_us
                .map_or(now_us, |prev| prev.max(now_us)),
        );
        state.orders_this_second = state.orders_this_second.saturating_add(1);

        self.last_global_order_time_us = Some(
            self.last_global_order_time_us
                .map_or(now_us, |prev| prev.max(now_us)),
        );
        self.orders_this_second = self.orders_this_second.saturating_add(1);
        self.orders_this_minute = self.orders_this_minute.saturating_add(1);
        self.orders_this_hour = self.orders_this_hour.saturating_add(1);
        self.total_orders_today = self.total_orders_today.saturating_add(1);
    }

    /// 使用配置时钟更新风控状态。
    pub fn update_state(&mut self, symbol: &Symbol) {
        let now_us = self.clock.now_us();
        self.update_state_at(symbol, now_us);
    }

    fn record_rejection(&mut self, reason: &str) {
        self.total_rejected_today = self.total_rejected_today.saturating_add(1);
        *self
            .rejection_reasons
            .entry(reason.to_string())
            .or_insert(0) += 1;
    }

    /// 更新行情数据时间戳（外部调用）。
    pub fn update_market_data_timestamp(&mut self, symbol: Symbol, timestamp: Timestamp) {
        let slot = self.resolve_or_insert_symbol_slot(&symbol);
        self.last_market_data_time[slot.index()] = Some(timestamp);
        self.has_market_data_timestamps = true;
    }

    /// 更新推理时间戳（外部调用）。
    pub fn update_inference_timestamp(&mut self, timestamp: Timestamp) {
        self.last_inference_time = Some(timestamp);
    }

    /// 更新账户余额与 PnL 统计（显式时间戳）。
    pub fn update_account_balance_at(
        &mut self,
        current_balance: Decimal,
        realized_pnl_delta: Decimal,
        now_us: Timestamp,
    ) {
        if !self.balance_initialized && current_balance > Decimal::ZERO {
            self.starting_balance = current_balance;
            self.peak_balance = current_balance;
            self.balance_initialized = true;
        }
        if current_balance > self.peak_balance {
            self.peak_balance = current_balance;
        }
        self.daily_realized_pnl += realized_pnl_delta;

        if realized_pnl_delta < Decimal::ZERO {
            self.consecutive_losses = self.consecutive_losses.saturating_add(1);
            self.last_loss_time_us = Some(now_us);
        } else if realized_pnl_delta > Decimal::ZERO {
            self.consecutive_losses = 0;
        }

        if let Some(policy) = &self.config.circuit_breaker {
            let drawdown = if self.peak_balance > Decimal::ZERO {
                ((self.peak_balance - current_balance) / self.peak_balance * Decimal::from(100))
                    .to_f64()
                    .unwrap_or(0.0)
            } else {
                0.0
            };
            if drawdown > policy.drawdown_threshold_pct {
                warn!(
                    "⚠️ 当前回撤 {:.2}% 接近熔断阈值 {:.2}%",
                    drawdown, policy.drawdown_threshold_pct
                );
            }
            if policy.consecutive_losses > 0 && self.consecutive_losses >= policy.consecutive_losses
            {
                warn!("⚠️ 连续亏损 {} 次，达到熔断阈值", self.consecutive_losses);
            }
        }
    }

    /// 使用配置时钟更新账户余额与 PnL 统计。
    pub fn update_account_balance(
        &mut self,
        current_balance: Decimal,
        realized_pnl_delta: Decimal,
    ) {
        let now_us = self.clock.now_us();
        self.update_account_balance_at(current_balance, realized_pnl_delta, now_us);
    }

    /// 重置每日统计（日切时调用）。
    pub fn reset_daily_stats(&mut self, starting_balance: Decimal) {
        self.daily_realized_pnl = Decimal::ZERO;
        self.starting_balance = starting_balance;
        self.balance_initialized = starting_balance > Decimal::ZERO;
        self.peak_balance = starting_balance;
        self.consecutive_losses = 0;
        self.total_orders_today = 0;
        self.total_rejected_today = 0;
        self.rejection_reasons.clear();
        self.circuit_breaker.trigger_count_today = 0;

        info!("📊 每日风控统计已重置，起始资金: {}", starting_balance);
    }

    fn rollover_utc_day_if_needed(&mut self, equity: Decimal, now_us: Timestamp) {
        const US_PER_DAY: u64 = 86_400_000_000;
        let utc_day = now_us / US_PER_DAY;
        match self.current_utc_day {
            None => {
                self.current_utc_day = Some(utc_day);
            }
            Some(prev_day) if utc_day > prev_day => {
                self.current_utc_day = Some(utc_day);
                let baseline = if equity > Decimal::ZERO {
                    equity
                } else {
                    self.starting_balance
                };
                let preserved_peak = self.peak_balance.max(baseline);
                self.daily_realized_pnl = Decimal::ZERO;
                self.starting_balance = baseline;
                self.balance_initialized = baseline > Decimal::ZERO;
                self.peak_balance = preserved_peak;
                self.consecutive_losses = 0;
                self.total_orders_today = 0;
                self.total_rejected_today = 0;
                self.rejection_reasons.clear();
                self.circuit_breaker.trigger_count_today = 0;
                info!(
                    utc_day,
                    starting_balance = %baseline,
                    peak_balance = %preserved_peak,
                    "UTC 日切重置日内风控统计"
                );
            }
            Some(_) => {}
        }
    }

    /// 获取结构化风控统计报告。
    pub fn get_risk_report(&self) -> RiskReport {
        let total_attempts = self
            .total_orders_today
            .saturating_add(self.total_rejected_today);
        RiskReport {
            total_orders_today: self.total_orders_today,
            total_rejected_today: self.total_rejected_today,
            rejection_rate: if total_attempts > 0 {
                self.total_rejected_today as f64 / total_attempts as f64 * 100.0
            } else {
                0.0
            },
            rejection_reasons: self
                .rejection_reasons
                .iter()
                .map(|(k, &v)| (k.clone(), v))
                .collect(),
            daily_pnl: self.daily_realized_pnl,
            consecutive_losses: self.consecutive_losses,
            circuit_breaker_triggers_today: self.circuit_breaker.trigger_count_today,
            is_circuit_breaker_active: self.circuit_breaker.is_active,
        }
    }

    /// 手动紧急停止（显式时间戳）。
    pub fn emergency_stop_at(&mut self, now_us: Timestamp) -> Result<(), HftError> {
        warn!("风控紧急停止触发！");
        self.config.max_position_per_symbol = Quantity::zero();
        self.config.max_global_notional = Decimal::ZERO;
        self.config.max_orders_per_second = 0;
        if self.config.max_order_notional.is_some() {
            self.config.max_order_notional = Some(Decimal::ZERO);
        }
        self.circuit_breaker.is_active = true;
        self.circuit_breaker.trigger_time = Some(now_us);
        self.circuit_breaker.trigger_reason = Some("manual_emergency_stop".to_string());
        self.circuit_breaker.recovery_time = None;
        Ok(())
    }

    /// 使用显式时间戳审核一批订单意图（完全确定性，不访问墙钟）。
    pub fn review_with_spec_at(
        &mut self,
        intents: Vec<OrderIntent>,
        account: &AccountView,
        venue: &VenueSpec,
        now_us: Timestamp,
    ) -> Vec<OrderIntent> {
        let total = intents.len();
        self.review_iter_at(
            intents.into_iter().map(|intent| (intent, false)),
            total,
            account,
            venue,
            now_us,
        )
    }

    fn build_batch_context(
        &mut self,
        account: &AccountView,
        base_equity: Decimal,
        now_us: Timestamp,
    ) -> BatchRiskContext {
        let now_second = self.advance_global_buckets(now_us);
        BatchRiskContext {
            now_us,
            now_second,
            base_equity,
            cb_ok: None,
            trading_window_err: self.check_trading_window_at(now_us).err(),
            daily_loss_err: self.check_daily_loss(account).err(),
            drawdown_err: self.check_drawdown(account).err(),
            inference_staleness_err: self.check_inference_staleness_at(now_us).err(),
        }
    }

    fn review_single_intent_at(
        &mut self,
        mut intent: OrderIntent,
        reduce_only_requested: bool,
        overlay: &ProjectedPositionOverlay,
        batch: &mut BatchRiskContext,
        venue: &VenueSpec,
    ) -> Option<(OrderIntent, InstrumentSlot, Option<Decimal>)> {
        // 第一步：精度标准化
        if let Some(price) = intent.price {
            intent.price = Some(PrecisionNormalizer::normalize_price(price, venue.tick_size));
        }
        intent.quantity = PrecisionNormalizer::normalize_quantity(intent.quantity, venue.lot_size);

        let slot = self.resolve_or_insert_symbol_slot(&intent.symbol);
        let order_notional = intent.price.map(|p| p.0 * intent.quantity.0);
        let venue_check = PrecisionNormalizer::validate_order_minimums_with_notional(
            intent.quantity,
            order_notional,
            venue.min_qty,
            venue.min_notional,
        );
        let (current_pos, cached_abs_notional) = overlay.position_at(slot);

        let mut errors: Vec<String> = Vec::new();
        let mut precomputed_new_abs: Option<Decimal> = None;
        // D5: Exempt valid reduce_only closing orders (that strictly reduce and do not flip
        // an open position) from entry-side halts (circuit_breaker, max_daily_loss,
        // max_drawdown_pct, max_concurrent_positions) while preserving precision normalization
        // and venue minimums (max_slippage_bps remains enforced at Engine/ExecutionWorker).
        if reduce_only_requested {
            if let Err(err) = venue_check {
                errors.push(err);
            }
            if !Self::is_valid_reduce_only_close_with_pos(&intent, current_pos) {
                errors.push("reduce_only 订单必须严格缩减现有持仓且不得反向开仓".to_string());
            }
        } else {
            let cb_res = match batch.cb_ok {
                Some(true) => Ok(()),
                _ => {
                    let res =
                        self.check_circuit_breaker_with_equity(batch.base_equity, batch.now_us);
                    batch.cb_ok = Some(res.is_ok());
                    res
                }
            };
            if let Err(err) = cb_res {
                errors.push(err);
            }
            if let Some(ref err) = batch.trading_window_err {
                errors.push(err.clone());
            }
            if let Err(err) = venue_check {
                errors.push(err);
            }
            if let Err(err) = self.check_order_notional_precomputed(order_notional) {
                errors.push(err);
            }
            if !self.config.aggressive_mode {
                if let Err(err) = self.check_rate_limit_slot(slot, batch.now_us, batch.now_second) {
                    errors.push(err);
                }
            }
            if let Err(err) = self.check_market_staleness_slot(slot, batch.now_us) {
                errors.push(err);
            } else if let Some(ref err) = batch.inference_staleness_err {
                errors.push(err.clone());
            }
            if let Err(err) = self.submit_reject_policy.check_expected_cooldown(
                intent.target_venue,
                &intent.symbol,
                intent.side,
                batch.now_us,
            ) {
                errors.push(err);
            }
            if let Err(err) = self.check_max_concurrent_positions_with_pos(current_pos, overlay) {
                errors.push(err);
            }
            match self.check_position_limits_with_pos(
                &intent,
                current_pos,
                cached_abs_notional,
                overlay,
                order_notional,
            ) {
                Ok(new_abs) => precomputed_new_abs = new_abs,
                Err(err) => errors.push(err),
            }
            if let Some(ref err) = batch.daily_loss_err {
                errors.push(err.clone());
            }
            if let Some(ref err) = batch.drawdown_err {
                errors.push(err.clone());
            }
        }

        if errors.is_empty() {
            debug!(
                "风控通过: {} {} {} @ {:?} (标准化后)",
                intent.symbol.as_str(),
                match intent.side {
                    hft_core::Side::Buy => "买入",
                    hft_core::Side::Sell => "卖出",
                },
                intent.quantity.0,
                intent.price.as_ref().map(|p| p.0)
            );

            self.update_state_slot(slot, batch.now_us, batch.now_second);
            Some((intent, slot, precomputed_new_abs))
        } else if self.config.dry_run_mode {
            warn!(
                "风控检查失败（演练模式仅记录）: {} {} {} @ {:?}, 原因: {}",
                intent.symbol.as_str(),
                match intent.side {
                    hft_core::Side::Buy => "买入",
                    hft_core::Side::Sell => "卖出",
                },
                intent.quantity.0,
                intent.price.as_ref().map(|p| p.0),
                errors.join("; ")
            );
            Some((intent, slot, precomputed_new_abs))
        } else {
            let reason = errors.join("; ");
            warn!(
                "风控拒绝: {} {} {} @ {:?}, 原因: {}",
                intent.symbol.as_str(),
                match intent.side {
                    hft_core::Side::Buy => "买入",
                    hft_core::Side::Sell => "卖出",
                },
                intent.quantity.0,
                intent.price.as_ref().map(|p| p.0),
                reason
            );

            let state = &mut self.symbol_states[slot.index()];
            state.rejected_count = state.rejected_count.saturating_add(1);
            self.record_rejection(&reason);
            None
        }
    }

    fn review_iter_at<I>(
        &mut self,
        intents: I,
        total: usize,
        account: &AccountView,
        venue: &VenueSpec,
        now_us: Timestamp,
    ) -> Vec<OrderIntent>
    where
        I: Iterator<Item = (OrderIntent, bool)>,
    {
        let mut overlay = self.build_projected_overlay(account);
        self.last_account_metrics = Some(AccountMetricsSummary::from_account_with_equity(
            account,
            overlay.base_equity,
        ));
        self.last_account_update_us = now_us;
        let mut approved_intents = Vec::with_capacity(total);
        let mut batch = self.build_batch_context(account, overlay.base_equity, now_us);

        for (idx, (intent, reduce_only_requested)) in intents.enumerate() {
            if let Some((approved, slot, precomputed_new_abs)) = self.review_single_intent_at(
                intent,
                reduce_only_requested,
                &overlay,
                &mut batch,
                venue,
            ) {
                let defer_passive_projection = self.config.max_pending_order_notional.is_some()
                    && approved.time_in_force == hft_core::TimeInForce::PostOnly
                    && !reduce_only_requested;
                if !defer_passive_projection && idx + 1 < total {
                    overlay.record_fill_at(slot, &approved, precomputed_new_abs);
                }
                approved_intents.push(approved);
            }
        }
        self.overlay_scratch = overlay.into_scratch();

        if self.total_orders_today.is_multiple_of(100) && self.total_orders_today > 0 {
            let total_attempts = self
                .total_orders_today
                .saturating_add(self.total_rejected_today);
            info!(
                "风控统计: 今日下单 {}, 拒单 {}, 通过率 {:.1}%",
                self.total_orders_today,
                self.total_rejected_today,
                self.total_orders_today as f64 / total_attempts as f64 * 100.0
            );
        }

        approved_intents
    }

    /// 使用配置时钟审核一批订单意图。
    pub fn review_with_spec(
        &mut self,
        intents: Vec<OrderIntent>,
        account: &AccountView,
        venue: &VenueSpec,
    ) -> Vec<OrderIntent> {
        let now_us = self.clock.now_us();
        self.review_with_spec_at(intents, account, venue, now_us)
    }

    /// 使用显式时间戳审核带生命周期的账户订单信封（完全确定性）。
    pub fn review_account_envelopes_at(
        &mut self,
        envelopes: Vec<ports::OrderIntentEnvelope>,
        account: &AccountView,
        venue_specs: &HashMap<hft_core::VenueId, VenueSpec>,
        now_us: Timestamp,
    ) -> Vec<ports::OrderIntentEnvelope> {
        let total = envelopes.len();
        if total == 0 {
            return Vec::new();
        }
        let mut approved_envelopes = Vec::with_capacity(total);
        let mut overlay: Option<ProjectedPositionOverlay> = None;
        let mut batch: Option<BatchRiskContext> = None;
        let mut batch_passive_notional = Decimal::ZERO;
        let mut reviewed_any = false;

        for (idx, envelope) in envelopes.into_iter().enumerate() {
            let ports::OrderIntentEnvelope {
                intent,
                lifecycle,
                client_order_id,
                account_id,
                price_reference,
                source_book_identity,
            } = envelope;
            if !ports::intent_has_required_tokenized_compliance(&intent) {
                warn!(symbol = %intent.symbol, "tokenized security intent rejected before risk review");
                continue;
            }
            let Some(spec) = crate::decorators::resolve_venue_spec(&intent, venue_specs) else {
                warn!(symbol = %intent.symbol, "No VenueSpec found for intent");
                continue;
            };
            if !reviewed_any {
                let ov = self.build_projected_overlay(account);
                self.last_account_metrics = Some(AccountMetricsSummary::from_account_with_equity(
                    account,
                    ov.base_equity,
                ));
                self.last_account_update_us = now_us;
                batch = Some(self.build_batch_context(account, ov.base_equity, now_us));
                overlay = Some(ov);
                reviewed_any = true;
            }
            let is_passive_opening = self.config.max_pending_order_notional.is_some()
                && intent.time_in_force == hft_core::TimeInForce::PostOnly
                && !lifecycle.reduce_only;
            let Some((approved, slot, precomputed_new_abs)) = self.review_single_intent_at(
                intent,
                lifecycle.reduce_only,
                overlay.as_ref().expect("initialized"),
                batch.as_mut().expect("initialized"),
                spec,
            ) else {
                continue;
            };
            if is_passive_opening {
                if let Some(pending_cap) = self.config.max_pending_order_notional {
                    let Some(order_notional) = approved
                        .price
                        .map(|p| p.0)
                        .and_then(|p| p.checked_mul(approved.quantity.0))
                    else {
                        continue;
                    };
                    let Some(next_passive) = batch_passive_notional.checked_add(order_notional)
                    else {
                        continue;
                    };
                    if pending_cap <= Decimal::ZERO || next_passive > pending_cap {
                        warn!(
                            symbol = %approved.symbol,
                            next_passive = %next_passive,
                            pending_cap = %pending_cap,
                            "批次被动挂单总名义价值超限"
                        );
                        continue;
                    }
                    batch_passive_notional = next_passive;
                }
            } else if idx + 1 < total {
                overlay.as_mut().expect("initialized").record_fill_at(
                    slot,
                    &approved,
                    precomputed_new_abs,
                );
            }
            approved_envelopes.push(ports::OrderIntentEnvelope {
                intent: approved,
                lifecycle,
                client_order_id,
                account_id,
                price_reference,
                source_book_identity,
            });
        }

        if let Some(ov) = overlay {
            self.overlay_scratch = ov.into_scratch();
        }
        if reviewed_any
            && self.total_orders_today.is_multiple_of(100)
            && self.total_orders_today > 0
        {
            let total_attempts = self
                .total_orders_today
                .saturating_add(self.total_rejected_today);
            info!(
                "风控统计: 今日下单 {}, 拒单 {}, 通过率 {:.1}%",
                self.total_orders_today,
                self.total_rejected_today,
                self.total_orders_today as f64 / total_attempts as f64 * 100.0
            );
        }

        approved_envelopes
    }
}

impl<C: RiskClock> crate::decorators::AccountRiskReviewer for DefaultRiskManager<C> {
    fn review_account_envelopes(
        &mut self,
        envelopes: Vec<ports::OrderIntentEnvelope>,
        account: &AccountView,
        venue_specs: &HashMap<hft_core::VenueId, VenueSpec>,
    ) -> Vec<ports::OrderIntentEnvelope> {
        let now_us = self.clock.now_us();
        self.review_account_envelopes_at(envelopes, account, venue_specs, now_us)
    }
}

impl<C: RiskClock> RiskManager for DefaultRiskManager<C> {
    fn review_envelopes_with_venue_specs(
        &mut self,
        _envelopes: Vec<ports::OrderIntentEnvelope>,
        _context: ports::RiskReviewContext<'_>,
        _venue_specs: &HashMap<hft_core::VenueId, VenueSpec>,
    ) -> Vec<ports::OrderIntentEnvelope> {
        // Bare DefaultRiskManager performs net-position checks only; Engine admission
        // requires wrapping with ProjectedExposureRiskManager for gross pending exposure.
        Vec::new()
    }

    fn on_unsent_intent_rejection(&mut self, reason: &str, timestamp: Timestamp) {
        warn!(%reason, "intent rejected before venue submission");
        self.record_rejection("not_submitted");
        self.last_global_order_time_us = Some(
            self.last_global_order_time_us
                .map_or(timestamp, |prev| prev.max(timestamp)),
        );
    }

    fn on_order_rejection_with_context(
        &mut self,
        reason: &str,
        context: &SubmitRejectContext,
        _is_unsent: bool,
    ) -> RejectEscalationOutcome {
        let mut anchored = context.clone();
        anchored.timestamp_us = self.clock.now_us();
        let (_class, outcome) = self.submit_reject_policy.on_reject(reason, &anchored);
        outcome
    }

    fn on_order_accepted_or_filled(
        &mut self,
        venue: Option<VenueId>,
        symbol: &Symbol,
        side: Side,
        _timestamp: Timestamp,
    ) {
        self.submit_reject_policy
            .on_accepted_or_filled(venue, symbol, side);
    }

    fn on_execution_event(&mut self, event: &ExecutionEvent) {
        // PnL belongs to the portfolio ledger. A fill has no direction/cost basis here,
        // so fabricating account metrics from notional would be unsafe.
        if let ExecutionEvent::OrderReject {
            order_id,
            reason,
            timestamp,
        } = event
        {
            warn!("交易所拒绝订单: order_id={:?}, reason={}", order_id, reason);
            self.record_rejection("exchange_reject");
            self.last_global_order_time_us = Some(
                self.last_global_order_time_us
                    .map_or(*timestamp, |prev| prev.max(*timestamp)),
            );
            self.last_failed_order_time_us = Some(
                self.last_failed_order_time_us
                    .map_or(*timestamp, |prev| prev.max(*timestamp)),
            );
        }
    }

    fn on_account_update(
        &mut self,
        account: &AccountView,
        realized_pnl_delta: Decimal,
        timestamp: Timestamp,
    ) {
        let equity = account.equity();
        self.rollover_utc_day_if_needed(equity, timestamp);
        self.last_account_metrics = Some(AccountMetricsSummary::from_account_with_equity(
            account, equity,
        ));
        self.last_account_update_us = timestamp;
        self.update_account_balance_at(equity, realized_pnl_delta, timestamp);
        let _ = self.check_circuit_breaker_with_equity(equity, timestamp);
    }

    fn update_market_data_timestamp(&mut self, symbol: &Symbol, timestamp_us: Timestamp) {
        let slot = self.resolve_or_insert_symbol_slot(symbol);
        self.last_market_data_time[slot.index()] = Some(timestamp_us);
        self.has_market_data_timestamps = true;
    }

    fn emergency_stop(&mut self) -> Result<(), HftError> {
        let now_us = self.clock.now_us();
        self.emergency_stop_at(now_us)
    }

    fn get_risk_metrics(&self) -> HashMap<String, Decimal> {
        let mut metrics = HashMap::new();

        metrics.insert(
            "total_orders_today".to_string(),
            Decimal::from(self.total_orders_today),
        );
        metrics.insert(
            "total_rejected_today".to_string(),
            Decimal::from(self.total_rejected_today),
        );
        metrics.insert(
            "orders_this_second".to_string(),
            Decimal::from(self.orders_this_second),
        );
        metrics.insert(
            "orders_this_minute".to_string(),
            Decimal::from(self.orders_this_minute),
        );
        metrics.insert(
            "orders_this_hour".to_string(),
            Decimal::from(self.orders_this_hour),
        );
        metrics.insert(
            "account_metrics_available".to_string(),
            if self.last_account_metrics.is_some() {
                Decimal::ONE
            } else {
                Decimal::ZERO
            },
        );

        if let Some(summary) = self.last_account_metrics {
            metrics.insert("realized_pnl".to_string(), summary.realized_pnl);
            metrics.insert("unrealized_pnl".to_string(), summary.unrealized_pnl);
            metrics.insert("total_pnl".to_string(), summary.total_pnl);
            metrics.insert("equity".to_string(), summary.equity);
            metrics.insert(
                "drawdown_pct".to_string(),
                Decimal::from_f64_retain(summary.drawdown_pct).unwrap_or(Decimal::ZERO),
            );
            metrics.insert(
                "max_drawdown_pct".to_string(),
                Decimal::from_f64_retain(summary.max_drawdown_pct).unwrap_or(Decimal::ZERO),
            );
        }

        let total_attempts = self
            .total_orders_today
            .saturating_add(self.total_rejected_today);
        if total_attempts > 0 {
            metrics.insert(
                "approval_rate".to_string(),
                Decimal::from(self.total_orders_today) / Decimal::from(total_attempts),
            );
        }

        metrics
    }

    fn should_halt_trading(&self, account: &AccountView) -> bool {
        self.circuit_breaker.is_active
            || self.check_daily_loss(account).is_err()
            || self.check_drawdown(account).is_err()
    }

    fn risk_metrics(&self) -> RiskMetrics {
        let (max_drawdown, current_drawdown) = self
            .last_account_metrics
            .map(|summary| {
                (
                    Decimal::from_f64_retain(summary.max_drawdown_pct).unwrap_or(Decimal::ZERO),
                    Decimal::from_f64_retain(summary.drawdown_pct).unwrap_or(Decimal::ZERO),
                )
            })
            .unwrap_or((Decimal::ZERO, Decimal::ZERO));

        RiskMetrics {
            max_drawdown,
            current_drawdown,
            var_1d: Decimal::ZERO,
            leverage: Decimal::ZERO,
            concentration_risk: Decimal::ZERO,
            order_rate: Decimal::from(self.orders_this_second),
            last_update: self.last_account_update_us,
        }
    }

    fn update_config(&mut self, update: RiskConfigUpdate) -> Result<(), HftError> {
        if let Some(max_drawdown_pct) = update.max_drawdown_pct {
            if !max_drawdown_pct.is_finite() || !(0.0..=100.0).contains(&max_drawdown_pct) {
                return Err(HftError::Config(
                    "max_drawdown_pct 必须在 0 到 100 之间".to_string(),
                ));
            }
        }

        if let Some(max_position_usd) = update.max_position_usd {
            if !max_position_usd.is_finite() || max_position_usd < 0.0 {
                return Err(HftError::Config(
                    "max_position_usd 必须是非负有限值".to_string(),
                ));
            }
        }

        if let Some(max_order_size_usd) = update.max_order_size_usd {
            if !max_order_size_usd.is_finite() || max_order_size_usd < 0.0 {
                return Err(HftError::Config(
                    "max_order_size_usd 必须是非负有限值".to_string(),
                ));
            }
        }

        if let Some(max_orders_per_second) = update.max_orders_per_second {
            if max_orders_per_second < 0 {
                return Err(HftError::Config(
                    "max_orders_per_second 不能为负数".to_string(),
                ));
            }
        }

        if let Some(latency_threshold_us) = update.latency_threshold_us {
            if latency_threshold_us < 0 {
                return Err(HftError::Config(
                    "latency_threshold_us 不能为负数".to_string(),
                ));
            }
        }

        if let Some(max_drawdown_pct) = update.max_drawdown_pct {
            self.config.max_drawdown_pct = max_drawdown_pct;
            info!("风控配置更新: max_drawdown_pct = {}", max_drawdown_pct);
        }

        if let Some(max_position_usd) = update.max_position_usd {
            self.config.max_global_notional =
                Decimal::from_f64_retain(max_position_usd).unwrap_or(Decimal::ZERO);
            info!(
                "风控配置更新: max_global_notional = {}",
                self.config.max_global_notional
            );
        }

        if let Some(max_order_size_usd) = update.max_order_size_usd {
            let max_order_notional =
                Decimal::from_f64_retain(max_order_size_usd).unwrap_or(Decimal::ZERO);
            self.config.max_order_notional = Some(max_order_notional);
            info!("风控配置更新: max_order_notional = {}", max_order_notional);
        }

        if let Some(max_orders_per_second) = update.max_orders_per_second {
            self.config.max_orders_per_second = max_orders_per_second as u32;
            info!(
                "风控配置更新: max_orders_per_second = {}",
                self.config.max_orders_per_second
            );
        }

        if let Some(latency_threshold_us) = update.latency_threshold_us {
            let threshold = latency_threshold_us as u64;
            self.config.staleness_threshold_us = threshold;
            if let Some(ref mut policy) = self.config.staleness_policy {
                policy.market_data_staleness_us = threshold;
            }
            info!("风控配置更新: staleness_threshold_us = {}", threshold);
        }

        Ok(())
    }

    fn get_config_snapshot(&self) -> RiskConfigSnapshot {
        RiskConfigSnapshot {
            max_drawdown_pct: self.config.max_drawdown_pct,
            max_position_usd: self.config.max_global_notional.to_f64().unwrap_or(0.0),
            max_order_size_usd: self
                .config
                .max_order_notional
                .map(|limit| limit.to_f64().unwrap_or(0.0)),
            latency_threshold_us: self.effective_market_data_staleness_us() as i64,
            max_orders_per_second: self.config.max_orders_per_second as i32,
        }
    }
}

/// 精度标准化工具
pub struct PrecisionNormalizer;

impl PrecisionNormalizer {
    /// 标准化价格到交易所tick精度
    #[inline]
    pub fn normalize_price(price: Price, tick_size: Price) -> Price {
        if tick_size.0 == Decimal::ZERO {
            return price;
        }
        if tick_size.0.mantissa() == 1 {
            if price.0.is_zero() {
                return Price(Decimal::ZERO);
            }
            let s = tick_size.0.scale();
            let p_scale = price.0.scale();
            if p_scale == s {
                return price;
            }
            if p_scale < s {
                if let Some(pow10) = 10i128.checked_pow(s - p_scale) {
                    if let Some(scaled) = price.0.mantissa().checked_mul(pow10) {
                        if let Ok(d) = Decimal::try_from_i128_with_scale(scaled, s) {
                            return Price(d);
                        }
                    }
                }
            } else {
                let rounded = price
                    .0
                    .round_dp_with_strategy(s, RoundingStrategy::MidpointNearestEven);
                return Price(if rounded.is_zero() {
                    Decimal::ZERO
                } else {
                    rounded
                });
            }
        }

        let ticks = (price.0 / tick_size.0).round();
        Price(ticks * tick_size.0)
    }

    /// 标准化数量到交易所lot精度
    #[inline]
    pub fn normalize_quantity(quantity: Quantity, lot_size: Quantity) -> Quantity {
        if lot_size.0 == Decimal::ZERO {
            return quantity;
        }
        if lot_size.0.mantissa() == 1 {
            if quantity.0.is_zero() {
                return Quantity(Decimal::ZERO);
            }
            let s = lot_size.0.scale();
            let q_scale = quantity.0.scale();
            if q_scale == s {
                return quantity;
            }
            if q_scale < s {
                if let Some(pow10) = 10i128.checked_pow(s - q_scale) {
                    if let Some(scaled) = quantity.0.mantissa().checked_mul(pow10) {
                        if let Ok(d) = Decimal::try_from_i128_with_scale(scaled, s) {
                            return Quantity(d);
                        }
                    }
                }
            } else {
                let floored = quantity
                    .0
                    .round_dp_with_strategy(s, RoundingStrategy::ToNegativeInfinity);
                return Quantity(if floored.is_zero() {
                    Decimal::ZERO
                } else {
                    floored
                });
            }
        }

        let lots = (quantity.0 / lot_size.0).floor();
        Quantity(lots * lot_size.0)
    }

    /// 验证订单是否满足最小值要求
    #[inline]
    pub fn validate_order_minimums(
        intent: &OrderIntent,
        min_qty: Quantity,
        min_notional: Decimal,
    ) -> Result<(), String> {
        let order_notional = intent.price.map(|p| p.0 * intent.quantity.0);
        Self::validate_order_minimums_with_notional(
            intent.quantity,
            order_notional,
            min_qty,
            min_notional,
        )
    }

    #[inline]
    fn validate_order_minimums_with_notional(
        quantity: Quantity,
        order_notional: Option<Decimal>,
        min_qty: Quantity,
        min_notional: Decimal,
    ) -> Result<(), String> {
        if quantity.0 < min_qty.0 {
            return Err(format!("数量低于最小值: {} < {}", quantity.0, min_qty.0));
        }

        if let Some(notional) = order_notional {
            if notional < min_notional {
                return Err(format!(
                    "名义价值低于最小值: {} < {}",
                    notional, min_notional
                ));
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hft_core::{OrderId, OrderType, Side, TimeInForce, VenueId};
    use ports::Position;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;

    /// Deterministic test clock that never reads OS wall time.
    #[derive(Clone)]
    struct ManualClock {
        now_us: Arc<AtomicU64>,
    }

    impl ManualClock {
        fn new(initial_us: Timestamp) -> Self {
            Self {
                now_us: Arc::new(AtomicU64::new(initial_us)),
            }
        }

        fn set(&self, now_us: Timestamp) {
            self.now_us.store(now_us, Ordering::Relaxed);
        }
    }

    impl RiskClock for ManualClock {
        fn now_us(&self) -> Timestamp {
            self.now_us.load(Ordering::Relaxed)
        }
    }

    fn create_test_intent(symbol: &str, side: Side, qty: f64, price: Option<f64>) -> OrderIntent {
        OrderIntent {
            symbol: Symbol::new(symbol),
            asset_class: hft_core::AssetClass::Crypto,
            product_type: hft_core::ProductType::Spot,
            compliance_context: hft_core::ComplianceContext::default(),
            side,
            quantity: Quantity::from_f64(qty).unwrap(),
            price: price.map(|p| Price::from_f64(p).unwrap()),
            order_type: OrderType::Limit,
            time_in_force: TimeInForce::GTC,
            strategy_id: "test_strategy".to_string(),
            target_venue: Some(hft_core::VenueId::BITGET),
        }
    }

    fn create_test_account() -> AccountView {
        let mut positions = HashMap::new();
        positions.insert(
            Symbol::new("BTCUSDT"),
            Position {
                symbol: Symbol::new("BTCUSDT"),
                quantity: Quantity::from_f64(0.5).unwrap(),
                avg_price: Price::from_f64(67000.0).unwrap(),
                unrealized_pnl: Decimal::from(100),
                realized_pnl: Decimal::ZERO,
            },
        );

        AccountView {
            cash_balance: Decimal::from(100000),
            positions,
            unrealized_pnl: Decimal::from(100),
            realized_pnl: Decimal::from(500),
            ..Default::default()
        }
    }

    #[test]
    fn system_clock_is_zero_sized() {
        assert_eq!(std::mem::size_of::<SystemClock>(), 0);
    }

    #[test]
    fn test_rate_limit_deterministic() {
        let config = PreTradeRiskConfig {
            max_orders_per_second: 2,
            order_cooldown_ms: 100,
            ..Default::default()
        };

        let mut mgr = DefaultRiskManager::with_clock(config, ManualClock::new(10_000_000));
        let symbol = Symbol::new("BTCUSDT");

        // First order at t = 10.000s passes
        assert!(mgr.check_rate_limit_at(&symbol, 10_000_000).is_ok());
        mgr.update_state_at(&symbol, 10_000_000);

        // Immediately at t = 10.000s blocked by 100ms cooldown
        assert!(mgr.check_rate_limit_at(&symbol, 10_000_000).is_err());

        // At t = 10.099s still blocked
        assert!(mgr.check_rate_limit_at(&symbol, 10_099_000).is_err());

        // At t = 10.100s passes
        assert!(mgr.check_rate_limit_at(&symbol, 10_100_000).is_ok());
        mgr.update_state_at(&symbol, 10_100_000);

        // Third order in same second blocked by max_orders_per_second = 2
        assert!(mgr.check_rate_limit_at(&symbol, 10_300_000).is_err());

        // Next second resets per-second counter
        assert!(mgr.check_rate_limit_at(&symbol, 11_000_000).is_ok());
    }

    #[test]
    fn backward_clock_jump_does_not_panic_or_bypass_cooldown_or_staleness() {
        let config = PreTradeRiskConfig {
            max_orders_per_second: 1,
            order_cooldown_ms: 500,
            global_order_cooldown_ms: 250,
            failed_order_penalty_ms: 1_000,
            staleness_policy: Some(StalenessPolicy {
                market_data_staleness_us: 10_000,
                inference_staleness_us: 10_000,
                execution_report_staleness_us: 3_000,
            }),
            ..Default::default()
        };

        let clock = ManualClock::new(100_000_000);
        let mut mgr = DefaultRiskManager::with_clock(config, clock.clone());
        let btc = Symbol::new("BTCUSDT");
        let eth = Symbol::new("ETHUSDT");

        // Record order & market/inference timestamps at t = 100.0s
        mgr.update_state_at(&btc, 100_000_000);
        mgr.update_market_data_timestamp(btc.clone(), 100_000_000);
        mgr.update_inference_timestamp(100_000_000);

        // Simulate NTP backward step of 5 seconds: now = 95.0s < last_order_time (100.0s)
        let backward_now = 95_000_000;
        clock.set(backward_now);

        // 1. Symbol cooldown + rate limit: must reject without panic or counter reset
        let rate_err = mgr
            .check_rate_limit_at(&btc, backward_now)
            .expect_err("backward clock jump must not bypass per-symbol rate/cooldown");
        assert!(
            rate_err.contains("每秒下单限制") || rate_err.contains("冷却期"),
            "unexpected error: {rate_err}"
        );

        // 2. Global cooldown on another symbol: must reject without panic or wrap
        let global_err = mgr
            .check_rate_limit_at(&eth, backward_now)
            .expect_err("backward clock jump must not bypass global cooldown");
        assert!(
            global_err.contains("全局冷却期"),
            "unexpected error: {global_err}"
        );

        // 3. Market data & inference staleness with now < last_inference_time: fail-closed
        let stale_err = mgr
            .check_staleness_at(&btc, backward_now)
            .expect_err("backward clock jump must not silently pass staleness");
        assert!(stale_err.contains("超前当前时钟"));

        // Isolate inference-only backward jump on symbol with no market-data entry
        let infer_err = mgr
            .check_staleness_at(&eth, backward_now)
            .expect_err("now < last_inference_time must reject fail-closed");
        assert!(infer_err.contains("推理数据时间戳超前当前时钟"));

        // 4. Failed-order penalty on backward clock jump
        mgr.on_execution_event(&ExecutionEvent::OrderReject {
            order_id: OrderId("ord-1".to_string()),
            reason: "rejected".to_string(),
            timestamp: 100_000_000,
        });
        assert!(mgr.check_rate_limit_at(&eth, backward_now).is_err());

        // 5. Once clock advances past cooldown/penalty and timestamps refresh, review succeeds
        let recovered_now = 102_000_000;
        mgr.update_market_data_timestamp(btc.clone(), recovered_now);
        mgr.update_inference_timestamp(recovered_now);
        assert!(mgr.check_rate_limit_at(&btc, recovered_now).is_ok());
        assert!(mgr.check_staleness_at(&btc, recovered_now).is_ok());
    }

    #[test]
    fn identical_sequences_and_timestamps_are_100_percent_deterministic() {
        let make_config = || PreTradeRiskConfig {
            max_position_per_symbol: Quantity::from_f64(2.0).unwrap(),
            max_global_notional: Decimal::from(500_000),
            max_order_notional: Some(Decimal::from(50_000)),
            max_orders_per_second: 2,
            max_orders_per_minute: Some(4),
            max_orders_per_hour: Some(10),
            order_cooldown_ms: 100,
            global_order_cooldown_ms: 50,
            staleness_policy: Some(StalenessPolicy {
                market_data_staleness_us: 5_000,
                inference_staleness_us: 10_000,
                execution_report_staleness_us: 3_000,
            }),
            circuit_breaker: Some(CircuitBreakerPolicy {
                daily_loss_threshold: Decimal::from(3_000),
                drawdown_threshold_pct: 5.0,
                consecutive_losses: 3,
                recovery_time_minutes: 15,
                starting_balance: Decimal::from(100_000),
            }),
            trading_window: Some(TradingWindow {
                start_hour_utc: 9,
                end_hour_utc: 17,
                allowed_weekdays: vec![Weekday::Mon, Weekday::Tue, Weekday::Wed],
                market_holidays: vec![],
            }),
            ..Default::default()
        };

        // Monday 2026-01-05 10:00:00 UTC in microseconds
        let base_ts: Timestamp = DateTime::parse_from_rfc3339("2026-01-05T10:00:00Z")
            .unwrap()
            .timestamp_micros() as u64;

        let run_scenario = || {
            let mut mgr = DefaultRiskManager::with_clock(make_config(), ManualClock::new(base_ts));
            let account = AccountView {
                cash_balance: Decimal::from(100_000),
                ..Default::default()
            };
            let venue = VenueSpec::default();
            let steps: Vec<(Timestamp, Timestamp, OrderIntent)> = vec![
                // Valid order inside window
                (
                    base_ts,
                    base_ts,
                    create_test_intent("BTCUSDT", Side::Buy, 0.1, Some(50_000.0)),
                ),
                // Blocked by symbol cooldown (+20ms)
                (
                    base_ts + 20_000,
                    base_ts + 20_000,
                    create_test_intent("BTCUSDT", Side::Buy, 0.1, Some(50_000.0)),
                ),
                // Backward jump (-1s): blocked fail-closed
                (
                    base_ts - 1_000_000,
                    base_ts,
                    create_test_intent("ETHUSDT", Side::Buy, 1.0, Some(3_000.0)),
                ),
                // Valid order after cooldown (+200ms)
                (
                    base_ts + 200_000,
                    base_ts + 200_000,
                    create_test_intent("ETHUSDT", Side::Buy, 1.0, Some(3_000.0)),
                ),
                // Stale inference (+50ms old vs 10ms limit)
                (
                    base_ts + 400_000,
                    base_ts + 350_000,
                    create_test_intent("SOLUSDT", Side::Buy, 1.0, Some(100.0)),
                ),
                // Exceeds max_order_notional ($60,000 > $50,000)
                (
                    base_ts + 500_000,
                    base_ts + 500_000,
                    create_test_intent("BTCUSDT", Side::Buy, 1.2, Some(50_000.0)),
                ),
                // Outside UTC trading window (18:00 UTC)
                (
                    base_ts + 8 * 3_600 * 1_000_000,
                    base_ts + 8 * 3_600 * 1_000_000,
                    create_test_intent("SOLUSDT", Side::Buy, 1.0, Some(100.0)),
                ),
            ];

            let mut decisions = Vec::new();
            for (now_us, infer_ts, intent) in steps {
                mgr.update_market_data_timestamp(intent.symbol.clone(), now_us);
                mgr.update_inference_timestamp(infer_ts);
                let approved = mgr.review_with_spec_at(vec![intent], &account, &venue, now_us);
                decisions.push(approved.len());
            }
            (decisions, mgr.get_risk_report())
        };

        let (decisions_a, report_a) = run_scenario();
        let (decisions_b, report_b) = run_scenario();

        assert_eq!(decisions_a, vec![1, 0, 0, 1, 0, 0, 0]);
        assert_eq!(decisions_a, decisions_b);
        assert_eq!(report_a.total_orders_today, report_b.total_orders_today);
        assert_eq!(report_a.total_rejected_today, report_b.total_rejected_today);
        assert_eq!(report_a.rejection_reasons, report_b.rejection_reasons);
    }

    #[test]
    fn unified_manager_enforces_circuit_breaker_recovery_and_backward_clock_safety() {
        let config = PreTradeRiskConfig {
            circuit_breaker: Some(CircuitBreakerPolicy {
                daily_loss_threshold: Decimal::from(3_000),
                drawdown_threshold_pct: 2.0,
                consecutive_losses: 2,
                recovery_time_minutes: 15,
                starting_balance: Decimal::from(100_000),
            }),
            ..Default::default()
        };
        let mut mgr = DefaultRiskManager::with_clock(config, ManualClock::new(10_000_000));
        let venue = VenueSpec::default();
        let losing_account = AccountView {
            cash_balance: Decimal::from(95_000),
            ..Default::default()
        };
        let healthy_account = AccountView {
            cash_balance: Decimal::from(100_000),
            ..Default::default()
        };

        // Equity drop of $5,000 > $3,000 threshold trips circuit breaker at t = 10s
        let approved = mgr.review_with_spec_at(
            vec![create_test_intent(
                "BTCUSDT",
                Side::Buy,
                0.1,
                Some(50_000.0),
            )],
            &losing_account,
            &venue,
            10_000_000,
        );
        assert!(approved.is_empty());
        assert!(mgr.should_halt_trading(&healthy_account));
        assert!(mgr.get_risk_report().is_circuit_breaker_active);

        // Backward clock jump during recovery must keep circuit breaker latched without panic
        let during_backward = mgr.review_with_spec_at(
            vec![create_test_intent(
                "BTCUSDT",
                Side::Buy,
                0.1,
                Some(50_000.0),
            )],
            &healthy_account,
            &venue,
            5_000_000,
        );
        assert!(during_backward.is_empty());
        assert!(mgr.circuit_breaker_state().is_active);

        // After 15 minutes have elapsed, circuit breaker recovers automatically
        let after_recovery = 10_000_000 + 15 * 60 * 1_000_000;
        let recovered = mgr.review_with_spec_at(
            vec![create_test_intent(
                "BTCUSDT",
                Side::Buy,
                0.1,
                Some(50_000.0),
            )],
            &healthy_account,
            &venue,
            after_recovery,
        );
        assert_eq!(recovered.len(), 1);
        assert!(!mgr.circuit_breaker_state().is_active);
    }

    #[test]
    fn unified_manager_enforces_trading_window_holidays_and_weekdays() {
        let holiday = DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let config = PreTradeRiskConfig {
            trading_window: Some(TradingWindow {
                start_hour_utc: 8,
                end_hour_utc: 16,
                allowed_weekdays: vec![Weekday::Mon, Weekday::Thu],
                market_holidays: vec![holiday],
            }),
            ..Default::default()
        };
        let mgr = DefaultRiskManager::with_clock(config, ManualClock::new(0));

        // 2026-01-01 is Thursday (allowed weekday) at 10:00 UTC, but it's a holiday
        let holiday_ts = DateTime::parse_from_rfc3339("2026-01-01T10:00:00Z")
            .unwrap()
            .timestamp_micros() as u64;
        assert!(mgr
            .check_trading_window_at(holiday_ts)
            .unwrap_err()
            .contains("假期"));

        // 2026-01-05 is Monday at 10:00 UTC -> allowed
        let valid_ts = DateTime::parse_from_rfc3339("2026-01-05T10:00:00Z")
            .unwrap()
            .timestamp_micros() as u64;
        assert!(mgr.check_trading_window_at(valid_ts).is_ok());

        // 2026-01-05 is Monday at 17:00 UTC -> outside hours
        let after_hours_ts = DateTime::parse_from_rfc3339("2026-01-05T17:00:00Z")
            .unwrap()
            .timestamp_micros() as u64;
        assert!(mgr
            .check_trading_window_at(after_hours_ts)
            .unwrap_err()
            .contains("非交易时间"));

        // 2026-01-06 is Tuesday at 10:00 UTC -> disallowed weekday
        let wrong_day_ts = DateTime::parse_from_rfc3339("2026-01-06T10:00:00Z")
            .unwrap()
            .timestamp_micros() as u64;
        assert!(mgr
            .check_trading_window_at(wrong_day_ts)
            .unwrap_err()
            .contains("非交易日"));
    }

    #[test]
    fn unsent_rejection_preserves_rejection_count_and_global_cooldown() {
        let config = PreTradeRiskConfig {
            global_order_cooldown_ms: 10_000,
            ..Default::default()
        };
        let mut manager = DefaultRiskManager::with_clock(config, ManualClock::new(50_000_000));
        manager.on_unsent_intent_rejection("worker intake closed", 50_000_000);
        assert_eq!(manager.total_rejected_today, 1);
        assert_eq!(manager.rejection_reasons.get("not_submitted"), Some(&1));
        assert!(manager
            .check_rate_limit_at(&Symbol::new("BTCUSDT"), 50_000_000)
            .is_err());
        assert!(manager
            .check_rate_limit_at(&Symbol::new("BTCUSDT"), 60_000_000)
            .is_ok());
    }

    #[test]
    fn test_precision_normalization() {
        let price = Price::from_f64(67123.456).unwrap();
        let tick_size = Price::from_f64(0.01).unwrap();

        let normalized = PrecisionNormalizer::normalize_price(price, tick_size);
        assert_eq!(normalized.0.to_string(), "67123.46");

        let quantity = Quantity::from_f64(1.23456).unwrap();
        let lot_size = Quantity::from_f64(0.001).unwrap();

        let normalized = PrecisionNormalizer::normalize_quantity(quantity, lot_size);
        assert_eq!(normalized.0.to_string(), "1.234");
    }

    #[test]
    fn test_position_limit_exceeded() {
        let config = PreTradeRiskConfig {
            max_position_per_symbol: Quantity::from_f64(1.0).unwrap(),
            ..Default::default()
        };
        let mgr = DefaultRiskManager::new(config);
        let account = create_test_account();

        let intent = create_test_intent("BTCUSDT", Side::Buy, 0.6, Some(67000.0));

        let result = mgr.check_position_limits(&intent, &account);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("持仓限额"));
    }

    #[test]
    fn test_position_limit_passed() {
        let config = PreTradeRiskConfig {
            max_position_per_symbol: Quantity::from_f64(2.0).unwrap(),
            ..Default::default()
        };
        let mgr = DefaultRiskManager::new(config);
        let account = create_test_account();

        let intent = create_test_intent("BTCUSDT", Side::Buy, 0.5, Some(67000.0));

        let result = mgr.check_position_limits(&intent, &account);
        assert!(result.is_ok());
    }

    #[test]
    fn test_daily_loss_limit() {
        let config = PreTradeRiskConfig {
            max_daily_loss: Decimal::from(1000),
            ..Default::default()
        };
        let mgr = DefaultRiskManager::new(config);

        let mut account = create_test_account();
        account.realized_pnl = Decimal::from(-800);
        account.unrealized_pnl = Decimal::from(-300);

        let result = mgr.check_daily_loss(&account);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("日内最大亏损"));
    }

    #[test]
    fn test_global_notional_limit() {
        let config = PreTradeRiskConfig {
            max_global_notional: Decimal::from(100000),
            max_position_per_symbol: Quantity::from_f64(100.0).unwrap(),
            ..Default::default()
        };
        let mgr = DefaultRiskManager::new(config);
        let account = create_test_account();

        let intent = create_test_intent("ETHUSDT", Side::Buy, 20.0, Some(3500.0));

        let result = mgr.check_position_limits(&intent, &account);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("全局名义价值限额"));
    }

    #[test]
    fn batch_review_uses_projected_account_exposure() {
        let config = PreTradeRiskConfig {
            max_global_notional: Decimal::from(100),
            max_position_per_symbol: Quantity::from_f64(100.0).unwrap(),
            aggressive_mode: true,
            ..Default::default()
        };
        let mut mgr = DefaultRiskManager::with_clock(config, ManualClock::new(1_000_000));
        let account = AccountView::default();
        let venue = VenueSpec {
            min_notional: Decimal::ZERO,
            ..VenueSpec::default()
        };
        let first = create_test_intent("BTCUSDT", Side::Buy, 0.6, Some(100.0));
        let second = create_test_intent("BTCUSDT", Side::Buy, 0.6, Some(100.0));

        let approved = mgr.review_with_spec_at(vec![first, second], &account, &venue, 1_000_000);

        assert_eq!(approved.len(), 1);
    }

    #[test]
    fn reduce_and_close_orders_bypass_an_already_breached_global_cap() {
        let config = PreTradeRiskConfig {
            max_position_per_symbol: Quantity::from_f64(100.0).unwrap(),
            max_global_notional: Decimal::from(1000),
            ..Default::default()
        };
        let mgr = DefaultRiskManager::new(config);
        let symbol = Symbol::new("BTCUSDT");
        let mut account = AccountView::default();
        account.positions.insert(
            symbol.clone(),
            Position {
                symbol: symbol.clone(),
                quantity: Quantity::from_f64(11.0).unwrap(),
                avg_price: Price::from_f64(100.0).unwrap(),
                unrealized_pnl: Decimal::ZERO,
                realized_pnl: Decimal::ZERO,
            },
        );

        let reduce = create_test_intent("BTCUSDT", Side::Sell, 1.0, Some(100.0));
        let close = create_test_intent("BTCUSDT", Side::Sell, 11.0, Some(100.0));
        let increase = create_test_intent("BTCUSDT", Side::Buy, 1.0, Some(100.0));
        assert!(mgr.check_position_limits(&reduce, &account).is_ok());
        assert!(mgr.check_position_limits(&close, &account).is_ok());
        assert!(mgr.check_position_limits(&increase, &account).is_err());

        account.positions.get_mut(&symbol).unwrap().quantity = Quantity::from_f64(-11.0).unwrap();
        let cover = create_test_intent("BTCUSDT", Side::Buy, 1.0, Some(100.0));
        assert!(mgr.check_position_limits(&cover, &account).is_ok());
    }

    #[test]
    fn test_aggressive_mode_bypasses_rate_limit() {
        let config = PreTradeRiskConfig {
            aggressive_mode: true,
            max_orders_per_second: 1,
            order_cooldown_ms: 1000,
            ..Default::default()
        };
        let mut mgr = DefaultRiskManager::with_clock(config, ManualClock::new(1_000_000));
        let account = create_test_account();
        let venue = VenueSpec::default();

        let intent1 = create_test_intent("BTCUSDT", Side::Buy, 0.01, Some(67000.0));
        let intent2 = create_test_intent("BTCUSDT", Side::Buy, 0.01, Some(67000.0));

        let approved = mgr.review_with_spec_at(vec![intent1, intent2], &account, &venue, 1_000_000);
        assert_eq!(approved.len(), 2);
    }

    #[test]
    fn test_emergency_stop() {
        let config = PreTradeRiskConfig::default();
        let mut mgr = DefaultRiskManager::with_clock(config, ManualClock::new(1_000_000));

        mgr.emergency_stop().unwrap();

        assert_eq!(mgr.config.max_position_per_symbol, Quantity::zero());
        assert_eq!(mgr.config.max_global_notional, Decimal::ZERO);
        assert_eq!(mgr.config.max_orders_per_second, 0);
        assert!(mgr.circuit_breaker.is_active);
        assert!(mgr.should_halt_trading(&AccountView::default()));
    }

    #[test]
    fn test_zero_tick_size_passthrough() {
        let price = Price::from_f64(67123.456789).unwrap();
        let tick_size = Price::from_f64(0.0).unwrap();

        let normalized = PrecisionNormalizer::normalize_price(price, tick_size);
        assert_eq!(normalized.0, price.0);
    }

    #[test]
    fn test_order_minimum_qty_validation() {
        let intent = OrderIntent {
            symbol: Symbol::new("BTCUSDT"),
            asset_class: hft_core::AssetClass::Crypto,
            product_type: hft_core::ProductType::Spot,
            compliance_context: hft_core::ComplianceContext::default(),
            side: Side::Buy,
            quantity: Quantity::from_f64(0.001).unwrap(),
            price: Some(Price::from_f64(67000.0).unwrap()),
            order_type: OrderType::Limit,
            time_in_force: TimeInForce::GTC,
            strategy_id: "test".to_string(),
            target_venue: None,
        };

        let result = PrecisionNormalizer::validate_order_minimums(
            &intent,
            Quantity::from_f64(0.01).unwrap(),
            Decimal::from(10),
        );
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("数量低于最小值"));
    }

    #[test]
    fn test_order_minimum_notional_validation() {
        let intent = OrderIntent {
            symbol: Symbol::new("BTCUSDT"),
            asset_class: hft_core::AssetClass::Crypto,
            product_type: hft_core::ProductType::Spot,
            compliance_context: hft_core::ComplianceContext::default(),
            side: Side::Buy,
            quantity: Quantity::from_f64(0.0001).unwrap(),
            price: Some(Price::from_f64(67000.0).unwrap()),
            order_type: OrderType::Limit,
            time_in_force: TimeInForce::GTC,
            strategy_id: "test".to_string(),
            target_venue: None,
        };

        let result = PrecisionNormalizer::validate_order_minimums(
            &intent,
            Quantity::from_f64(0.0001).unwrap(),
            Decimal::from(10),
        );
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("名义价值低于最小值"));
    }

    #[test]
    fn fill_event_does_not_fabricate_pnl() {
        let config = PreTradeRiskConfig::default();
        let mut mgr = DefaultRiskManager::with_clock(config, ManualClock::new(1_000_000));

        let fill_event = ExecutionEvent::Fill {
            order_id: OrderId("1".to_string()),
            fill_id: "fill_001".to_string(),
            price: Price::from_f64(67000.0).unwrap(),
            quantity: Quantity::from_f64(0.1).unwrap(),
            timestamp: 1_000_000,
        };

        mgr.on_execution_event(&fill_event);

        let metrics = mgr.get_risk_metrics();
        assert_eq!(metrics["account_metrics_available"], Decimal::ZERO);
        assert!(!metrics.contains_key("daily_pnl"));
    }

    #[test]
    fn review_captures_real_account_metrics() {
        let mut mgr = DefaultRiskManager::with_clock(
            PreTradeRiskConfig::default(),
            ManualClock::new(2_000_000),
        );
        let account = create_test_account();

        mgr.review_with_spec_at(Vec::new(), &account, &VenueSpec::default(), 2_000_000);

        let metrics = mgr.get_risk_metrics();
        assert_eq!(metrics["account_metrics_available"], Decimal::ONE);
        assert_eq!(metrics["realized_pnl"], Decimal::from(500));
        assert_eq!(metrics["unrealized_pnl"], Decimal::from(100));
        assert_eq!(metrics["total_pnl"], Decimal::from(600));
        assert_eq!(metrics["equity"], account.equity());
        assert_eq!(mgr.risk_metrics().last_update, 2_000_000);
    }

    #[test]
    fn test_risk_metrics_tracking() {
        let config = PreTradeRiskConfig::default();
        let mut mgr = DefaultRiskManager::with_clock(config, ManualClock::new(1_000_000));
        let symbol = Symbol::new("BTCUSDT");

        for i in 0..5u64 {
            mgr.update_state_at(&symbol, 1_000_000 + i * 200_000);
        }

        let metrics = mgr.get_risk_metrics();
        assert_eq!(
            *metrics.get("total_orders_today").unwrap(),
            Decimal::from(5)
        );
        assert!(metrics.contains_key("orders_this_second"));
        assert!(metrics.contains_key("orders_this_minute"));
        assert!(metrics.contains_key("orders_this_hour"));
    }

    #[test]
    fn test_should_halt_trading() {
        let config = PreTradeRiskConfig {
            max_daily_loss: Decimal::from(1000),
            max_drawdown_pct: 5.0,
            ..Default::default()
        };
        let mgr = DefaultRiskManager::new(config);

        let mut account = AccountView {
            realized_pnl: Decimal::from(-500),
            unrealized_pnl: Decimal::from(-400),
            ..Default::default()
        };
        assert!(!mgr.should_halt_trading(&account));

        account.realized_pnl = Decimal::from(-600);
        account.unrealized_pnl = Decimal::from(-500);
        assert!(mgr.should_halt_trading(&account));

        account.realized_pnl = Decimal::ZERO;
        account.unrealized_pnl = Decimal::ZERO;
        account.drawdown_pct = 5.1;
        assert!(mgr.should_halt_trading(&account));
    }

    #[test]
    fn test_sell_reduces_position() {
        let config = PreTradeRiskConfig {
            max_position_per_symbol: Quantity::from_f64(1.0).unwrap(),
            ..Default::default()
        };
        let mgr = DefaultRiskManager::new(config);
        let account = create_test_account();

        let intent = create_test_intent("BTCUSDT", Side::Sell, 0.3, Some(67000.0));

        let result = mgr.check_position_limits(&intent, &account);
        assert!(result.is_ok());
    }

    #[test]
    fn test_multiple_symbols_independent() {
        let config = PreTradeRiskConfig {
            max_position_per_symbol: Quantity::from_f64(1.0).unwrap(),
            order_cooldown_ms: 10,
            ..Default::default()
        };
        let mut mgr = DefaultRiskManager::with_clock(config, ManualClock::new(10_000_000));
        let account = AccountView::default();
        let venue = VenueSpec::default();

        let intent1 = create_test_intent("BTCUSDT", Side::Buy, 0.5, Some(67000.0));
        let intent2 = create_test_intent("ETHUSDT", Side::Buy, 0.5, Some(3500.0));

        let approved =
            mgr.review_with_spec_at(vec![intent1, intent2], &account, &venue, 10_000_000);
        assert_eq!(approved.len(), 2);
    }

    #[test]
    fn test_update_config_all_fields_and_snapshot() {
        let config = PreTradeRiskConfig::default();
        let mut mgr = DefaultRiskManager::new(config);

        assert_eq!(mgr.get_config_snapshot().max_order_size_usd, None);

        let update = RiskConfigUpdate {
            max_orders_per_second: Some(100),
            latency_threshold_us: Some(20_000),
            max_position_usd: Some(2_000_000.0),
            max_order_size_usd: Some(150_000.0),
            max_drawdown_pct: Some(7.5),
        };

        assert!(mgr.update_config(update).is_ok());
        let snapshot = mgr.get_config_snapshot();
        assert_eq!(snapshot.max_orders_per_second, 100);
        assert_eq!(snapshot.latency_threshold_us, 20_000);
        assert_eq!(snapshot.max_position_usd, 2_000_000.0);
        assert_eq!(snapshot.max_order_size_usd, Some(150_000.0));
        assert_eq!(snapshot.max_drawdown_pct, 7.5);
    }

    #[test]
    fn invalid_config_update_is_atomic() {
        let mut mgr = DefaultRiskManager::new(PreTradeRiskConfig::default());
        let before = mgr.get_config_snapshot();
        let update = RiskConfigUpdate {
            max_drawdown_pct: Some(10.0),
            max_position_usd: Some(-1.0),
            max_order_size_usd: Some(-5.0),
            ..Default::default()
        };

        assert!(mgr.update_config(update).is_err());
        let after = mgr.get_config_snapshot();
        assert_eq!(after.max_drawdown_pct, before.max_drawdown_pct);
        assert_eq!(after.max_position_usd, before.max_position_usd);
        assert_eq!(after.max_order_size_usd, before.max_order_size_usd);
    }

    #[test]
    fn consecutive_losses_trigger_circuit_breaker_and_reset_daily_stats_clears() {
        let config = PreTradeRiskConfig {
            circuit_breaker: Some(CircuitBreakerPolicy {
                daily_loss_threshold: Decimal::from(50_000),
                drawdown_threshold_pct: 50.0,
                consecutive_losses: 2,
                recovery_time_minutes: 10,
                starting_balance: Decimal::from(100_000),
            }),
            ..Default::default()
        };
        let mut mgr = DefaultRiskManager::with_clock(config, ManualClock::new(1_000_000));
        mgr.update_account_balance_at(Decimal::from(99_500), Decimal::from(-500), 1_000_000);
        mgr.update_account_balance_at(Decimal::from(99_000), Decimal::from(-500), 2_000_000);

        let account = AccountView {
            cash_balance: Decimal::from(99_000),
            ..Default::default()
        };
        assert!(mgr.check_circuit_breaker_at(&account, 3_000_000).is_err());
        assert_eq!(mgr.get_risk_report().circuit_breaker_triggers_today, 1);

        mgr.reset_daily_stats(Decimal::from(99_000));
        let report = mgr.get_risk_report();
        assert_eq!(report.consecutive_losses, 0);
        assert_eq!(report.circuit_breaker_triggers_today, 0);
        assert_eq!(report.daily_pnl, Decimal::ZERO);
    }

    #[test]
    fn paper_1000_starting_balance_never_false_trips_and_lazy_init_works() {
        let config = PreTradeRiskConfig {
            starting_balance: Some(Decimal::from(1_000)),
            max_daily_loss: Decimal::from(50),
            max_drawdown_pct: 15.0,
            circuit_breaker: Some(CircuitBreakerPolicy {
                daily_loss_threshold: Decimal::from(50),
                drawdown_threshold_pct: 15.0,
                consecutive_losses: 3,
                recovery_time_minutes: 60,
                starting_balance: Decimal::ZERO,
            }),
            ..Default::default()
        };
        let mut mgr = DefaultRiskManager::with_clock(config, ManualClock::new(1_000_000));
        let account = AccountView {
            cash_balance: Decimal::from(1_000),
            ..Default::default()
        };
        assert!(mgr.check_circuit_breaker_at(&account, 1_000_000).is_ok());

        // Also verify starting_balance: None initializes lazily from $1,000 equity without tripping.
        let lazy_cfg = PreTradeRiskConfig {
            starting_balance: None,
            circuit_breaker: Some(CircuitBreakerPolicy {
                daily_loss_threshold: Decimal::from(50),
                drawdown_threshold_pct: 15.0,
                consecutive_losses: 3,
                recovery_time_minutes: 60,
                starting_balance: Decimal::ZERO,
            }),
            ..Default::default()
        };
        let mut lazy_mgr = DefaultRiskManager::with_clock(lazy_cfg, ManualClock::new(1_000_000));
        lazy_mgr.on_account_update(&account, Decimal::ZERO, 1_000_000);
        assert!(!lazy_mgr.should_halt_trading(&account));
        assert!(lazy_mgr
            .check_circuit_breaker_at(&account, 2_000_000)
            .is_ok());
    }

    #[test]
    fn on_account_update_trips_on_consecutive_losses_drawdown_and_resets_on_utc_rollover() {
        let config = PreTradeRiskConfig {
            starting_balance: Some(Decimal::from(1_000)),
            max_daily_loss: Decimal::from(50),
            max_drawdown_pct: 15.0,
            circuit_breaker: Some(CircuitBreakerPolicy {
                daily_loss_threshold: Decimal::from(50),
                drawdown_threshold_pct: 15.0,
                consecutive_losses: 2,
                recovery_time_minutes: 60,
                starting_balance: Decimal::from(1_000),
            }),
            ..Default::default()
        };
        let day1 = 1_765_152_000_000_000u64;
        let day2 = day1 + 86_400_000_000u64;
        let mut mgr = DefaultRiskManager::with_clock(config, ManualClock::new(day1));

        let acc1 = AccountView {
            cash_balance: Decimal::from(990),
            realized_pnl: Decimal::from(-10),
            ..Default::default()
        };
        mgr.on_account_update(&acc1, Decimal::from(-10), day1 + 1_000);
        assert!(!mgr.circuit_breaker_state().is_active);
        assert_eq!(mgr.get_risk_report().consecutive_losses, 1);

        let acc2 = AccountView {
            cash_balance: Decimal::from(980),
            realized_pnl: Decimal::from(-20),
            ..Default::default()
        };
        mgr.on_account_update(&acc2, Decimal::from(-10), day1 + 2_000);
        assert!(
            mgr.circuit_breaker_state().is_active,
            "2 consecutive losses must trip CB"
        );

        // Next UTC day rollover resets daily_pnl and consecutive_losses.
        mgr.on_account_update(&acc2, Decimal::ZERO, day2 + 1_000);
        let report = mgr.get_risk_report();
        assert_eq!(report.daily_pnl, Decimal::ZERO);
        assert_eq!(report.consecutive_losses, 0);
    }

    #[test]
    fn max_concurrent_positions_blocks_fifth_symbol_and_reduce_only_bypasses_all_entry_halts() {
        let config = PreTradeRiskConfig {
            max_position_per_symbol: Quantity(Decimal::from(100)),
            max_global_notional: Decimal::from(100_000),
            max_orders_per_second: 100,
            order_cooldown_ms: 0,
            max_daily_loss: Decimal::from(50),
            max_drawdown_pct: 15.0,
            starting_balance: Some(Decimal::from(1_000)),
            max_concurrent_positions: Some(4),
            circuit_breaker: Some(CircuitBreakerPolicy {
                daily_loss_threshold: Decimal::from(50),
                drawdown_threshold_pct: 15.0,
                consecutive_losses: 1,
                recovery_time_minutes: 60,
                starting_balance: Decimal::from(1_000),
            }),
            ..Default::default()
        };
        let specs = HashMap::from([(VenueId::BYBIT_LINEAR, VenueSpec::bybit_linear())]);
        let now = 1_765_152_000_000_000u64;

        let mut account = AccountView {
            cash_balance: Decimal::from(1_000),
            ..Default::default()
        };
        for sym in ["BTCUSDT", "ETHUSDT", "SOLUSDT", "BNBUSDT"] {
            account.positions.insert(
                Symbol::new(sym),
                ports::Position {
                    symbol: Symbol::new(sym),
                    quantity: Quantity(Decimal::from(2)),
                    avg_price: Price(Decimal::from(100)),
                    unrealized_pnl: Decimal::ZERO,
                    realized_pnl: Decimal::ZERO,
                },
            );
        }

        let mut mgr = DefaultRiskManager::with_clock(config, ManualClock::new(now));
        let make_envelope = |sym: &str,
                             side: hft_core::Side,
                             qty: i64,
                             tif: hft_core::TimeInForce,
                             reduce_only: bool| {
            let mut intent = OrderIntent::crypto_spot(
                ports::OrderIntentSpec {
                    symbol: Symbol::new(sym),
                    side,
                    quantity: Quantity(Decimal::from(qty)),
                    order_type: hft_core::OrderType::Limit,
                    price: Some(Price(Decimal::from(92))),
                    time_in_force: tif,
                    strategy_id: "gbdt-wick".to_string(),
                },
                Some(VenueId::BYBIT_LINEAR),
            );
            intent.product_type = hft_core::ProductType::Perp;
            let mut lifecycle = ports::OrderIntentLifecycle::new(now, now + 60_000_000);
            lifecycle.reduce_only = reduce_only;
            ports::OrderIntentEnvelope::new(intent, lifecycle)
        };

        // 5th distinct symbol must be blocked by max_concurrent_positions=4.
        let fifth = make_envelope(
            "XRPUSDT",
            hft_core::Side::Buy,
            1,
            hft_core::TimeInForce::PostOnly,
            false,
        );
        assert!(mgr
            .review_account_envelopes_at(vec![fifth], &account, &specs, now)
            .is_empty());

        // Trip ALL entry halts: CB active, daily loss exceeded, drawdown exceeded!
        account.cash_balance = Decimal::from(800);
        account.realized_pnl = Decimal::from(-200);
        account.drawdown_pct = 20.0;
        mgr.on_account_update(&account, Decimal::from(-200), now + 1_000);
        assert!(mgr.should_halt_trading(&account));
        assert!(mgr.circuit_breaker_state().is_active);

        // Non-reduce-only entry is blocked during halt.
        let blocked_entry = make_envelope(
            "BTCUSDT",
            hft_core::Side::Buy,
            1,
            hft_core::TimeInForce::PostOnly,
            false,
        );
        assert!(mgr
            .review_account_envelopes_at(vec![blocked_entry], &account, &specs, now + 2_000)
            .is_empty());

        // D5: reduce_only=true Limit IOC closing SELL on open BTCUSDT position MUST PASS!
        let sl_exit = make_envelope(
            "BTCUSDT",
            hft_core::Side::Sell,
            2,
            hft_core::TimeInForce::IOC,
            true,
        );
        let approved =
            mgr.review_account_envelopes_at(vec![sl_exit], &account, &specs, now + 3_000);
        assert_eq!(approved.len(), 1);
        assert!(approved[0].lifecycle.reduce_only);

        // Fail-closed: reduce_only=true that tries to flip (qty 3 > pos 2) MUST BE REJECTED!
        let flip_exit = make_envelope(
            "BTCUSDT",
            hft_core::Side::Sell,
            3,
            hft_core::TimeInForce::IOC,
            true,
        );
        assert!(mgr
            .review_account_envelopes_at(vec![flip_exit], &account, &specs, now + 4_000)
            .is_empty());
    }

    #[test]
    fn precision_normalizer_fast_paths_match_decimal_division_bit_for_bit() {
        let steps = [
            Decimal::from_i128_with_scale(1, 0),
            Decimal::from_i128_with_scale(1, 1),
            Decimal::from_i128_with_scale(1, 2),
            Decimal::from_i128_with_scale(1, 3),
            Decimal::from_i128_with_scale(1, 4),
            Decimal::from_i128_with_scale(1, 6),
            Decimal::from_i128_with_scale(1, 8),
            Decimal::from_i128_with_scale(5, 2),
        ];
        let mut seed: u64 = 0xD1B5_4A32_D192_ED03;
        let mut next_u64 = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };

        for &step in &steps {
            for _ in 0..625 {
                let mag = (next_u64() % 100_000_000_000) as i128;
                let signed = if (next_u64() & 7) == 0 { -mag } else { mag };
                let scale = (next_u64() % 10) as u32;
                let value = Decimal::from_i128_with_scale(signed, scale);

                let expected_price = (value / step).round() * step;
                let actual_price =
                    PrecisionNormalizer::normalize_price(Price(value), Price(step)).0;
                assert_eq!(
                    actual_price, expected_price,
                    "price mismatch value={value} step={step}"
                );
                assert_eq!(
                    actual_price.serialize(),
                    expected_price.serialize(),
                    "price scale mismatch value={value} step={step}"
                );

                let expected_qty = (value / step).floor() * step;
                let actual_qty =
                    PrecisionNormalizer::normalize_quantity(Quantity(value), Quantity(step)).0;
                assert_eq!(
                    actual_qty, expected_qty,
                    "qty mismatch value={value} step={step}"
                );
                assert_eq!(
                    actual_qty.serialize(),
                    expected_qty.serialize(),
                    "qty scale mismatch value={value} step={step}"
                );
            }
        }
    }

    #[test]
    fn slot_indexed_overlay_enforces_exact_cumulative_notional_and_resets_dirty_slots() {
        let config = PreTradeRiskConfig {
            aggressive_mode: true,
            max_position_per_symbol: Quantity::from_f64(10.0).unwrap(),
            max_global_notional: Decimal::from(2_500),
            max_concurrent_positions: Some(2),
            ..Default::default()
        };

        let mut mgr = DefaultRiskManager::with_clock(config, ManualClock::new(1_000_000));
        let btc = Symbol::new("BTCUSDT");
        let eth = Symbol::new("ETHUSDT");
        let sol = Symbol::new("SOLUSDT");
        let btc_slot = mgr.register_symbol_slot(&btc);
        let eth_slot = mgr.register_symbol_slot(&eth);
        assert_eq!(mgr.symbol_slot(&btc), Some(btc_slot));
        assert_eq!(mgr.symbol_slot(&eth), Some(eth_slot));
        assert_ne!(btc_slot, eth_slot);

        let venue = VenueSpec {
            tick_size: Price::from_f64(0.01).unwrap(),
            lot_size: Quantity::from_f64(0.01).unwrap(),
            min_qty: Quantity::from_f64(0.01).unwrap(),
            min_notional: Decimal::from(1),
            ..Default::default()
        };
        let account = AccountView {
            cash_balance: Decimal::from(100_000),
            ..Default::default()
        };

        // Batch 1: BTC $1,000 + BTC $1,000 (hits MRU + slot overlay!) + ETH $400 (2nd symbol, total $2,400)
        // + SOL $50 (rejected: max_concurrent_positions = 2) + ETH $400 (rejected: 2 * $400 + $2,000 = $2,800 > $2,500).
        let intents = vec![
            create_test_intent("BTCUSDT", Side::Buy, 1.0, Some(1_000.0)),
            create_test_intent("BTCUSDT", Side::Buy, 1.0, Some(1_000.0)),
            create_test_intent("ETHUSDT", Side::Buy, 1.0, Some(400.0)),
            create_test_intent("SOLUSDT", Side::Buy, 1.0, Some(50.0)),
            create_test_intent("ETHUSDT", Side::Buy, 1.0, Some(400.0)),
        ];
        let approved = mgr.review_with_spec_at(intents, &account, &venue, 1_000_000);
        assert_eq!(approved.len(), 3);
        assert_eq!(approved[0].symbol, btc);
        assert_eq!(approved[1].symbol, btc);
        assert_eq!(approved[2].symbol, eth);

        // Batch 2 on the same flat account must see clean reset dirty slots (SOL now allowed).
        let batch2 = vec![create_test_intent("SOLUSDT", Side::Buy, 1.0, Some(500.0))];
        let approved2 = mgr.review_with_spec_at(batch2, &account, &venue, 1_100_000);
        assert_eq!(approved2.len(), 1);
        assert_eq!(approved2[0].symbol, sol);
    }
}
