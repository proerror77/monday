"""Offline signed LiveSmallEnvelope tooling and read-only Bybit sub-account preflight for Engine 3A."""

from __future__ import annotations

import argparse
import datetime
import hashlib
import hmac
import json
import math
import os
import stat
import sys
import tempfile
from dataclasses import asdict
from typing import Mapping, Optional, Tuple

from .bybit_exec import BybitV5LiveSmallBroker
from .risk import (
    ExecutionMode,
    LiveSmallEnvelope,
    RiskGuard,
    RiskRejectionError,
    RuntimeState,
)
from .spec import (
    SPEC_VERSION,
    StrategyProfile,
    is_pure_crypto_symbol,
    risk_limits_for_profile,
    spec_sha256,
)

MIN_HMAC_KEY_LEN = 32
MAX_LIVE_SMALL_NAV_USD = 25000.0
MAX_MICRO_100_NAV_USD = 2000.0
MAX_ENVELOPE_TTL_DAYS = 30.0


def nav_bounds_for_profile(profile: StrategyProfile) -> tuple[float, float]:
    """Return canonical (min_clean_nav_usd, max_nav_usd) bounds for the given profile."""
    limits = risk_limits_for_profile(profile)
    if profile == StrategyProfile.DEMON_OI_BREAKOUT_MICRO_100:
        return (limits.recommended_min_nav_usd, MAX_MICRO_100_NAV_USD)
    return (limits.recommended_min_nav_usd, MAX_LIVE_SMALL_NAV_USD)


def load_hmac_key(hmac_key_file: Optional[str] = None) -> str:
    """Load HMAC signing/verification secret from a strict-permission file or environment variable."""
    if hmac_key_file:
        try:
            if os.path.islink(hmac_key_file):
                raise RiskRejectionError(f"hmac key file must not be a symlink: {hmac_key_file}")
            st = os.stat(hmac_key_file)
            if not stat.S_ISREG(st.st_mode):
                raise RiskRejectionError(f"hmac key path must be a regular file: {hmac_key_file}")
            if (st.st_mode & 0o077) != 0:
                raise RiskRejectionError(
                    f"hmac key file permissions too open ({oct(st.st_mode & 0o777)}); require 0400 or 0600"
                )
            with open(hmac_key_file, "r", encoding="utf-8") as f:
                key = f.read().strip()
        except OSError as exc:
            raise RiskRejectionError(f"failed to read hmac key file {hmac_key_file}: {exc}") from exc
    else:
        key = os.environ.get("MONDAY_ENVELOPE_HMAC_KEY", "").strip()

    if len(key) < MIN_HMAC_KEY_LEN or any(ch.isspace() for ch in key):
        raise RiskRejectionError(
            f"HMAC key must be at least {MIN_HMAC_KEY_LEN} non-whitespace characters"
        )
    return key


