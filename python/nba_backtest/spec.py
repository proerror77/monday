"""Specification, RFC-8785 JCS hashing, team normalization, and V2 fee math.

Maintains 1:1 numerical and canonical-hash parity with the Rust scanner in
`rust_hft/tools/collector/src/nba_cross_market/{spec,model}.rs`.
Strictly read-only/offline evaluation; zero live order authority.
"""

from __future__ import annotations

import hashlib
import json
import math
from dataclasses import asdict, dataclass
from typing import Any

SPEC_VERSION = "monday.nba_cross_market.v1"
EXECUTION_MODE = "SHADOW_ONLY_ZERO_REAL_MONEY"
EPS_PROB = 1e-4

ESPN_TEAM_ALIASES: dict[str, str] = {
    "GS": "GSW",
    "NO": "NOP",
    "NY": "NYK",
    "SA": "SAS",
    "UTAH": "UTA",
    "WSH": "WAS",
}

KALSHI_MONTH_CODES: dict[int, str] = {
    1: "JAN",
    2: "FEB",
    3: "MAR",
    4: "APR",
    5: "MAY",
    6: "JUN",
    7: "JUL",
    8: "AUG",
    9: "SEP",
    10: "OCT",
    11: "NOV",
    12: "DEC",
}


@dataclass(frozen=True)
class NbaBacktestSpec:
    spec_version: str = SPEC_VERSION
    execution_mode: str = EXECUTION_MODE
    poly_taker_fee_rate: float = 0.05
    poly_taker_fee_exponent: float = 1.0
    poly_maker_fee_rate: float = 0.0
    l2_ridge_lambda: float = 1.0
    w_kalshi_logit: float = 0.55
    w_sportsbook_logit: float = 0.55
    w_bpi_logit: float = 0.25
    injury_out_logit_penalty: float = 0.07
    min_net_taker_edge_prob: float = 0.018
    min_net_maker_edge_prob: float = 0.016
    min_maker_mid_alpha_prob: float = 0.012
    min_game_volume_usd: float = 2000.0
    tipoff_freeze_seconds: int = 180
    reference_capital_usd: float = 5000.0
    max_per_game_usd: float = 150.0
    kelly_fraction: float = 0.25

    def validate(self) -> None:
        if self.execution_mode != EXECUTION_MODE:
            raise ValueError(
                f"Invalid execution_mode '{self.execution_mode}': expected '{EXECUTION_MODE}'"
            )
        if not math.isfinite(self.l2_ridge_lambda) or self.l2_ridge_lambda <= 0.0:
            raise ValueError("l2_ridge_lambda must be finite and > 0")
        if not math.isfinite(self.reference_capital_usd) or self.reference_capital_usd <= 0.0:
            raise ValueError("reference_capital_usd must be finite and > 0")
        if (
            not math.isfinite(self.max_per_game_usd)
            or self.max_per_game_usd <= 0.0
            or self.max_per_game_usd > self.reference_capital_usd
        ):
            raise ValueError("max_per_game_usd must lie in (0, reference_capital_usd]")
        if (
            not math.isfinite(self.kelly_fraction)
            or self.kelly_fraction <= 0.0
            or self.kelly_fraction > 0.5
        ):
            raise ValueError("kelly_fraction must lie in (0, 0.5]")

    def to_dict(self) -> dict[str, Any]:
        return asdict(self)

    def sha256(self) -> str:
        return sha256_jcs_value(self.to_dict())


def normalize_espn_team_abbr(raw: str) -> str:
    up = raw.strip().upper()
    return ESPN_TEAM_ALIASES.get(up, up)


def build_kalshi_nba_event_ticker(date_iso: str, away_team: str, home_team: str) -> str:
    parts = date_iso.strip().split("-")
    if len(parts) != 3 or len(parts[0]) != 4 or len(parts[2]) != 2:
        raise ValueError(f"Expected YYYY-MM-DD date_iso, got '{date_iso}'")
    yy = parts[0][2:4]
    month = int(parts[1])
    if month not in KALSHI_MONTH_CODES:
        raise ValueError(f"Invalid calendar month: {month}")
    mmm = KALSHI_MONTH_CODES[month]
    dd = parts[2]
    return (
        f"KXNBAGAME-{yy}{mmm}{dd}"
        f"{away_team.strip().upper()}{home_team.strip().upper()}"
    )


