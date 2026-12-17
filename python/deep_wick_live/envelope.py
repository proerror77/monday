"""Signed LiveSmallEnvelope governance contract and offline CLI for Deep Wick LiveSmall."""

from __future__ import annotations

import argparse
import datetime
import hashlib
import hmac
import json
import math
import os
import sys
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Dict, Mapping, Optional

from .spec import (
    SPEC_VERSION,
    DeepWickSpec,
    ExecutionMode,
    StrategyProfile,
    spec_for_profile,
    spec_sha256,
)


class EnvelopeError(ValueError):
    """Fail-closed error raised whenever an envelope fails contract or HMAC checks."""


def parse_iso_utc(ts: str) -> datetime.datetime:
    if not isinstance(ts, str) or not ts.strip():
        raise EnvelopeError("timestamp must be a non-empty ISO-8601 string")
    raw = ts.strip()
    if raw.endswith("Z"):
        raw = raw[:-1] + "+00:00"
    try:
        dt = datetime.datetime.fromisoformat(raw)
    except ValueError as exc:
        raise EnvelopeError(f"invalid ISO-8601 timestamp {ts!r}: {exc}") from exc
    if dt.tzinfo is None:
        raise EnvelopeError(f"timestamp must include timezone offset or Z: {ts!r}")
    return dt.astimezone(datetime.timezone.utc)


def _require_pos_finite(name: str, val: Any) -> float:
    if isinstance(val, bool):
        raise EnvelopeError(f"{name} must be numeric, not bool")
    try:
        f = float(val)
    except (TypeError, ValueError) as exc:
        raise EnvelopeError(f"{name} must be numeric: {val!r}") from exc
    if not (math.isfinite(f) and f > 0.0):
        raise EnvelopeError(f"{name} must be finite and > 0: {val!r}")
    return f


def _require_pos_int(name: str, val: Any) -> int:
    if isinstance(val, bool) or not isinstance(val, int) or val <= 0:
        raise EnvelopeError(f"{name} must be a positive integer: {val!r}")
    return val


@dataclass(frozen=True)
class LiveSmallEnvelope:
    envelope_id: str
    mode: str
    venue: str
    account_id: str
    profile: str
    spec_version: str
    spec_sha256: str
    issued_at_utc: str
    expires_at_utc: str
    max_nav_usd: float
    max_order_usd: float
    max_concurrent: int
    daily_new_entry_halt_usd: float
    max_slippage_bps: float
    hmac_sha256: str = ""

    def canonical_payload_bytes(self) -> bytes:
        payload = {
            "account_id": self.account_id,
            "daily_new_entry_halt_usd": round(self.daily_new_entry_halt_usd, 6),
            "envelope_id": self.envelope_id,
            "expires_at_utc": self.expires_at_utc,
            "issued_at_utc": self.issued_at_utc,
            "max_concurrent": self.max_concurrent,
            "max_nav_usd": round(self.max_nav_usd, 6),
            "max_order_usd": round(self.max_order_usd, 6),
            "max_slippage_bps": round(self.max_slippage_bps, 6),
            "mode": self.mode,
            "profile": self.profile,
            "spec_sha256": self.spec_sha256,
            "spec_version": self.spec_version,
            "venue": self.venue,
        }
        return json.dumps(payload, sort_keys=True, separators=(",", ":")).encode("utf-8")

    def to_dict(self) -> Dict[str, Any]:
        return {
            "envelope_id": self.envelope_id,
            "mode": self.mode,
            "venue": self.venue,
            "account_id": self.account_id,
            "profile": self.profile,
            "spec_version": self.spec_version,
            "spec_sha256": self.spec_sha256,
            "issued_at_utc": self.issued_at_utc,
            "expires_at_utc": self.expires_at_utc,
            "max_nav_usd": self.max_nav_usd,
            "max_order_usd": self.max_order_usd,
            "max_concurrent": self.max_concurrent,
            "daily_new_entry_halt_usd": self.daily_new_entry_halt_usd,
            "max_slippage_bps": self.max_slippage_bps,
            "hmac_sha256": self.hmac_sha256,
        }

    @classmethod
    def from_dict(cls, raw: Mapping[str, Any]) -> "LiveSmallEnvelope":
        if not isinstance(raw, Mapping):
            raise EnvelopeError("envelope JSON root must be an object")
        req_str = (
            "envelope_id",
            "mode",
            "venue",
            "account_id",
            "profile",
            "spec_version",
            "spec_sha256",
            "issued_at_utc",
            "expires_at_utc",
            "hmac_sha256",
        )
        vals: Dict[str, str] = {}
        for k in req_str:
            v = raw.get(k)
            if not isinstance(v, str) or not v.strip():
                raise EnvelopeError(f"envelope missing required non-empty string field '{k}'")
            vals[k] = v.strip()
        return cls(
            envelope_id=vals["envelope_id"],
            mode=vals["mode"],
            venue=vals["venue"],
            account_id=vals["account_id"],
            profile=vals["profile"],
            spec_version=vals["spec_version"],
            spec_sha256=vals["spec_sha256"],
            issued_at_utc=vals["issued_at_utc"],
            expires_at_utc=vals["expires_at_utc"],
            max_nav_usd=_require_pos_finite("max_nav_usd", raw.get("max_nav_usd")),
            max_order_usd=_require_pos_finite("max_order_usd", raw.get("max_order_usd")),
            max_concurrent=_require_pos_int("max_concurrent", raw.get("max_concurrent")),
            daily_new_entry_halt_usd=_require_pos_finite(
                "daily_new_entry_halt_usd", raw.get("daily_new_entry_halt_usd")
            ),
            max_slippage_bps=_require_pos_finite("max_slippage_bps", raw.get("max_slippage_bps")),
            hmac_sha256=vals["hmac_sha256"],
        )