def sign_live_small_envelope(
    *,
    profile: StrategyProfile,
    account_id: str,
    max_nav_usd: float,
    max_order_usd: float,
    ttl_days: float = 14.0,
    max_gross_leverage: Optional[float] = None,
    max_single_coin_weight: Optional[float] = None,
    max_slippage_bps: Optional[float] = None,
    envelope_id: Optional[str] = None,
    hmac_secret: Optional[str] = None,
    hmac_key_file: Optional[str] = None,
    now_utc: Optional[datetime.datetime] = None,
) -> LiveSmallEnvelope:
    """Build and HMAC-SHA256 sign a bounded LiveSmallEnvelope (fail-closed on out-of-range caps)."""
    now = now_utc or datetime.datetime.now(tz=datetime.timezone.utc)
    if now.tzinfo is None:
        now = now.replace(tzinfo=datetime.timezone.utc)
    now = now.astimezone(datetime.timezone.utc)

    limits = risk_limits_for_profile(profile)
    min_nav, max_nav = nav_bounds_for_profile(profile)
    eff_max_gross = limits.max_gross_leverage if max_gross_leverage is None else float(max_gross_leverage)
    eff_max_coin = limits.max_single_coin_weight if max_single_coin_weight is None else float(max_single_coin_weight)
    eff_max_slip = limits.max_slippage_bps if max_slippage_bps is None else float(max_slippage_bps)

    acct = account_id.strip()
    if not acct or acct != account_id or any(ord(ch) < 33 for ch in acct):
        raise RiskRejectionError("account_id must be non-empty without whitespace or control characters")
    if not (math.isfinite(ttl_days) and 0.0 < ttl_days <= MAX_ENVELOPE_TTL_DAYS):
        raise RiskRejectionError(f"ttl_days must be in (0, {MAX_ENVELOPE_TTL_DAYS}]: {ttl_days}")
    if not (math.isfinite(max_nav_usd) and min_nav <= max_nav_usd <= max_nav):
        raise RiskRejectionError(
            f"max_nav_usd for {profile.value} must be within [${min_nav:.0f}, ${max_nav:.0f}]: {max_nav_usd}"
        )
    if not (math.isfinite(eff_max_gross) and 0.0 < eff_max_gross <= limits.max_gross_leverage):
        raise RiskRejectionError(
            f"max_gross_leverage out of bounds (0, {limits.max_gross_leverage}]: {eff_max_gross}"
        )
    if not (math.isfinite(eff_max_coin) and 0.0 < eff_max_coin <= limits.max_single_coin_weight):
        raise RiskRejectionError(
            f"max_single_coin_weight out of bounds (0, {limits.max_single_coin_weight}]: {eff_max_coin}"
        )
    max_allowed_order = max_nav_usd * eff_max_coin
    if not (math.isfinite(max_order_usd) and 5.0 <= max_order_usd <= max_allowed_order + 1e-6):
        raise RiskRejectionError(
            f"max_order_usd must be in [$5, ${max_allowed_order:.2f}] (max_nav * max_single_coin_weight): {max_order_usd}"
        )
    if not (math.isfinite(eff_max_slip) and 1.0 <= eff_max_slip <= limits.max_slippage_bps):
        raise RiskRejectionError(
            f"max_slippage_bps out of bounds [1, {limits.max_slippage_bps}]: {eff_max_slip}"
        )

    key = hmac_secret.strip() if hmac_secret is not None else load_hmac_key(hmac_key_file)
    if len(key) < MIN_HMAC_KEY_LEN or any(ch.isspace() for ch in key):
        raise RiskRejectionError(
            f"HMAC key must be at least {MIN_HMAC_KEY_LEN} non-whitespace characters"
        )

    env_id = (
        envelope_id.strip()
        if envelope_id is not None and envelope_id.strip()
        else f"env-{profile.value}-{now.strftime('%Y%m%dT%H%M%SZ')}"
    )
    expires_iso = (now + datetime.timedelta(days=ttl_days)).replace(microsecond=0).isoformat()

    unsigned = LiveSmallEnvelope(
        envelope_id=env_id,
        mode=ExecutionMode.LIVE_SMALL.value,
        venue="bybit",
        account_id=acct,
        profile=profile.value,
        spec_version=SPEC_VERSION,
        spec_sha256=spec_sha256(profile),
        expires_at_utc=expires_iso,
        max_nav_usd=float(max_nav_usd),
        max_gross_leverage=eff_max_gross,
        max_single_coin_weight=eff_max_coin,
        max_order_usd=float(max_order_usd),
        max_slippage_bps=eff_max_slip,
        hmac_sha256=None,
    )
    sig = hmac.new(key.encode("utf-8"), unsigned.canonical_payload_bytes(), hashlib.sha256).hexdigest()
    payload = asdict(unsigned)
    payload["hmac_sha256"] = sig
    return LiveSmallEnvelope(**payload)