def format_jcs_number(value: int | float) -> str:
    """Format finite JSON numbers per ECMA-262 Number::toString / RFC 8785 §3.2.2.3."""
    if isinstance(value, bool):
        raise TypeError("bool is not a JSON number")
    if isinstance(value, int):
        if abs(value) <= 9_007_199_254_740_991:
            return str(value)
        value = float(value)
    if not math.isfinite(value):
        return "null"
    if value == 0.0:
        return "0"
    negative = math.copysign(1.0, value) < 0.0
    abs_val = abs(value)
    # Python repr(float) uses shortest-roundtrip representation (David Gay / Ryu)
    # matching IEEE-754 ECMA-262 significand digits.
    raw = repr(abs_val)
    if "e" in raw or "E" in raw:
        mantissa, exp_str = raw.lower().split("e")
        sci_exp = int(exp_str)
    else:
        if "." in raw:
            int_part, frac_part = raw.split(".")
        else:
            int_part, frac_part = raw, ""
        digits_full = (int_part + frac_part).lstrip("0")
        if int_part != "0":
            sci_exp = len(int_part) - 1
        else:
            leading_zeros = len(frac_part) - len(frac_part.lstrip("0"))
            sci_exp = -(leading_zeros + 1)
        mantissa = digits_full[0] + ("." + digits_full[1:] if len(digits_full) > 1 else "")

    digits = mantissa.replace(".", "")
    while len(digits) > 1 and digits.endswith("0"):
        digits = digits[:-1]
    k = len(digits)
    n = sci_exp + 1

    prefix = "-" if negative else ""
    if k <= n <= 21:
        return prefix + digits + ("0" * (n - k))
    if 0 < n < k:
        return prefix + digits[:n] + "." + digits[n:]
    if -6 < n <= 0:
        return prefix + "0." + ("0" * (-n)) + digits
    exp_sign = f"+{sci_exp}" if sci_exp >= 0 else str(sci_exp)
    if k == 1:
        return f"{prefix}{digits}e{exp_sign}"
    return f"{prefix}{digits[0]}.{digits[1:]}e{exp_sign}"


def _utf16_sort_key(text: str) -> bytes:
    return text.encode("utf-16-be")


def canonical_jcs_string(value: Any) -> str:
    """Serialize any JSON-compatible value according to RFC 8785 (JCS)."""
    if value is None:
        return "null"
    if isinstance(value, bool):
        return "true" if value else "false"
    if isinstance(value, (int, float)):
        return format_jcs_number(value)
    if isinstance(value, str):
        return json.dumps(value, ensure_ascii=False)
    if isinstance(value, (list, tuple)):
        return "[" + ",".join(canonical_jcs_string(item) for item in value) + "]"
    if isinstance(value, dict):
        items = sorted(value.items(), key=lambda kv: _utf16_sort_key(str(kv[0])))
        return (
            "{"
            + ",".join(
                f"{json.dumps(str(k), ensure_ascii=False)}:{canonical_jcs_string(v)}"
                for k, v in items
            )
            + "}"
        )
    raise TypeError(f"Unsupported JSON value type: {type(value).__name__}")


