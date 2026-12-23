"""Fail-closed RiskGuard, LiveSmall activation envelope, and intraday risk sentinel."""

from __future__ import annotations

import datetime
import hashlib
import hmac
import json
import math
import os
from dataclasses import asdict, dataclass, field
from enum import Enum
from typing import Dict, List, Mapping, Optional, Sequence, Tuple

from .spec import (
    SPEC_VERSION,
    DualSleeveBreakoutOverlayParams,
    RiskLimits,
    StrategyProfile,
    dual_sleeve_breakout_params,
    is_dual_sleeve_breakout_profile,
    risk_limits_for_profile,
    spec_sha256,
)


class ExecutionMode(str, Enum):
    SHADOW = "shadow"
    LIVE_SMALL = "live_small"


class RiskRejectionError(RuntimeError):
    """Raised when a fail-closed risk or governance gate rejects an action."""


@dataclass(frozen=True)
class LiveSmallEnvelope:
    """Explicit bounded authorization envelope required for LiveSmall order submission."""

    envelope_id: str
    mode: str
    venue: str
    account_id: str
    profile: str
    spec_version: str
    spec_sha256: str
    expires_at_utc: str
    max_nav_usd: float
    max_gross_leverage: float
    max_single_coin_weight: float
    max_order_usd: float
    max_slippage_bps: float
    max_emergency_slippage_bps: Optional[float] = None
    hmac_sha256: Optional[str] = None

    @classmethod
    def from_file(cls, path: str) -> "LiveSmallEnvelope":
        with open(path, "r", encoding="utf-8") as f:
            raw = json.load(f)
        return cls(**raw)

    def canonical_payload_bytes(self) -> bytes:
        d = asdict(self)
        d.pop("hmac_sha256", None)
        if d.get("max_emergency_slippage_bps") is None:
            d.pop("max_emergency_slippage_bps", None)
        return json.dumps(d, sort_keys=True, separators=(",", ":")).encode("utf-8")


@dataclass
class PositionState:
    symbol: str
    bybit_symbol: str
    qty: float  # signed base qty (+long, -short)
    entry_price: float
    day_ref_price: float
    last_mark_price: float
    stopped_today: bool = False


@dataclass
class BreakoutPositionState:
    """Tracked 4h Sleeve B demon-coin OI breakout long overlay position."""

    symbol: str
    bybit_symbol: str
    qty: float
    entry_price: float
    peak_price: float
    sl_price: float
    opened_at_ms: int
    deadline_ms: int
    last_peak_check_ms: int = 0
    last_evaluated_1h_bar_ms: int = -1
    entry_oi_chg_7d: float = 0.0
    entry_prem_24h_bps: float = 0.0
    pending_exit_reason: Optional[str] = None
    bar_peak_price: float = 0.0

    def __post_init__(self) -> None:
        if self.bar_peak_price <= 0.0:
            self.bar_peak_price = self.entry_price if self.entry_price > 0.0 else self.peak_price