def write_envelope_file(path: str, env: LiveSmallEnvelope) -> None:
    """Write signed LiveSmallEnvelope atomically with mode 0640."""
    parent = os.path.dirname(os.path.abspath(path))
    os.makedirs(parent, exist_ok=True)
    fd, tmp_path = tempfile.mkstemp(prefix=".tmp_env_", suffix=".json", dir=parent)
    try:
        os.chmod(tmp_path, 0o640)
        with os.fdopen(fd, "w", encoding="utf-8") as f:
            json.dump(asdict(env), f, indent=2, sort_keys=True)
            f.write("\n")
            f.flush()
            os.fsync(f.fileno())
        os.replace(tmp_path, path)
    except Exception:
        if os.path.exists(tmp_path):
            os.unlink(tmp_path)
        raise


def verify_live_small_envelope(
    envelope_path: str,
    *,
    nav_usd: Optional[float] = None,
    expected_account_id: Optional[str] = None,
    expected_profile: Optional[StrategyProfile] = None,
    hmac_secret: Optional[str] = None,
    hmac_key_file: Optional[str] = None,
    now_utc: Optional[datetime.datetime] = None,
) -> dict:
    """Verify a signed LiveSmallEnvelope offline and return a clean audit receipt."""
    now = now_utc or datetime.datetime.now(tz=datetime.timezone.utc)
    if now.tzinfo is None:
        now = now.replace(tzinfo=datetime.timezone.utc)
    now = now.astimezone(datetime.timezone.utc)

    try:
        env = LiveSmallEnvelope.from_file(envelope_path)
    except (OSError, ValueError, TypeError) as exc:
        raise RiskRejectionError(f"failed to load envelope {envelope_path}: {exc}") from exc

    try:
        profile = StrategyProfile(env.profile)
    except ValueError as exc:
        raise RiskRejectionError(f"unsupported envelope profile: {env.profile}") from exc

    if expected_profile is not None and profile != expected_profile:
        raise RiskRejectionError(
            f"envelope profile {profile.value} != expected profile {expected_profile.value}"
        )

    min_nav, max_nav = nav_bounds_for_profile(profile)
    if not (math.isfinite(env.max_nav_usd) and min_nav <= env.max_nav_usd <= max_nav):
        raise RiskRejectionError(
            f"envelope max_nav_usd ${env.max_nav_usd:.2f} outside bounds [${min_nav:.0f}, ${max_nav:.0f}]"
        )
    max_allowed_order = env.max_nav_usd * env.max_single_coin_weight
    if env.max_order_usd > max_allowed_order + 1e-6 or env.max_order_usd < 5.0:
        raise RiskRejectionError(
            f"envelope max_order_usd ${env.max_order_usd:.2f} outside [$5, ${max_allowed_order:.2f}]"
        )

    key = hmac_secret.strip() if hmac_secret is not None else load_hmac_key(hmac_key_file)
    guard = RiskGuard(
        mode=ExecutionMode.LIVE_SMALL,
        profile=profile,
        limits=risk_limits_for_profile(profile),
        envelope=env,
        confirm_live_small=True,
        hmac_secret=key,
    )
    check_nav = env.max_nav_usd if nav_usd is None else float(nav_usd)
    guard.validate_activation(
        now_utc=now,
        nav_usd=check_nav,
        authenticated_account_id=expected_account_id,
    )
    return {
        "event": "envelope_verified",
        "verified_at_utc": now.isoformat(),
        "envelope_id": env.envelope_id,
        "account_id": env.account_id,
        "profile": env.profile,
        "spec_version": env.spec_version,
        "spec_sha256": env.spec_sha256,
        "expires_at_utc": env.expires_at_utc,
        "max_nav_usd": env.max_nav_usd,
        "max_order_usd": env.max_order_usd,
        "max_gross_leverage": env.max_gross_leverage,
        "max_single_coin_weight": env.max_single_coin_weight,
        "max_slippage_bps": env.max_slippage_bps,
    }