def compute_envelope_hmac(envelope: LiveSmallEnvelope, hmac_secret: str) -> str:
    if not hmac_secret or not hmac_secret.strip():
        raise EnvelopeError("MONDAY_ENVELOPE_HMAC_KEY must be non-empty")
    return hmac.new(
        hmac_secret.strip().encode("utf-8"),
        envelope.canonical_payload_bytes(),
        hashlib.sha256,
    ).hexdigest()


def sign_envelope(
    *,
    account_id: str,
    profile: StrategyProfile,
    max_nav_usd: float,
    max_order_usd: float,
    max_concurrent: int,
    daily_new_entry_halt_usd: float,
    max_slippage_bps: float,
    valid_days: int,
    hmac_secret: str,
    now_utc: Optional[datetime.datetime] = None,
    envelope_id: Optional[str] = None,
) -> LiveSmallEnvelope:
    spec = spec_for_profile(profile)
    now = now_utc or datetime.datetime.now(tz=datetime.timezone.utc)
    if valid_days <= 0 or valid_days > 90:
        raise EnvelopeError(f"valid_days must be in 1..90: {valid_days}")
    exp = now + datetime.timedelta(days=valid_days)
    eid = envelope_id or f"env-{profile.value}-{now.strftime('%Y%m%dT%H%M%SZ')}"
    unsigned = LiveSmallEnvelope(
        envelope_id=eid,
        mode=ExecutionMode.LIVE_SMALL.value,
        venue="bybit",
        account_id=account_id.strip(),
        profile=profile.value,
        spec_version=SPEC_VERSION,
        spec_sha256=spec_sha256(profile),
        issued_at_utc=now.isoformat(),
        expires_at_utc=exp.isoformat(),
        max_nav_usd=float(max_nav_usd),
        max_order_usd=float(max_order_usd),
        max_concurrent=int(max_concurrent),
        daily_new_entry_halt_usd=float(daily_new_entry_halt_usd),
        max_slippage_bps=float(max_slippage_bps),
        hmac_sha256="pending",
    )
    sig = compute_envelope_hmac(unsigned, hmac_secret)
    signed = LiveSmallEnvelope(
        **{**unsigned.to_dict(), "hmac_sha256": sig},
    )
    verify_envelope(
        signed,
        expected_profile=profile,
        hmac_secret=hmac_secret,
        now_utc=now,
        spec=spec,
    )
    return signed