@dataclass
class RuntimeState:
    """Durable state persisted atomically across daily and intraday cycles."""

    mode: str = ExecutionMode.SHADOW.value
    profile: str = StrategyProfile.MAIN_B_ALLWEATHER_4F.value
    equity_usd: float = 10000.0
    peak_equity_usd: float = 10000.0
    day_peak_equity_usd: float = 10000.0
    last_rebalance_day_utc: Optional[str] = None
    live_initialized: bool = False
    paused: bool = False
    pause_reason: Optional[str] = None
    halved_today: bool = False
    halve_target_abs_qty: Dict[str, float] = field(default_factory=dict)
    pending_coin_stops: List[str] = field(default_factory=list)
    stopped_symbols_today: List[str] = field(default_factory=list)
    cumulative_funding_usd: float = 0.0
    cumulative_fees_usd: float = 0.0
    ema_weights_a: Dict[str, float] = field(default_factory=dict)
    ema_weights_tsmom: Dict[str, float] = field(default_factory=dict)
    daily_refs_day_utc: Optional[str] = None
    daily_ref_prices: Dict[str, float] = field(default_factory=dict)
    funding_epoch_start_ms: Optional[int] = None
    last_funding_settled_ms: Optional[int] = None
    intraday_funding_settled_rates: Dict[str, float] = field(default_factory=dict)
    funding_settled_by_day: Dict[str, Dict[str, float]] = field(default_factory=dict)
    positions: Dict[str, PositionState] = field(default_factory=dict)
    last_breakout_scan_4h_ms: Optional[int] = None
    breakout_cooldown_until_ms: Dict[str, int] = field(default_factory=dict)
    breakout_positions: Dict[str, BreakoutPositionState] = field(default_factory=dict)
    pending_breakout_entries: Dict[str, BreakoutPositionState] = field(default_factory=dict)

    def to_dict(self) -> dict:
        d = asdict(self)
        return d

    @classmethod
    def from_dict(cls, raw: Mapping[str, object]) -> "RuntimeState":
        pos_raw = raw.get("positions", {})
        positions: Dict[str, PositionState] = {}
        if isinstance(pos_raw, Mapping):
            for k, v in pos_raw.items():
                if isinstance(v, Mapping):
                    positions[str(k)] = PositionState(**v)  # type: ignore[arg-type]
        bo_raw = raw.get("breakout_positions", {})
        breakout_positions: Dict[str, BreakoutPositionState] = {}
        if isinstance(bo_raw, Mapping):
            for k, v in bo_raw.items():
                if isinstance(v, Mapping):
                    breakout_positions[str(k)] = BreakoutPositionState(**v)  # type: ignore[arg-type]
        pbo_raw = raw.get("pending_breakout_entries", {})
        pending_breakout_entries: Dict[str, BreakoutPositionState] = {}
        if isinstance(pbo_raw, Mapping):
            for k, v in pbo_raw.items():
                if isinstance(v, Mapping):
                    pending_breakout_entries[str(k)] = BreakoutPositionState(**v)  # type: ignore[arg-type]
        return cls(
            mode=str(raw.get("mode", ExecutionMode.SHADOW.value)),
            profile=str(raw.get("profile", StrategyProfile.MAIN_B_ALLWEATHER_4F.value)),
            equity_usd=float(raw.get("equity_usd", 10000.0)),  # type: ignore[arg-type]
            peak_equity_usd=float(raw.get("peak_equity_usd", 10000.0)),  # type: ignore[arg-type]
            day_peak_equity_usd=float(raw.get("day_peak_equity_usd", 10000.0)),  # type: ignore[arg-type]
            last_rebalance_day_utc=(
                str(raw["last_rebalance_day_utc"])
                if raw.get("last_rebalance_day_utc") is not None
                else None
            ),
            live_initialized=bool(raw.get("live_initialized", False)),
            paused=bool(raw.get("paused", False)),
            pause_reason=(
                str(raw["pause_reason"]) if raw.get("pause_reason") is not None else None
            ),
            halved_today=bool(raw.get("halved_today", False)),
            halve_target_abs_qty={
                str(k): float(v)
                for k, v in dict(raw.get("halve_target_abs_qty", {})).items()  # type: ignore[arg-type]
            },
            pending_coin_stops=[str(s) for s in list(raw.get("pending_coin_stops", []))],  # type: ignore[arg-type]
            stopped_symbols_today=[str(s) for s in list(raw.get("stopped_symbols_today", []))],  # type: ignore[arg-type]
            cumulative_funding_usd=float(raw.get("cumulative_funding_usd", 0.0)),  # type: ignore[arg-type]
            cumulative_fees_usd=float(raw.get("cumulative_fees_usd", 0.0)),  # type: ignore[arg-type]
            ema_weights_a={
                str(k): float(v)
                for k, v in dict(raw.get("ema_weights_a", {})).items()  # type: ignore[arg-type]
            },
            ema_weights_tsmom={
                str(k): float(v)
                for k, v in dict(raw.get("ema_weights_tsmom", {})).items()  # type: ignore[arg-type]
            },
            daily_refs_day_utc=(
                str(raw["daily_refs_day_utc"])
                if raw.get("daily_refs_day_utc") is not None
                else None
            ),
            daily_ref_prices={
                str(k): float(v)
                for k, v in dict(raw.get("daily_ref_prices", {})).items()  # type: ignore[arg-type]
            },
            funding_epoch_start_ms=(
                int(raw["funding_epoch_start_ms"])  # type: ignore[arg-type]
                if raw.get("funding_epoch_start_ms") is not None
                else None
            ),
            last_funding_settled_ms=(
                int(raw["last_funding_settled_ms"])  # type: ignore[arg-type]
                if raw.get("last_funding_settled_ms") is not None
                else None
            ),
            intraday_funding_settled_rates={
                str(k): float(v)
                for k, v in dict(raw.get("intraday_funding_settled_rates", {})).items()  # type: ignore[arg-type]
            },
            funding_settled_by_day={
                str(day_k): {str(sk): float(sv) for sk, sv in dict(day_v).items()}  # type: ignore[arg-type]
                for day_k, day_v in dict(raw.get("funding_settled_by_day", {})).items()  # type: ignore[arg-type]
            },
            positions=positions,
            last_breakout_scan_4h_ms=(
                int(raw["last_breakout_scan_4h_ms"])  # type: ignore[arg-type]
                if raw.get("last_breakout_scan_4h_ms") is not None
                else None
            ),
            breakout_cooldown_until_ms={
                str(k): int(v)
                for k, v in dict(raw.get("breakout_cooldown_until_ms", {})).items()  # type: ignore[arg-type]
            },
            breakout_positions=breakout_positions,
            pending_breakout_entries=pending_breakout_entries,
        )


@dataclass(frozen=True)
class OrderIntent:
    """Validated order intent emitted by rebalance or risk sentinel."""

    symbol: str
    bybit_symbol: str
    side: str  # "Buy" or "Sell"
    delta_qty: float  # positive base quantity
    notional_usd: float
    ref_price: float
    bid_price: float
    ask_price: float
    reduce_only: bool
    reason: str


