"""Fail-closed RiskGuard, signed LiveSmallEnvelope, and exit evaluation for Engine 3A."""

from __future__ import annotations

import datetime
import hashlib
import hmac
import json
import math
import os
from dataclasses import asdict, dataclass, field
from enum import Enum
from typing import Dict, Mapping, Optional, Sequence, Tuple

from .spec import (
    SPEC_VERSION,
    DemonBreakoutParams,
    RiskLimits,
    StrategyProfile,
    params_for_profile,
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
    hmac_sha256: Optional[str] = None

    @classmethod
    def from_file(cls, path: str) -> "LiveSmallEnvelope":
        with open(path, "r", encoding="utf-8") as f:
            raw = json.load(f)
        return cls(**raw)

    def canonical_payload_bytes(self) -> bytes:
        d = asdict(self)
        d.pop("hmac_sha256", None)
        return json.dumps(d, sort_keys=True, separators=(",", ":")).encode("utf-8")


@dataclass
class OpenPosition:
    symbol: str
    bybit_symbol: str
    qty: float  # strictly > 0 (Long-only breakout engine)
    entry_price: float
    peak_price: float
    sl_price: float
    last_mark_price: float
    opened_at_ms: int
    deadline_ms: int
    last_peak_check_ms: int
    last_funding_settled_ms: int
    entry_oi_chg_7d: float = 0.0
    entry_prem_24h_bps: float = 0.0
    entry_fee_usd: float = 0.0
    cumulative_funding_usd: float = 0.0
    pending_exit_reason: Optional[str] = None


@dataclass
class RuntimeState:
    """Durable Engine 3A state persisted atomically across 4h scans and 15m monitors."""

    mode: str = ExecutionMode.SHADOW.value
    profile: str = StrategyProfile.DEMON_OI_BREAKOUT_V1.value
    equity_usd: float = 5000.0
    peak_equity_usd: float = 5000.0
    live_initialized: bool = False
    day_utc: Optional[str] = None
    day_start_equity_usd: float = 5000.0
    day_new_entry_halted: bool = False
    day_halt_reason: Optional[str] = None
    paused: bool = False
    pause_reason: Optional[str] = None
    last_scan_bar_ms: Optional[int] = None
    total_trades: int = 0
    win_trades: int = 0
    sl_hits: int = 0
    trail_hits: int = 0
    ttl_hits: int = 0
    cumulative_realized_pnl_usd: float = 0.0
    cumulative_funding_usd: float = 0.0
    cumulative_fees_usd: float = 0.0
    symbol_cooldown_until_ms: Dict[str, int] = field(default_factory=dict)
    positions: Dict[str, OpenPosition] = field(default_factory=dict)

    def to_dict(self) -> dict:
        return asdict(self)

    @classmethod
    def from_dict(cls, raw: Mapping[str, object]) -> "RuntimeState":
        pos_raw = raw.get("positions", {})
        positions: Dict[str, OpenPosition] = {}
        if isinstance(pos_raw, Mapping):
            for k, v in pos_raw.items():
                if isinstance(v, Mapping):
                    positions[str(k)] = OpenPosition(**v)  # type: ignore[arg-type]
        return cls(
            mode=str(raw.get("mode", ExecutionMode.SHADOW.value)),
            profile=str(raw.get("profile", StrategyProfile.DEMON_OI_BREAKOUT_V1.value)),
            equity_usd=float(raw.get("equity_usd", 5000.0)),  # type: ignore[arg-type]
            peak_equity_usd=float(raw.get("peak_equity_usd", 5000.0)),  # type: ignore[arg-type]
            live_initialized=bool(raw.get("live_initialized", False)),
            day_utc=str(raw["day_utc"]) if raw.get("day_utc") is not None else None,
            day_start_equity_usd=float(raw.get("day_start_equity_usd", 5000.0)),  # type: ignore[arg-type]
            day_new_entry_halted=bool(raw.get("day_new_entry_halted", False)),
            day_halt_reason=(
                str(raw["day_halt_reason"]) if raw.get("day_halt_reason") is not None else None
            ),
            paused=bool(raw.get("paused", False)),
            pause_reason=(
                str(raw["pause_reason"]) if raw.get("pause_reason") is not None else None
            ),
            last_scan_bar_ms=(
                int(raw["last_scan_bar_ms"])  # type: ignore[arg-type]
                if raw.get("last_scan_bar_ms") is not None
                else None
            ),
            total_trades=int(raw.get("total_trades", 0)),  # type: ignore[arg-type]
            win_trades=int(raw.get("win_trades", 0)),  # type: ignore[arg-type]
            sl_hits=int(raw.get("sl_hits", 0)),  # type: ignore[arg-type]
            trail_hits=int(raw.get("trail_hits", 0)),  # type: ignore[arg-type]
            ttl_hits=int(raw.get("ttl_hits", 0)),  # type: ignore[arg-type]
            cumulative_realized_pnl_usd=float(raw.get("cumulative_realized_pnl_usd", 0.0)),  # type: ignore[arg-type]
            cumulative_funding_usd=float(raw.get("cumulative_funding_usd", 0.0)),  # type: ignore[arg-type]
            cumulative_fees_usd=float(raw.get("cumulative_fees_usd", 0.0)),  # type: ignore[arg-type]
            symbol_cooldown_until_ms={
                str(k): int(v)
                for k, v in dict(raw.get("symbol_cooldown_until_ms", {})).items()  # type: ignore[arg-type]
            },
            positions=positions,
        )


@dataclass(frozen=True)
class EntryOrderIntent:
    symbol: str
    bybit_symbol: str
    qty: float
    notional_usd: float
    bid_price: float
    ask_price: float
    ref_price: float
    sl_price: float
    oi_chg_7d_coin: float
    prem_24h_bps: float


@dataclass(frozen=True)
class ExitTrigger:
    symbol: str
    reason: str  # "hard_sl_10pct", "trailing_stop_20pct", "max_hold_168h", "emergency_dd_pause"
    trigger_price: float
    updated_peak_price: float


def _parse_iso_utc(ts: str) -> datetime.datetime:
    if ts.endswith("Z"):
        ts = ts[:-1] + "+00:00"
    dt = datetime.datetime.fromisoformat(ts)
    if dt.tzinfo is None:
        dt = dt.replace(tzinfo=datetime.timezone.utc)
    return dt.astimezone(datetime.timezone.utc)


def evaluate_position_exit(
    pos: OpenPosition,
    bars_1h: Sequence[Tuple[int, float, float]],
    live_mid: float,
    now_ms: int,
    params: DemonBreakoutParams,
) -> Tuple[float, Optional[ExitTrigger]]:
    """Evaluate hard SL (-10%), trailing stop (-20% from peak), and 168h max hold chronologically.

    Iterates closed 1h bars in ascending timestamp order so a future bar's peak NEVER retroactively
    stops an earlier bar's low. Any already-latched `pos.pending_exit_reason` continues retrying
    until confirmed flat.
    """
    peak = pos.peak_price
    if pos.pending_exit_reason is not None:
        return max(peak, live_mid), ExitTrigger(
            symbol=pos.symbol,
            reason=pos.pending_exit_reason,
            trigger_price=live_mid,
            updated_peak_price=max(peak, live_mid),
        )

    for _ts, h, l in sorted(bars_1h, key=lambda x: x[0]):
        if not (math.isfinite(h) and math.isfinite(l) and h > 0.0 and l > 0.0):
            continue
        # 1) Hard SL (-10% from entry) checked first on each bar
        if l <= pos.sl_price:
            return peak, ExitTrigger(
                symbol=pos.symbol,
                reason="hard_sl_10pct",
                trigger_price=min(live_mid, pos.sl_price),
                updated_peak_price=peak,
            )
        # 2) Update peak through this bar only, then check -20% trailing stop on this bar's low
        if h > peak:
            peak = h
        trail_px = peak * (1.0 - params.trailing_stop_pct)
        if l <= trail_px:
            return peak, ExitTrigger(
                symbol=pos.symbol,
                reason="trailing_stop_20pct",
                trigger_price=min(live_mid, trail_px),
                updated_peak_price=peak,
            )

    # 3) Evaluate live mid price after closed bars
    if live_mid <= pos.sl_price:
        return peak, ExitTrigger(
            symbol=pos.symbol,
            reason="hard_sl_10pct",
            trigger_price=min(live_mid, pos.sl_price),
            updated_peak_price=peak,
        )
    if live_mid > peak:
        peak = live_mid
    trail_px = peak * (1.0 - params.trailing_stop_pct)
    if live_mid <= trail_px:
        return peak, ExitTrigger(
            symbol=pos.symbol,
            reason="trailing_stop_20pct",
            trigger_price=min(live_mid, trail_px),
            updated_peak_price=peak,
        )

    # 4) Max hold time stop (168h)
    if now_ms >= pos.deadline_ms:
        return peak, ExitTrigger(
            symbol=pos.symbol,
            reason="max_hold_168h",
            trigger_price=live_mid,
            updated_peak_price=peak,
        )

    return peak, None


class RiskGuard:
    """Fail-closed risk & governance gatekeeper for Engine 3A Shadow and LiveSmall."""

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
        self.params = params_for_profile(profile)
        self.limits = limits if limits is not None else risk_limits_for_profile(profile)
        self.envelope = envelope
        self.confirm_live_small = confirm_live_small
        self._hmac_secret = hmac_secret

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
            max(nav_usd * self.limits.max_single_coin_weight * 1.5, 1e-6),
            self.limits.max_slippage_bps,
        )

    def validate_activation(
        self,
        now_utc: datetime.datetime,
        nav_usd: float,
        allow_nav_above_cap_for_reduce_only: bool = False,
        authenticated_account_id: Optional[str] = None,
    ) -> None:
        if not (math.isfinite(nav_usd) and nav_usd > 0.0):
            raise RiskRejectionError(f"invalid nav_usd: {nav_usd}")
        if self.mode == ExecutionMode.SHADOW:
            return

        if not self.confirm_live_small:
            raise RiskRejectionError("live_small requires confirm_live_small=True")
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
                    f"authenticated Bybit account '{auth_id}' != envelope account_id '{env.account_id}'"
                )
        if env.profile != self.profile.value:
            raise RiskRejectionError(f"envelope profile {env.profile} != {self.profile.value}")
        if env.spec_version != SPEC_VERSION:
            raise RiskRejectionError(f"envelope spec_version mismatch: {env.spec_version}")
        expected_sha = spec_sha256(self.profile)
        if env.spec_sha256 != expected_sha:
            raise RiskRejectionError(f"envelope spec_sha256 mismatch: {env.spec_sha256} != {expected_sha}")
        if now_utc >= _parse_iso_utc(env.expires_at_utc):
            raise RiskRejectionError(f"envelope expired at {env.expires_at_utc}")
        if (not allow_nav_above_cap_for_reduce_only) and nav_usd > env.max_nav_usd:
            raise RiskRejectionError(f"nav_usd {nav_usd:.2f} exceeds envelope max_nav_usd {env.max_nav_usd:.2f}")
        if env.max_gross_leverage > self.limits.max_gross_leverage or env.max_gross_leverage <= 0.0:
            raise RiskRejectionError(f"envelope max_gross_leverage out of bounds: {env.max_gross_leverage}")
        if env.max_single_coin_weight > self.limits.max_single_coin_weight or env.max_single_coin_weight <= 0.0:
            raise RiskRejectionError(f"envelope max_single_coin_weight out of bounds: {env.max_single_coin_weight}")
        if env.max_slippage_bps > self.limits.max_slippage_bps or env.max_slippage_bps <= 0.0:
            raise RiskRejectionError(f"envelope max_slippage_bps out of bounds: {env.max_slippage_bps}")
        if env.max_order_usd <= 0.0:
            raise RiskRejectionError(f"envelope max_order_usd must be positive: {env.max_order_usd}")

        key_material = (
            self._hmac_secret
            if self._hmac_secret is not None
            else os.environ.get("MONDAY_ENVELOPE_HMAC_KEY", "").strip()
        )
        if not key_material:
            raise RiskRejectionError("live_small requires MONDAY_ENVELOPE_HMAC_KEY")
        if not env.hmac_sha256:
            raise RiskRejectionError("envelope missing required hmac_sha256 signature")
        expected_sig = hmac.new(
            key_material.encode("utf-8"), env.canonical_payload_bytes(), hashlib.sha256
        ).hexdigest()
        if not hmac.compare_digest(env.hmac_sha256, expected_sig):
            raise RiskRejectionError("envelope hmac_sha256 verification failed")

    def validate_entry_orders(
        self,
        state: RuntimeState,
        entries: Sequence[EntryOrderIntent],
        data_age_sec: float,
        now_utc: datetime.datetime,
        authenticated_account_id: Optional[str] = None,
    ) -> None:
        if state.paused:
            raise RiskRejectionError(f"runtime paused ({state.pause_reason}); cannot open entries")
        if state.day_new_entry_halted:
            raise RiskRejectionError(f"daily entry halt active ({state.day_halt_reason})")
        self.validate_activation(now_utc, state.equity_usd, authenticated_account_id=authenticated_account_id)
        if not math.isfinite(data_age_sec) or data_age_sec < -5.0 or data_age_sec > self.limits.stale_data_max_age_sec:
            raise RiskRejectionError(
                f"stale market data: age={data_age_sec:.1f}s > {self.limits.stale_data_max_age_sec}s"
            )
        if len(state.positions) + len(entries) > self.params.max_slots:
            raise RiskRejectionError(
                f"slot cap exceeded: open={len(state.positions)} + new={len(entries)} > max_slots={self.params.max_slots}"
            )

        max_gross, max_coin_w, max_order_usd, max_slip_bps = self.effective_order_limits(state.equity_usd)
        slip_guard = 1.0 + max_slip_bps / 1e4
        cur_notional = sum(p.qty * p.last_mark_price for p in state.positions.values())
        add_notional = 0.0
        for ent in entries:
            if not (math.isfinite(ent.qty) and ent.qty > 0.0 and math.isfinite(ent.notional_usd) and ent.notional_usd > 0.0):
                raise RiskRejectionError(f"invalid entry qty/notional for {ent.symbol}")
            if not (ent.bid_price > 0.0 and ent.ask_price > ent.bid_price):
                raise RiskRejectionError(f"invalid BBO for {ent.symbol}")
            worst_entry_notional = ent.qty * ent.ask_price * slip_guard
            if worst_entry_notional > max_order_usd + 1e-6:
                raise RiskRejectionError(
                    f"entry worst-case limit notional breach for {ent.symbol}: ${worst_entry_notional:.2f} > max ${max_order_usd:.2f}"
                )
            coin_w = worst_entry_notional / state.equity_usd
            if coin_w > max_coin_w + 1e-6:
                raise RiskRejectionError(
                    f"single-coin weight breach for {ent.symbol}: {coin_w:.4f} > {max_coin_w:.4f}"
                )
            mid = 0.5 * (ent.bid_price + ent.ask_price)
            spread_bps = (ent.ask_price - ent.bid_price) / mid * 1e4
            if spread_bps > max_slip_bps:
                raise RiskRejectionError(
                    f"spread gate breach for {ent.symbol}: {spread_bps:.2f}bp > {max_slip_bps:.2f}bp"
                )
            add_notional += worst_entry_notional

        post_gross = (cur_notional + add_notional) / state.equity_usd
        if post_gross > max_gross + 1e-5:
            raise RiskRejectionError(f"post-entry gross leverage breach: {post_gross:.4f} > {max_gross:.4f}")