def verify_envelope(
    envelope: LiveSmallEnvelope,
    *,
    expected_profile: StrategyProfile,
    hmac_secret: str,
    now_utc: Optional[datetime.datetime] = None,
    authenticated_account_id: Optional[str] = None,
    nav_usd: Optional[float] = None,
    allow_nav_above_cap_for_reduce_only: bool = False,
    spec: Optional[DeepWickSpec] = None,
) -> None:
    eff_spec = spec if spec is not None else spec_for_profile(expected_profile)
    now = now_utc or datetime.datetime.now(tz=datetime.timezone.utc)
    if envelope.mode != ExecutionMode.LIVE_SMALL.value:
        raise EnvelopeError(f"envelope mode mismatch: {envelope.mode}")
    if envelope.venue != "bybit":
        raise EnvelopeError(f"envelope venue mismatch: {envelope.venue}")
    if envelope.profile != expected_profile.value:
        raise EnvelopeError(
            f"envelope profile {envelope.profile} != expected {expected_profile.value}"
        )
    if envelope.spec_version != SPEC_VERSION:
        raise EnvelopeError(f"envelope spec_version mismatch: {envelope.spec_version}")
    expected_sha = spec_sha256(expected_profile)
    if envelope.spec_sha256 != expected_sha:
        raise EnvelopeError(
            f"envelope spec_sha256 mismatch: {envelope.spec_sha256} != {expected_sha}"
        )
    issued_dt = parse_iso_utc(envelope.issued_at_utc)
    exp_dt = parse_iso_utc(envelope.expires_at_utc)
    if exp_dt <= issued_dt:
        raise EnvelopeError("envelope expires_at_utc must be strictly after issued_at_utc")
    if now >= exp_dt:
        raise EnvelopeError(f"envelope expired at {envelope.expires_at_utc}")
    if envelope.max_nav_usd < eff_spec.min_nav_usd or envelope.max_nav_usd > eff_spec.max_nav_usd:
        raise EnvelopeError(
            f"envelope max_nav_usd {envelope.max_nav_usd} outside [{eff_spec.min_nav_usd}, {eff_spec.max_nav_usd}]"
        )
    if envelope.max_order_usd > eff_spec.max_order_usd_cap:
        raise EnvelopeError(
            f"envelope max_order_usd {envelope.max_order_usd} > spec cap {eff_spec.max_order_usd_cap}"
        )
    if envelope.max_concurrent > eff_spec.max_concurrent:
        raise EnvelopeError(
            f"envelope max_concurrent {envelope.max_concurrent} > spec cap {eff_spec.max_concurrent}"
        )
    if envelope.daily_new_entry_halt_usd > eff_spec.daily_new_entry_halt_usd:
        raise EnvelopeError(
            f"envelope daily_new_entry_halt_usd {envelope.daily_new_entry_halt_usd} > spec cap {eff_spec.daily_new_entry_halt_usd}"
        )
    if envelope.max_slippage_bps > eff_spec.max_slippage_bps:
        raise EnvelopeError(
            f"envelope max_slippage_bps {envelope.max_slippage_bps} > spec cap {eff_spec.max_slippage_bps}"
        )
    if authenticated_account_id is not None:
        auth_id = authenticated_account_id.strip()
        if not auth_id or not hmac.compare_digest(envelope.account_id, auth_id):
            raise EnvelopeError(
                f"authenticated Bybit account '{auth_id}' does not match envelope account_id '{envelope.account_id}'"
            )
    if nav_usd is not None:
        if not (math.isfinite(nav_usd) and nav_usd > 0.0):
            raise EnvelopeError(f"invalid live nav_usd: {nav_usd}")
        if (not allow_nav_above_cap_for_reduce_only) and nav_usd > envelope.max_nav_usd:
            raise EnvelopeError(
                f"live nav_usd {nav_usd:.2f} exceeds envelope max_nav_usd {envelope.max_nav_usd:.2f}"
            )
        if (not allow_nav_above_cap_for_reduce_only) and nav_usd < eff_spec.min_nav_usd:
            raise EnvelopeError(
                f"live nav_usd {nav_usd:.2f} below spec min_nav_usd {eff_spec.min_nav_usd:.2f}"
            )

    expected_sig = compute_envelope_hmac(envelope, hmac_secret)
    if not hmac.compare_digest(envelope.hmac_sha256, expected_sig):
        raise EnvelopeError("envelope hmac_sha256 verification failed")


def load_envelope(path: Path) -> LiveSmallEnvelope:
    try:
        raw = json.loads(path.read_text(encoding="utf-8"))
    except Exception as exc:
        raise EnvelopeError(f"failed to load envelope {path}: {exc}") from exc
    return LiveSmallEnvelope.from_dict(raw)