@dataclass(frozen=True)
class IntradayRiskDecision:
    """Action decision emitted by the intraday risk sentinel."""

    equity_usd: float
    intraday_dd_pct: float
    action: str  # "ok", "single_coin_stop", "emergency_halve", "kill_switch_flatten"
    reduce_only_intents: Tuple[OrderIntent, ...]
    triggered_symbols: Tuple[str, ...]
    latch_pause: bool
    pause_reason: Optional[str]
    missing_bbo_symbols: Tuple[str, ...] = ()


def _parse_iso_utc(ts: str) -> datetime.datetime:
    if ts.endswith("Z"):
        ts = ts[:-1] + "+00:00"
    dt = datetime.datetime.fromisoformat(ts)
    if dt.tzinfo is None:
        dt = dt.replace(tzinfo=datetime.timezone.utc)
    return dt.astimezone(datetime.timezone.utc)


def _evaluate_breakout_position_exit_detailed(
    bp: BreakoutPositionState,
    bars_1h: Sequence[Tuple[int, float, float]],
    live_mid: Optional[float],
    now_ms: int,
    params: DualSleeveBreakoutOverlayParams,
) -> Tuple[float, float, Optional[str]]:
    """Return (overall_peak, closed_bar_peak, exit_reason) keeping live peak separate from historical bar baseline."""
    hist_peak = (
        bp.bar_peak_price
        if bp.bar_peak_price > 0.0
        else (bp.entry_price if bp.entry_price > 0.0 else bp.peak_price)
    )
    overall_peak = max(bp.peak_price, hist_peak)
    has_live = live_mid is not None and math.isfinite(live_mid) and live_mid > 0.0
    if bp.pending_exit_reason is not None:
        return (
            (max(overall_peak, float(live_mid)) if has_live else overall_peak),
            hist_peak,
            bp.pending_exit_reason,
        )

    for _ts, h, l in sorted(bars_1h, key=lambda x: x[0]):
        if _ts <= bp.last_evaluated_1h_bar_ms:
            continue
        if not (math.isfinite(h) and math.isfinite(l) and h > 0.0 and l > 0.0):
            continue
        if l <= bp.sl_price:
            return overall_peak, hist_peak, "hard_sl_10pct"
        # Check historical bar low ONLY against hist_peak (closed bars strictly prior to _ts),
        # never against an intra-hour live quote observed later in the same hour (e.g. 08:59 live=149 vs 08:01 low=100).
        if l <= hist_peak * (1.0 - params.trailing_stop_pct):
            return overall_peak, hist_peak, "trailing_stop_20pct"
        if h > hist_peak:
            hist_peak = h
        if hist_peak > overall_peak:
            overall_peak = hist_peak

    if has_live:
        mid_val = float(live_mid)
        if mid_val <= bp.sl_price:
            return overall_peak, hist_peak, "hard_sl_10pct"
        if mid_val > overall_peak:
            overall_peak = mid_val
        if mid_val <= overall_peak * (1.0 - params.trailing_stop_pct):
            return overall_peak, hist_peak, "trailing_stop_20pct"
    if now_ms >= bp.deadline_ms:
        return overall_peak, hist_peak, "max_hold_168h"
    return overall_peak, hist_peak, None


def evaluate_breakout_position_exit(
    bp: BreakoutPositionState,
    bars_1h: Sequence[Tuple[int, float, float]],
    live_mid: Optional[float],
    now_ms: int,
    params: DualSleeveBreakoutOverlayParams,
) -> Tuple[float, Optional[str]]:
    """Evaluate hard SL (-10%), trailing stop (-20% from peak), and 168h max hold chronologically."""
    overall_peak, _hist_peak, reason = _evaluate_breakout_position_exit_detailed(
        bp, bars_1h, live_mid, now_ms, params
    )
    return overall_peak, reason