def _is_tracked_reduce_only_exit_order(
    order: object,
    live_pos: Mapping[str, Tuple[float, float, float]],
    loaded_state: Optional[RuntimeState],
) -> bool:
    """Return True iff order is strictly a reduce-only Sell exit on an already-tracked open long."""
    if not isinstance(order, Mapping):
        return False
    if order.get("reduceOnly") is not True:
        return False
    if str(order.get("side") or "").strip() != "Sell":
        return False
    sym = str(order.get("symbol") or "").strip()
    return bool(
        sym
        and sym in live_pos
        and loaded_state is not None
        and sym in loaded_state.positions
    )


def preflight_live_small_account(
    envelope_path: str,
    *,
    state_dir: Optional[str] = None,
    expected_profile: Optional[StrategyProfile] = None,
    min_equity_usd: Optional[float] = None,
    allow_existing_positions: bool = False,
    hmac_secret: Optional[str] = None,
    hmac_key_file: Optional[str] = None,
    now_utc: Optional[datetime.datetime] = None,
    live_broker: Optional[BybitV5LiveSmallBroker] = None,
) -> dict:
    """Strictly read-only Bybit V5 sub-account preflight (ZERO orders, ZERO mutations)."""
    now = now_utc or datetime.datetime.now(tz=datetime.timezone.utc)
    if now.tzinfo is None:
        now = now.replace(tzinfo=datetime.timezone.utc)
    now = now.astimezone(datetime.timezone.utc)

    meta = verify_live_small_envelope(
        envelope_path,
        expected_profile=expected_profile,
        hmac_secret=hmac_secret,
        hmac_key_file=hmac_key_file,
        now_utc=now,
    )
    env = LiveSmallEnvelope.from_file(envelope_path)
    profile = StrategyProfile(env.profile)
    key = hmac_secret.strip() if hmac_secret is not None else load_hmac_key(hmac_key_file)

    loaded_state: Optional[RuntimeState] = None
    pending_exits: list[str] = []
    if state_dir is not None:
        state_path = os.path.join(state_dir, "state.json")
        if os.path.exists(state_path):
            try:
                with open(state_path, "r", encoding="utf-8") as f:
                    loaded_state = RuntimeState.from_dict(json.load(f))
            except (OSError, ValueError, TypeError, KeyError) as exc:
                raise RiskRejectionError(f"corrupt or unreadable state.json at {state_path}: {exc}") from exc
            if loaded_state.mode != ExecutionMode.LIVE_SMALL.value:
                raise RiskRejectionError(f"state.json mode mismatch: {loaded_state.mode} != live_small")
            if loaded_state.profile != profile.value:
                raise RiskRejectionError(f"state.json profile mismatch: {loaded_state.profile} != {profile.value}")
            if loaded_state.paused:
                raise RiskRejectionError(f"state.json is paused ({loaded_state.pause_reason}); cannot activate")
            pending_exits = sorted(
                s for s, p in loaded_state.positions.items() if p.pending_exit_reason is not None
            )
            if pending_exits and not allow_existing_positions:
                raise RiskRejectionError(
                    f"state.json has pending exits {pending_exits}; pass --allow-existing-positions to resume exit monitoring"
                )

    profile_min_nav, _ = nav_bounds_for_profile(profile)
    eff_min_equity = profile_min_nav if min_equity_usd is None else float(min_equity_usd)
    if not (math.isfinite(eff_min_equity) and profile_min_nav <= eff_min_equity <= env.max_nav_usd):
        raise RiskRejectionError(
            f"invalid min_equity_usd ({eff_min_equity}); must be in [{profile_min_nav:.2f}, {env.max_nav_usd:.2f}]"
        )

    guard = RiskGuard(
        mode=ExecutionMode.LIVE_SMALL,
        profile=profile,
        limits=risk_limits_for_profile(profile),
        envelope=env,
        confirm_live_small=True,
        hmac_secret=key,
    )
    broker = live_broker if live_broker is not None else BybitV5LiveSmallBroker(guard)

    acct_id = broker.verify_account_identity(now, env.max_nav_usd, allow_nav_above_cap_for_reduce_only=True)
    broker.verify_one_way_mode("BTCUSDT")
    live_eq, live_pos = broker.fetch_equity_and_positions()
    non_crypto = sorted(s for s in live_pos if not is_pure_crypto_symbol(s))
    if non_crypto:
        raise RiskRejectionError(f"unsupported non-crypto open position(s): {non_crypto}")
    shorts = sorted(s for s, (sq, _, _) in live_pos.items() if sq <= 0.0)
    if shorts:
        raise RiskRejectionError(f"unsupported short open position(s) on long-only account: {shorts}")
    open_orders = broker.fetch_open_orders()

    if not (math.isfinite(live_eq) and live_eq >= eff_min_equity):
        raise RiskRejectionError(
            f"live Bybit UTA equity ${live_eq:.2f} below minimum ${eff_min_equity:.2f} for {profile.value}"
        )
    guard.validate_activation(now, live_eq, authenticated_account_id=acct_id)

    if not allow_existing_positions:
        if live_pos:
            raise RiskRejectionError(
                f"sub-account must start flat (found {len(live_pos)} open positions: {sorted(live_pos.keys())})"
            )
        if open_orders:
            raise RiskRejectionError(
                f"sub-account must start with 0 open orders (found {len(open_orders)} resting orders)"
            )
    elif live_pos:
        if loaded_state is None:
            raise RiskRejectionError(
                f"cannot resume with open exchange position(s) {sorted(live_pos.keys())} without an existing state.json; "
                "restore or reconcile state.json first"
            )
        untracked = sorted(s for s in live_pos if s not in loaded_state.positions)
        if untracked:
            raise RiskRejectionError(
                f"cannot resume with untracked open exchange position(s) {untracked} absent from state.json"
            )

    if allow_existing_positions and open_orders:
        disallowed_orders = [
            f"{o.get('symbol', '?')}:{o.get('side', '?')}:reduceOnly={o.get('reduceOnly')}:{o.get('orderId', '?')}"
            if isinstance(o, Mapping)
            else repr(o)
            for o in open_orders
            if not _is_tracked_reduce_only_exit_order(o, live_pos, loaded_state)
        ]
        if disallowed_orders:
            raise RiskRejectionError(
                "cannot activate with unmanaged or non-reduce-only open order(s) "
                f"(only reduceOnly=true Sell orders on tracked open longs may remain): {disallowed_orders}"
            )

    return {
        "event": "live_small_preflight_ok",
        "timestamp_utc": now.isoformat(),
        "envelope_id": meta["envelope_id"],
        "account_id": acct_id,
        "profile": profile.value,
        "spec_sha256": env.spec_sha256,
        "expires_at_utc": env.expires_at_utc,
        "live_equity_usd": round(live_eq, 4),
        "max_nav_usd": env.max_nav_usd,
        "max_order_usd": env.max_order_usd,
        "open_positions_count": len(live_pos),
        "open_orders_count": len(open_orders),
        "pending_exits_count": len(pending_exits),
        "one_way_mode_verified": True,
        "live_orders_submitted": 0,
    }