def sha256_hex(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def sha256_jcs_value(value: Any) -> str:
    return sha256_hex(canonical_jcs_string(value).encode("utf-8"))


def is_valid_prob(p: float | None) -> bool:
    return p is not None and math.isfinite(p) and 0.01 < p < 0.99


def logit(p: float) -> float:
    clamped = min(max(p, EPS_PROB), 1.0 - EPS_PROB)
    return math.log(clamped / (1.0 - clamped))


def sigmoid(x: float) -> float:
    if x >= 0.0:
        z = math.exp(-min(x, 60.0))
        return 1.0 / (1.0 + z)
    z = math.exp(max(x, -60.0))
    return z / (1.0 + z)


def polymarket_v2_taker_fee_per_share(
    price: float, rate: float = 0.05, exponent: float = 1.0
) -> float:
    if not math.isfinite(price) or price <= 0.0 or price >= 1.0 or rate <= 0.0:
        return 0.0
    variance_term = max(price * (1.0 - price), 0.0)
    return rate * (variance_term**exponent)


def american_moneyline_to_raw_prob(moneyline: float) -> float | None:
    if not math.isfinite(moneyline) or abs(moneyline) < 100.0:
        return None
    if moneyline < 0.0:
        abs_ml = -moneyline
        return abs_ml / (abs_ml + 100.0)
    return 100.0 / (moneyline + 100.0)


def devig_two_way_moneylines(
    away_ml: float, home_ml: float
) -> tuple[float, float] | None:
    p_away = american_moneyline_to_raw_prob(away_ml)
    p_home = american_moneyline_to_raw_prob(home_ml)
    if p_away is None or p_home is None:
        return None
    total = p_away + p_home
    if total <= 0.5 or total >= 1.35:
        return None
    return (p_away / total, p_home / total)


def compute_fair_prob_l2(
    poly_mid: float,
    *,
    kalshi_mid: float | None = None,
    sportsbook_prob: float | None = None,
    bpi_prob: float | None = None,
    team_out_count: int | None = None,
    opp_out_count: int | None = None,
    spec: NbaBacktestSpec | None = None,
) -> float:
    """Exact Python mirror of Rust `evaluate_outcome_weak_signals` L2 logit shrinkage."""
    cfg = spec or NbaBacktestSpec()
    base_logit = logit(poly_mid)
    weighted_residual_sum = 0.0
    active_weight_sum = 0.0

    if is_valid_prob(kalshi_mid):
        assert kalshi_mid is not None
        weighted_residual_sum += cfg.w_kalshi_logit * (logit(kalshi_mid) - base_logit)
        active_weight_sum += cfg.w_kalshi_logit

    if is_valid_prob(sportsbook_prob):
        assert sportsbook_prob is not None
        weighted_residual_sum += cfg.w_sportsbook_logit * (
            logit(sportsbook_prob) - base_logit
        )
        active_weight_sum += cfg.w_sportsbook_logit

    verified_out_diff: int | None = None
    if team_out_count is not None and opp_out_count is not None:
        verified_out_diff = int(team_out_count) - int(opp_out_count)

    if verified_out_diff is not None and is_valid_prob(bpi_prob):
        assert bpi_prob is not None
        raw_bpi_res = logit(bpi_prob) - base_logit
        gated_bpi_res = 0.0 if (verified_out_diff > 0 and raw_bpi_res > 0.0) else raw_bpi_res
        weighted_residual_sum += cfg.w_bpi_logit * gated_bpi_res
        active_weight_sum += cfg.w_bpi_logit

    if verified_out_diff is not None and verified_out_diff != 0:
        weighted_residual_sum += (
            -float(verified_out_diff) * cfg.injury_out_logit_penalty * 0.25
        )

    shrunk_offset = weighted_residual_sum / (active_weight_sum + cfg.l2_ridge_lambda)
    return round(sigmoid(base_logit + shrunk_offset), 6)


def compute_fractional_kelly_usd(
    fair_prob: float, entry_cost: float, spec: NbaBacktestSpec | None = None
) -> float:
    cfg = spec or NbaBacktestSpec()
    if entry_cost <= 0.01 or entry_cost >= 0.99 or fair_prob <= entry_cost:
        return 0.0
    full_kelly = (fair_prob - entry_cost) / (1.0 - entry_cost)
    raw_usd = cfg.reference_capital_usd * cfg.kelly_fraction * full_kelly
    clamped = min(max(raw_usd, 0.0), cfg.max_per_game_usd)
    return round(clamped, 2)