def save_envelope(envelope: LiveSmallEnvelope, path: Path) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_suffix(path.suffix + ".tmp")
    tmp.write_text(json.dumps(envelope.to_dict(), indent=2, sort_keys=True) + "\n", encoding="utf-8")
    os.chmod(tmp, 0o640)
    os.replace(tmp, path)


def main(argv: Optional[list[str]] = None) -> int:
    parser = argparse.ArgumentParser(description="Sign or verify Deep Wick LiveSmallEnvelope")
    sub = parser.add_subparsers(dest="cmd", required=True)

    p_sign = sub.add_parser("sign")
    p_sign.add_argument("--account-id", required=True)
    p_sign.add_argument("--profile", choices=[p.value for p in StrategyProfile], default=StrategyProfile.DEEP_WICK_180_MICRO.value)
    p_sign.add_argument("--max-nav-usd", type=float, default=200.0)
    p_sign.add_argument("--max-order-usd", type=float, default=None)
    p_sign.add_argument("--max-concurrent", type=int, default=None)
    p_sign.add_argument("--daily-halt-usd", type=float, default=None)
    p_sign.add_argument("--max-slippage-bps", type=float, default=None)
    p_sign.add_argument("--valid-days", type=int, default=30)
    p_sign.add_argument("--output", required=True)

    p_ver = sub.add_parser("verify")
    p_ver.add_argument("--envelope", required=True)
    p_ver.add_argument("--expected-profile", choices=[p.value for p in StrategyProfile], required=True)

    args = parser.parse_args(argv)
    hmac_secret = os.environ.get("MONDAY_ENVELOPE_HMAC_KEY", "").strip()

    try:
        if args.cmd == "sign":
            prof = StrategyProfile(args.profile)
            spec = spec_for_profile(prof)
            env = sign_envelope(
                account_id=args.account_id,
                profile=prof,
                max_nav_usd=args.max_nav_usd,
                max_order_usd=args.max_order_usd if args.max_order_usd is not None else spec.max_order_usd_cap,
                max_concurrent=args.max_concurrent if args.max_concurrent is not None else spec.max_concurrent,
                daily_new_entry_halt_usd=(
                    args.daily_halt_usd if args.daily_halt_usd is not None else spec.daily_new_entry_halt_usd
                ),
                max_slippage_bps=(
                    args.max_slippage_bps if args.max_slippage_bps is not None else spec.max_slippage_bps
                ),
                valid_days=args.valid_days,
                hmac_secret=hmac_secret,
            )
            out_path = Path(args.output)
            save_envelope(env, out_path)
            print(
                json.dumps(
                    {
                        "event": "envelope_signed",
                        "envelope_id": env.envelope_id,
                        "account_id": env.account_id,
                        "profile": env.profile,
                        "spec_sha256": env.spec_sha256,
                        "max_nav_usd": env.max_nav_usd,
                        "max_order_usd": env.max_order_usd,
                        "max_concurrent": env.max_concurrent,
                        "daily_new_entry_halt_usd": env.daily_new_entry_halt_usd,
                        "expires_at_utc": env.expires_at_utc,
                        "output": str(out_path),
                    },
                    indent=2,
                    sort_keys=True,
                )
            )
            return 0

        prof = StrategyProfile(args.expected_profile)
        env = load_envelope(Path(args.envelope))
        verify_envelope(env, expected_profile=prof, hmac_secret=hmac_secret)
        print(
            json.dumps(
                {
                    "event": "envelope_verified",
                    "envelope_id": env.envelope_id,
                    "account_id": env.account_id,
                    "profile": env.profile,
                    "spec_version": env.spec_version,
                    "spec_sha256": env.spec_sha256,
                    "max_nav_usd": env.max_nav_usd,
                    "max_order_usd": env.max_order_usd,
                    "max_concurrent": env.max_concurrent,
                    "daily_new_entry_halt_usd": env.daily_new_entry_halt_usd,
                    "max_slippage_bps": env.max_slippage_bps,
                    "expires_at_utc": env.expires_at_utc,
                },
                indent=2,
                sort_keys=True,
            )
        )
        return 0
    except EnvelopeError as exc:
        print(json.dumps({"event": "rejected_fail_closed", "error": str(exc)}, indent=2), file=sys.stderr)
        return 2


if __name__ == "__main__":
    raise SystemExit(main())