class RiskGuard:
    """Fail-closed risk & governance gatekeeper shared by Shadow and LiveSmall."""

    def __init__(
        self,
        mode: ExecutionMode,
        profile: StrategyProfile,
        limits: Optional[RiskLimits] = None,
        envelope: Optional[LiveSmallEnvelope] = None,
        confirm_live_small: bool = False,
        hmac_secret: Optional[str] = None,
    ) -> None:
        self.mode = mode
        self.profile = profile
        self.limits = limits if limits is not None else risk_limits_for_profile(profile)
        self.envelope = envelope
        self.confirm_live_small = confirm_live_small
        self._hmac_secret = hmac_secret

    def _profile_emergency_slippage_cap(self) -> float:
        if self.limits.emergency_max_slippage_bps is not None:
            return float(self.limits.emergency_max_slippage_bps)
        return float(self.limits.max_slippage_bps)

    def effective_order_limits(self, nav_usd: float) -> Tuple[float, float, float, float]:
        """Return (max_gross, max_single_coin_w, max_order_usd, max_slippage_bps)."""
        if self.mode == ExecutionMode.LIVE_SMALL and self.envelope is not None:
            return (
                min(self.limits.max_gross_leverage, self.envelope.max_gross_leverage),
                min(self.limits.max_single_coin_weight, self.envelope.max_single_coin_weight),
                self.envelope.max_order_usd,
                min(self.limits.max_slippage_bps, self.envelope.max_slippage_bps),
            )
        return (
            self.limits.max_gross_leverage,
            self.limits.max_single_coin_weight,
            max(nav_usd * self.limits.max_single_coin_weight * 2.0, 1e-6),
            self.limits.max_slippage_bps,
        )

    def effective_emergency_slippage_bps(self, nav_usd: float) -> float:
        """Return signed slippage/spread bound for emergency reduce-only exits."""
        _, _, _, normal_slip_bps = self.effective_order_limits(nav_usd)
        emerg_cap = self._profile_emergency_slippage_cap()
        if self.mode == ExecutionMode.LIVE_SMALL and self.envelope is not None:
            if self.envelope.max_emergency_slippage_bps is not None:
                return max(normal_slip_bps, min(emerg_cap, float(self.envelope.max_emergency_slippage_bps)))
            return normal_slip_bps
        return max(normal_slip_bps, emerg_cap)

    def validate_activation(
        self,
        now_utc: datetime.datetime,
        nav_usd: float,
        allow_nav_above_cap_for_reduce_only: bool = False,
        authenticated_account_id: Optional[str] = None,
    ) -> None:
        """Fail closed if LiveSmall is requested without a complete, valid, unexpired signed envelope."""
        if not (math.isfinite(nav_usd) and nav_usd > 0.0):
            raise RiskRejectionError(f"invalid nav_usd: {nav_usd}")

        if self.mode == ExecutionMode.SHADOW:
            return

        if not self.confirm_live_small:
            raise RiskRejectionError(
                "live_small requires explicit confirm_live_small=True authorization flag"
            )
        if self.envelope is None:
            raise RiskRejectionError("live_small requires a verified LiveSmallEnvelope")
        env = self.envelope
        if env.mode != ExecutionMode.LIVE_SMALL.value:
            raise RiskRejectionError(f"envelope mode mismatch: {env.mode}")
        if env.venue != "bybit":
            raise RiskRejectionError(f"envelope venue mismatch: {env.venue}")
        if not env.account_id or not env.account_id.strip():
            raise RiskRejectionError("envelope account_id must be non-empty")
        if authenticated_account_id is not None:
            auth_id = str(authenticated_account_id).strip()
            if not auth_id or not hmac.compare_digest(env.account_id.strip(), auth_id):
                raise RiskRejectionError(
                    f"authenticated Bybit account '{auth_id}' does not match envelope account_id '{env.account_id}'"
                )
        if env.profile != self.profile.value:
            raise RiskRejectionError(
                f"envelope profile {env.profile} != runtime profile {self.profile.value}"
            )
        if env.spec_version != SPEC_VERSION:
            raise RiskRejectionError(f"envelope spec_version mismatch: {env.spec_version}")
        expected_sha = spec_sha256(self.profile)
        if env.spec_sha256 != expected_sha:
            raise RiskRejectionError(
                f"envelope spec_sha256 mismatch: {env.spec_sha256} != {expected_sha}"
            )
        exp_dt = _parse_iso_utc(env.expires_at_utc)
        if now_utc >= exp_dt:
            raise RiskRejectionError(f"envelope expired at {env.expires_at_utc}")
        if (not allow_nav_above_cap_for_reduce_only) and nav_usd > env.max_nav_usd:
            raise RiskRejectionError(f"nav_usd {nav_usd:.2f} exceeds envelope max_nav_usd {env.max_nav_usd:.2f}")
        if env.max_gross_leverage > self.limits.max_gross_leverage or env.max_gross_leverage <= 0.0:
            raise RiskRejectionError(f"envelope max_gross_leverage out of bounds: {env.max_gross_leverage}")
        if env.max_single_coin_weight > self.limits.max_single_coin_weight or env.max_single_coin_weight <= 0.0:
            raise RiskRejectionError(f"envelope max_single_coin_weight out of bounds: {env.max_single_coin_weight}")
        if env.max_slippage_bps > self.limits.max_slippage_bps or env.max_slippage_bps <= 0.0:
            raise RiskRejectionError(f"envelope max_slippage_bps out of bounds: {env.max_slippage_bps}")
        if env.max_emergency_slippage_bps is not None:
            emerg_cap = self._profile_emergency_slippage_cap()
            if (
                not math.isfinite(env.max_emergency_slippage_bps)
                or env.max_emergency_slippage_bps < env.max_slippage_bps
                or env.max_emergency_slippage_bps > emerg_cap
            ):
                raise RiskRejectionError(
                    f"envelope max_emergency_slippage_bps out of bounds [{env.max_slippage_bps}, {emerg_cap}]: {env.max_emergency_slippage_bps}"
                )
        if env.max_order_usd <= 0.0:
            raise RiskRejectionError(f"envelope max_order_usd must be positive: {env.max_order_usd}")

        key_material = (
            self._hmac_secret
            if self._hmac_secret is not None
            else os.environ.get("MONDAY_ENVELOPE_HMAC_KEY", "").strip()
        )
        if not key_material:
            raise RiskRejectionError(
                "live_small requires MONDAY_ENVELOPE_HMAC_KEY to verify signed LiveSmallEnvelope"
            )
        if not env.hmac_sha256:
            raise RiskRejectionError("envelope missing required hmac_sha256 signature")
        expected_sig = hmac.new(
            key_material.encode("utf-8"), env.canonical_payload_bytes(), hashlib.sha256
        ).hexdigest()
        if not hmac.compare_digest(env.hmac_sha256, expected_sig):
            raise RiskRejectionError("envelope hmac_sha256 verification failed")

    def validate_orders_for_submission(
        self,
        intents: Sequence[OrderIntent],
        nav_usd: float,
        now_utc: datetime.datetime,
        authenticated_account_id: Optional[str] = None,
    ) -> None:
        """Enforce order-size and slippage/spread limits on EVERY order path (including reduce-only)."""
        all_reduce_only = bool(intents) and all(o.reduce_only for o in intents)
        self.validate_activation(
            now_utc,
            nav_usd,
            allow_nav_above_cap_for_reduce_only=all_reduce_only,
            authenticated_account_id=authenticated_account_id,
        )
        _, _, max_order_usd, max_slip_bps = self.effective_order_limits(nav_usd)
        emerg_slip_bps = self.effective_emergency_slippage_bps(nav_usd)
        enforce_reduce_only_caps = self.mode == ExecutionMode.LIVE_SMALL

        for order in intents:
            if not (math.isfinite(order.delta_qty) and order.delta_qty > 0.0):
                raise RiskRejectionError(f"invalid order qty for {order.symbol}: {order.delta_qty}")
            if not (math.isfinite(order.notional_usd) and order.notional_usd > 0.0):
                raise RiskRejectionError(f"invalid order notional for {order.symbol}")
            if (enforce_reduce_only_caps or not order.reduce_only) and order.notional_usd > max_order_usd + 1e-6:
                raise RiskRejectionError(
                    f"order notional breach for {order.symbol}: ${order.notional_usd:.2f} > max ${max_order_usd:.2f}"
                )
            if not (order.bid_price > 0.0 and order.ask_price > order.bid_price):
                raise RiskRejectionError(
                    f"invalid BBO for {order.symbol}: bid={order.bid_price}, ask={order.ask_price}"
                )
            mid = 0.5 * (order.bid_price + order.ask_price)
            spread_bps = (order.ask_price - order.bid_price) / mid * 1e4
            is_emergency = bool(order.reduce_only and order.reason != "daily_rebalance")
            allowed_slip_bps = emerg_slip_bps if is_emergency else max_slip_bps
            if (enforce_reduce_only_caps or not order.reduce_only) and spread_bps > allowed_slip_bps:
                raise RiskRejectionError(
                    f"spread/slippage gate breach for {order.symbol}: {spread_bps:.2f}bp > {allowed_slip_bps:.2f}bp"
                )

    def validate_rebalance_batch(
        self,
        state: RuntimeState,
        target_weights: Mapping[str, float],
        intents: Sequence[OrderIntent],
        data_age_sec: float,
        valid_symbol_count: int,
        now_utc: datetime.datetime,
        post_rebalance_weights: Optional[Mapping[str, float]] = None,
        authenticated_account_id: Optional[str] = None,
        signal_day_utc: Optional[str] = None,
    ) -> None:
        """Fail-closed pre-trade gate checked before ANY rebalance order is sent."""
        if state.paused:
            raise RiskRejectionError(
                f"runtime is paused ({state.pause_reason}); cannot auto-resume or submit rebalance"
            )
        if state.pending_coin_stops:
            raise RiskRejectionError(
                f"pending single-coin stops {state.pending_coin_stops} must finish via monitor before rebalancing"
            )
        if state.halve_target_abs_qty:
            raise RiskRejectionError(
                f"pending emergency halve {sorted(state.halve_target_abs_qty.keys())} must finish via monitor before rebalancing"
            )
        active_day = state.daily_refs_day_utc or state.last_rebalance_day_utc
        is_same_trading_day = (
            signal_day_utc is None
            or active_day is None
            or active_day == signal_day_utc
        )
        if state.halved_today and is_same_trading_day:
            raise RiskRejectionError(
                f"emergency halve already completed for {signal_day_utc or 'current UTC day'}; cannot restore risk until next UTC day"
            )
        if is_same_trading_day:
            stopped_set = set(state.stopped_symbols_today) | {
                s for s, p in state.positions.items() if p.stopped_today
            }
            reopened = sorted({o.symbol for o in intents if (not o.reduce_only) and o.symbol in stopped_set})
            if reopened:
                raise RiskRejectionError(
                    f"cannot reopen single-coin stopped symbol(s) {reopened} on the same UTC trading day"
                )
        self.validate_activation(
            now_utc, state.equity_usd, authenticated_account_id=authenticated_account_id
        )
        if not math.isfinite(data_age_sec) or data_age_sec < -5.0 or data_age_sec > self.limits.stale_data_max_age_sec:
            raise RiskRejectionError(
                f"stale or invalid market data age: age={data_age_sec:.1f}s (limit={self.limits.stale_data_max_age_sec}s)"
            )
        if valid_symbol_count < self.limits.min_valid_universe_symbols:
            raise RiskRejectionError(
                f"insufficient universe: {valid_symbol_count} < {self.limits.min_valid_universe_symbols}"
            )

        max_gross, max_coin_w, _, _ = self.effective_order_limits(state.equity_usd)

        def _check_weight_map(label: str, wmap: Mapping[str, float]) -> None:
            gross = 0.0
            for sym, w in wmap.items():
                if not math.isfinite(w):
                    raise RiskRejectionError(f"non-finite {label} weight for {sym}: {w}")
                if abs(w) > max_coin_w + 1e-6:
                    raise RiskRejectionError(
                        f"single-coin {label} weight breach for {sym}: |{w:.4f}| > {max_coin_w:.4f}"
                    )
                gross += abs(w)
            if gross > max_gross + 1e-5:
                raise RiskRejectionError(
                    f"gross leverage {label} breach: {gross:.4f} > {max_gross:.4f}"
                )

        _check_weight_map("target", target_weights)
        if post_rebalance_weights is not None:
            has_risk_increasing = any(not o.reduce_only for o in intents)
            if has_risk_increasing:
                _check_weight_map("post-rebalance", post_rebalance_weights)

        self.validate_orders_for_submission(
            intents=intents,
            nav_usd=state.equity_usd,
            now_utc=now_utc,
            authenticated_account_id=authenticated_account_id,
        )

    def evaluate_intraday_risk(
        self,
        state: RuntimeState,
        live_bbo: Mapping[str, Tuple[float, float]],
        now_ms: Optional[int] = None,
        closed_1h_bars_by_sym: Optional[Mapping[str, Sequence[Tuple[int, float, float]]]] = None,
    ) -> IntradayRiskDecision:
        """Evaluate 25%/35% coin stop, Sleeve B breakout SL/trail/TTL, -5%/-7% halve, and kill-switch."""

        def _valid_bbo(sym: str) -> Optional[Tuple[float, float]]:
            bbo = live_bbo.get(sym)
            if bbo is None:
                return None
            bid, ask = bbo
            if math.isfinite(bid) and math.isfinite(ask) and bid > 0.0 and ask > bid:
                return (bid, ask)
            return None

        # Mark open positions to live mid prices
        unrealized_delta = 0.0
        for sym, pos in state.positions.items():
            if pos.qty == 0.0:
                continue
            valid = _valid_bbo(sym)
            if valid is None:
                continue
            bid, ask = valid
            mid = 0.5 * (bid + ask)
            unrealized_delta += pos.qty * (mid - pos.last_mark_price)

        cur_eq = state.equity_usd + unrealized_delta
        day_peak = max(state.day_peak_equity_usd, cur_eq)
        dd_pct = max(0.0, 1.0 - cur_eq / max(day_peak, 1e-9))

        # 0) Latched kill-switch pause: keep flattening any residual open positions until confirmed flat!
        #    Never synthesize fake BBO when live quotes are absent; keep unquoted positions open and report them.
        if state.paused:
            residual_orders: List[OrderIntent] = []
            residual_syms: List[str] = []
            missing_bbo_syms: List[str] = []
            for sym, pos in state.positions.items():
                if abs(pos.qty) <= 1e-12:
                    continue
                valid = _valid_bbo(sym)
                if valid is None:
                    missing_bbo_syms.append(sym)
                    continue
                bid, ask = valid
                mid = 0.5 * (bid + ask)
                side = "Sell" if pos.qty > 0.0 else "Buy"
                residual_orders.append(
                    OrderIntent(
                        symbol=sym,
                        bybit_symbol=pos.bybit_symbol,
                        side=side,
                        delta_qty=abs(pos.qty),
                        notional_usd=abs(pos.qty) * mid,
                        ref_price=mid,
                        bid_price=bid,
                        ask_price=ask,
                        reduce_only=True,
                        reason="portfolio_hard_kill_switch_residual_flatten",
                    )
                )
                residual_syms.append(sym)
            if residual_orders or missing_bbo_syms:
                return IntradayRiskDecision(
                    equity_usd=cur_eq,
                    intraday_dd_pct=dd_pct,
                    action="kill_switch_flatten",
                    reduce_only_intents=tuple(residual_orders),
                    triggered_symbols=tuple(residual_syms),
                    latch_pause=True,
                    pause_reason=state.pause_reason or "latched_kill_switch_residual_flatten",
                    missing_bbo_symbols=tuple(missing_bbo_syms),
                )
            return IntradayRiskDecision(
                equity_usd=cur_eq,
                intraday_dd_pct=dd_pct,
                action="ok",
                reduce_only_intents=(),
                triggered_symbols=(),
                latch_pause=True,
                pause_reason=state.pause_reason,
                missing_bbo_symbols=(),
            )

        # 1) Hard Kill-Switch (-10% intraday DD): flatten ALL positions + latch paused=True!
        if dd_pct >= self.limits.portfolio_hard_kill_switch_dd_pct:
            flatten_orders: List[OrderIntent] = []
            trig: List[str] = []
            missing_bbo_syms: List[str] = []
            for sym, pos in state.positions.items():
                if abs(pos.qty) <= 1e-12:
                    continue
                valid = _valid_bbo(sym)
                if valid is None:
                    missing_bbo_syms.append(sym)
                    continue
                bid, ask = valid
                mid = 0.5 * (bid + ask)
                side = "Sell" if pos.qty > 0.0 else "Buy"
                flatten_orders.append(
                    OrderIntent(
                        symbol=sym,
                        bybit_symbol=pos.bybit_symbol,
                        side=side,
                        delta_qty=abs(pos.qty),
                        notional_usd=abs(pos.qty) * mid,
                        ref_price=mid,
                        bid_price=bid,
                        ask_price=ask,
                        reduce_only=True,
                        reason="portfolio_hard_kill_switch_10pct",
                    )
                )
                trig.append(sym)
            return IntradayRiskDecision(
                equity_usd=cur_eq,
                intraday_dd_pct=dd_pct,
                action="kill_switch_flatten",
                reduce_only_intents=tuple(flatten_orders),
                triggered_symbols=tuple(trig),
                latch_pause=True,
                pause_reason=f"intraday_dd_{dd_pct*100:.2f}pct_exceeded_{self.limits.portfolio_hard_kill_switch_dd_pct*100:.1f}pct",
                missing_bbo_symbols=tuple(missing_bbo_syms),
            )

        # 2) Evaluate Single-Coin Intraday Hard Squeeze Stops (adverse move from daily reference price
        #    OR already latched in state.pending_coin_stops until confirmed flat on exchange!).
        #    When single_coin_hard_stop_short_only=True (full-market momentum profiles), protect short legs
        #    against unbounded squeeze risk without shaking out bounded long legs on intraday dips.
        stop_orders_by_sym: Dict[str, OrderIntent] = {}
        missing_stop_bbo_syms: List[str] = []
        pending_stop_set = set(state.pending_coin_stops)
        for sym, pos in state.positions.items():
            if abs(pos.qty) <= 1e-12 or pos.stopped_today:
                continue
            is_latched_stop = sym in pending_stop_set
            if pos.qty > 0.0 and not is_latched_stop:
                # Sleeve B breakout positions use Step 2b (-10% SL / -20% peak trail / 168h TTL)
                # so multi-day breakout runners are never prematurely cut by a Sleeve A stop.
                if sym in state.breakout_positions or sym in state.pending_breakout_entries:
                    continue
                if (
                    self.limits.single_coin_hard_stop_short_only
                    and self.limits.long_single_coin_intraday_hard_stop_pct is None
                ):
                    continue
            valid = _valid_bbo(sym)
            if valid is None:
                if is_latched_stop:
                    missing_stop_bbo_syms.append(sym)
                continue
            bid, ask = valid
            mid = 0.5 * (bid + ask)
            if pos.qty > 0.0 and self.limits.long_single_coin_intraday_hard_stop_pct is not None:
                eff_stop_pct = float(self.limits.long_single_coin_intraday_hard_stop_pct)
            else:
                eff_stop_pct = float(self.limits.single_coin_intraday_hard_stop_pct)
            adv = 0.0
            if pos.day_ref_price > 0.0:
                adv = (
                    (pos.day_ref_price - mid) / pos.day_ref_price
                    if pos.qty > 0.0
                    else (mid - pos.day_ref_price) / pos.day_ref_price
                )
            if is_latched_stop or (pos.day_ref_price > 0.0 and adv >= eff_stop_pct):
                side = "Sell" if pos.qty > 0.0 else "Buy"
                reason_tag = (
                    f"single_coin_hard_stop_{adv*100:.1f}pct"
                    if adv >= eff_stop_pct
                    else "single_coin_hard_stop_latched_residual"
                )
                stop_orders_by_sym[sym] = OrderIntent(
                    symbol=sym,
                    bybit_symbol=pos.bybit_symbol,
                    side=side,
                    delta_qty=abs(pos.qty),
                    notional_usd=abs(pos.qty) * mid,
                    ref_price=mid,
                    bid_price=bid,
                    ask_price=ask,
                    reduce_only=True,
                    reason=reason_tag,
                )

        # 2b) Evaluate Sleeve B 4h Breakout Overlay exits (-10% hard SL, -20% trailing stop, 168h TTL)
        if is_dual_sleeve_breakout_profile(self.profile) and state.breakout_positions:
            bo_params = dual_sleeve_breakout_params(self.profile)
            eff_now_ms = (
                now_ms
                if now_ms is not None
                else int(datetime.datetime.now(tz=datetime.timezone.utc).timestamp() * 1000)
            )
            for sym, bp in state.breakout_positions.items():
                pos = state.positions.get(sym)
                if pos is None or pos.qty <= 1e-12 or sym in stop_orders_by_sym:
                    continue
                bars_1h = (
                    closed_1h_bars_by_sym.get(sym, ())
                    if closed_1h_bars_by_sym is not None
                    else ()
                )
                valid = _valid_bbo(sym)
                mid_opt: Optional[float] = 0.5 * (valid[0] + valid[1]) if valid is not None else None
                new_peak, new_bar_peak, exit_reason = _evaluate_breakout_position_exit_detailed(
                    bp, bars_1h, mid_opt, eff_now_ms, bo_params
                )
                bp.peak_price = new_peak
                bp.bar_peak_price = new_bar_peak
                if bars_1h:
                    max_bar_ts = max(
                        (
                            ts
                            for ts, h, l in bars_1h
                            if math.isfinite(h) and math.isfinite(l) and h > 0.0 and l > 0.0
                        ),
                        default=bp.last_evaluated_1h_bar_ms,
                    )
                    if max_bar_ts > bp.last_evaluated_1h_bar_ms:
                        bp.last_evaluated_1h_bar_ms = max_bar_ts
                if exit_reason is not None:
                    bp.pending_exit_reason = exit_reason
                    if valid is None:
                        if sym not in missing_stop_bbo_syms:
                            missing_stop_bbo_syms.append(sym)
                        continue
                    bid, ask = valid
                    mid = 0.5 * (bid + ask)
                    stop_orders_by_sym[sym] = OrderIntent(
                        symbol=sym,
                        bybit_symbol=pos.bybit_symbol,
                        side="Sell",
                        delta_qty=abs(pos.qty),
                        notional_usd=abs(pos.qty) * mid,
                        ref_price=mid,
                        bid_price=bid,
                        ask_price=ask,
                        reduce_only=True,
                        reason=f"breakout_exit_{exit_reason}",
                    )

        # 3) Emergency Halve Breaker (-5% intraday DD, or active partial-halve retry):
        #    merge full-close single-coin stops (priority) with remaining 50% halve targets!
        if (not state.halved_today) and (
            bool(state.halve_target_abs_qty)
            or dd_pct >= self.limits.portfolio_intraday_emergency_halve_dd_pct
        ):
            merged_orders: List[OrderIntent] = []
            trig: List[str] = []
            missing_halve_bbo_syms: List[str] = list(missing_stop_bbo_syms)
            missing_stop_set = set(missing_stop_bbo_syms)
            has_persisted_targets = bool(state.halve_target_abs_qty)
            for sym, pos in state.positions.items():
                cur_abs = abs(pos.qty)
                if cur_abs <= 1e-12:
                    continue
                if sym in stop_orders_by_sym:
                    # 100% hard stop strictly dominates 50% halve for this symbol.
                    merged_orders.append(stop_orders_by_sym[sym])
                    trig.append(sym)
                    continue
                if sym in missing_stop_set:
                    # Latched 100% stop already recorded as missing BBO.
                    continue
                target_abs = (
                    state.halve_target_abs_qty.get(sym, cur_abs)
                    if has_persisted_targets
                    else cur_abs * 0.5
                )
                dq = cur_abs - target_abs
                if dq <= 1e-12:
                    continue
                valid = _valid_bbo(sym)
                if valid is None:
                    missing_halve_bbo_syms.append(sym)
                    continue
                bid, ask = valid
                mid = 0.5 * (bid + ask)
                side = "Sell" if pos.qty > 0.0 else "Buy"
                merged_orders.append(
                    OrderIntent(
                        symbol=sym,
                        bybit_symbol=pos.bybit_symbol,
                        side=side,
                        delta_qty=dq,
                        notional_usd=dq * mid,
                        ref_price=mid,
                        bid_price=bid,
                        ask_price=ask,
                        reduce_only=True,
                        reason="portfolio_emergency_halve_5pct",
                    )
                )
                trig.append(sym)
            if merged_orders or missing_halve_bbo_syms:
                return IntradayRiskDecision(
                    equity_usd=cur_eq,
                    intraday_dd_pct=dd_pct,
                    action="emergency_halve",
                    reduce_only_intents=tuple(merged_orders),
                    triggered_symbols=tuple(trig),
                    latch_pause=False,
                    pause_reason=None,
                    missing_bbo_symbols=tuple(missing_halve_bbo_syms),
                )

        if stop_orders_by_sym or missing_stop_bbo_syms:
            stop_syms = list(stop_orders_by_sym.keys())
            return IntradayRiskDecision(
                equity_usd=cur_eq,
                intraday_dd_pct=dd_pct,
                action="single_coin_stop",
                reduce_only_intents=tuple(stop_orders_by_sym[s] for s in stop_syms),
                triggered_symbols=tuple(stop_syms),
                latch_pause=False,
                pause_reason=None,
                missing_bbo_symbols=tuple(missing_stop_bbo_syms),
            )

        return IntradayRiskDecision(
            equity_usd=cur_eq,
            intraday_dd_pct=dd_pct,
            action="ok",
            reduce_only_intents=(),
            triggered_symbols=(),
            latch_pause=False,
            pause_reason=None,
            missing_bbo_symbols=(),
        )