def _build_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(description="Monday Engine 3A demon_oi_breakout offline envelope & preflight CLI")
    sub = p.add_subparsers(dest="command", required=True)

    p_sign = sub.add_parser("sign", help="Sign a bounded LiveSmallEnvelope offline")
    p_sign.add_argument("--profile", choices=[pr.value for pr in StrategyProfile], default=StrategyProfile.DEMON_OI_BREAKOUT_V1.value)
    p_sign.add_argument("--account-id", required=True, help="Exact Bybit UTA sub-account userID")
    p_sign.add_argument("--max-nav-usd", type=float, required=True)
    p_sign.add_argument("--max-order-usd", type=float, required=True)
    p_sign.add_argument("--ttl-days", type=float, default=14.0)
    p_sign.add_argument("--max-gross-leverage", type=float, default=None)
    p_sign.add_argument("--max-single-coin-weight", type=float, default=None)
    p_sign.add_argument("--max-slippage-bps", type=float, default=None)
    p_sign.add_argument("--envelope-id", default=None)
    p_sign.add_argument("--hmac-key-file", default=None)
    p_sign.add_argument("--output", required=True)

    p_ver = sub.add_parser("verify", help="Verify an existing signed LiveSmallEnvelope")
    p_ver.add_argument("--envelope", required=True)
    p_ver.add_argument("--nav-usd", type=float, default=None)
    p_ver.add_argument("--expected-account-id", default=None)
    p_ver.add_argument("--expected-profile", choices=[pr.value for pr in StrategyProfile], default=None)
    p_ver.add_argument("--hmac-key-file", default=None)

    p_pre = sub.add_parser("preflight-account", help="Strictly read-only Bybit sub-account preflight")
    p_pre.add_argument("--envelope", required=True)
    p_pre.add_argument("--state-dir", default=None)
    p_pre.add_argument("--expected-profile", choices=[pr.value for pr in StrategyProfile], default=None)
    p_pre.add_argument("--min-equity-usd", type=float, default=None)
    p_pre.add_argument("--allow-existing-positions", action="store_true")
    p_pre.add_argument("--hmac-key-file", default=None)
    return p


def main(argv: Optional[list[str]] = None) -> int:
    args = _build_parser().parse_args(argv)
    try:
        if args.command == "sign":
            env = sign_live_small_envelope(
                profile=StrategyProfile(args.profile),
                account_id=args.account_id,
                max_nav_usd=args.max_nav_usd,
                max_order_usd=args.max_order_usd,
                ttl_days=args.ttl_days,
                max_gross_leverage=args.max_gross_leverage,
                max_single_coin_weight=args.max_single_coin_weight,
                max_slippage_bps=args.max_slippage_bps,
                envelope_id=args.envelope_id,
                hmac_key_file=args.hmac_key_file,
            )
            write_envelope_file(args.output, env)
            print(
                json.dumps(
                    {
                        "event": "envelope_signed",
                        "output": args.output,
                        "envelope_id": env.envelope_id,
                        "account_id": env.account_id,
                        "profile": env.profile,
                        "spec_sha256": env.spec_sha256,
                        "expires_at_utc": env.expires_at_utc,
                        "max_nav_usd": env.max_nav_usd,
                        "max_order_usd": env.max_order_usd,
                    },
                    indent=2,
                    sort_keys=True,
                )
            )
            return 0
        if args.command == "verify":
            res = verify_live_small_envelope(
                args.envelope,
                nav_usd=args.nav_usd,
                expected_account_id=args.expected_account_id,
                expected_profile=StrategyProfile(args.expected_profile) if args.expected_profile else None,
                hmac_key_file=args.hmac_key_file,
            )
            print(json.dumps(res, indent=2, sort_keys=True))
            return 0
        res = preflight_live_small_account(
            args.envelope,
            state_dir=args.state_dir,
            expected_profile=StrategyProfile(args.expected_profile) if args.expected_profile else None,
            min_equity_usd=args.min_equity_usd,
            allow_existing_positions=args.allow_existing_positions,
            hmac_key_file=args.hmac_key_file,
        )
        print(json.dumps(res, indent=2, sort_keys=True))
        return 0
    except RiskRejectionError as exc:
        print(json.dumps({"event": "rejected_fail_closed", "error": str(exc)}, indent=2), file=sys.stderr)
        return 2


if __name__ == "__main__":
    raise SystemExit(main())
