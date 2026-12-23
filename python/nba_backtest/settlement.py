"""Shadow ledger verification, multi-venue outcome resolution, and PnL/Brier settlement.

Consumes `snapshots.jsonl` and `shadow_ledger.json` emitted by `polymarket-nba-cross-market`,
verifies RFC-8785 JCS SHA-256 hash chains fail-closed, cross-checks official game winners
across ESPN and Polymarket Gamma, and computes realized Shadow PnL, drawdown, Brier score,
log-loss, and maker/taker attribution.
"""

from __future__ import annotations

import json
import math
import urllib.error
import urllib.parse
import urllib.request
from dataclasses import asdict, dataclass
from pathlib import Path
from typing import Any

from .spec import (
    NbaBacktestSpec,
    canonical_jcs_string,
    is_valid_prob,
    normalize_espn_team_abbr,
    sha256_jcs_value,
)

ALLOWED_PUBLIC_HOSTS = frozenset(
    {
        "site.api.espn.com",
        "gamma-api.polymarket.com",
        "api.elections.kalshi.com",
        "data-api.polymarket.com",
    }
)

NBA_LABEL_ALIASES: dict[str, tuple[str, ...]] = {
    "ATL": ("atl", "atlanta", "hawks"),
    "BOS": ("bos", "boston", "celtics"),
    "BKN": ("bkn", "brk", "brooklyn", "nets"),
    "CHA": ("cha", "cho", "charlotte", "hornets"),
    "CHI": ("chi", "chicago", "bulls"),
    "CLE": ("cle", "cleveland", "cavaliers", "cavs"),
    "DAL": ("dal", "dallas", "mavericks", "mavs"),
    "DEN": ("den", "denver", "nuggets"),
    "DET": ("det", "detroit", "pistons"),
    "GSW": ("gs", "gsw", "golden state", "warriors"),
    "HOU": ("hou", "houston", "rockets"),
    "IND": ("ind", "indiana", "pacers"),
    "LAC": ("lac", "clippers"),
    "LAL": ("lal", "lakers"),
    "MEM": ("mem", "memphis", "grizzlies"),
    "MIA": ("mia", "miami", "heat"),
    "MIL": ("mil", "milwaukee", "bucks"),
    "MIN": ("min", "minnesota", "timberwolves", "wolves"),
    "NOP": ("no", "nop", "new orleans", "pelicans"),
    "NYK": ("ny", "nyk", "new york", "knicks"),
    "OKC": ("okc", "oklahoma city", "thunder"),
    "ORL": ("orl", "orlando", "magic"),
    "PHI": ("phi", "philadelphia", "76ers", "sixers"),
    "PHX": ("phx", "pho", "phoenix", "suns"),
    "POR": ("por", "portland", "trail blazers", "blazers"),
    "SAC": ("sac", "sacramento", "kings"),
    "SAS": ("sa", "sas", "san antonio", "spurs"),
    "TOR": ("tor", "toronto", "raptors"),
    "UTA": ("utah", "uta", "jazz"),
    "WAS": ("wsh", "was", "washington", "wizards"),
}


def nba_team_code_from_label(label: str) -> str | None:
    cleaned = " ".join(
        "".join(ch.lower() if ch.isalnum() else " " for ch in label).split()
    )
    if not cleaned:
        return None
    for code, aliases in NBA_LABEL_ALIASES.items():
        if cleaned in aliases:
            return code
    words = cleaned.split()
    for code, aliases in NBA_LABEL_ALIASES.items():
        for alias in aliases:
            alias_words = alias.split()
            if len(alias_words) <= len(words) and words[-len(alias_words) :] == alias_words:
                return code
    return None


def fetch_json_https(url: str, timeout_secs: float = 15.0) -> Any:
    parsed = urllib.parse.urlparse(url)
    if parsed.scheme != "https" or parsed.hostname not in ALLOWED_PUBLIC_HOSTS:
        raise ValueError(f"Refusing non-allowlisted or non-HTTPS URL: {url}")
    req = urllib.request.Request(
        url,
        headers={"User-Agent": "monday-nba-backtest/1.0", "Accept": "application/json"},
    )
    with urllib.request.urlopen(req, timeout=timeout_secs) as resp:
        return json.loads(resp.read().decode("utf-8"))


@dataclass(frozen=True)
class GameOutcome:
    poly_slug: str
    date_iso: str
    away_team: str
    home_team: str
    winner_team: str
    away_score: int | None = None
    home_score: int | None = None
    espn_verified: bool = False
    poly_verified: bool = False
    kalshi_verified: bool = False
    status: str = "final"

    def to_dict(self) -> dict[str, Any]:
        return asdict(self)


def verify_and_load_snapshots(snapshots_path: Path) -> list[dict[str, Any]]:
    """Load `snapshots.jsonl` and fail closed on any RFC-8785 JCS SHA-256 chain break."""
    if not snapshots_path.is_file():
        raise FileNotFoundError(f"Missing snapshots.jsonl: {snapshots_path}")

    frames: list[dict[str, Any]] = []
    expected_prev = "0" * 64
    with snapshots_path.open("r", encoding="utf-8") as fh:
        for line_no, raw in enumerate(fh, start=1):
            stripped = raw.strip()
            if not stripped:
                continue
            try:
                parsed = json.loads(stripped)
            except json.JSONDecodeError as exc:
                raise ValueError(
                    f"Corrupt JSON at {snapshots_path}:{line_no}: {exc}"
                ) from exc
            if not isinstance(parsed, dict):
                raise ValueError(f"Expected JSON object at {snapshots_path}:{line_no}")
            recorded_prev = parsed.get("prev_frame_sha256")
            if recorded_prev != expected_prev:
                raise ValueError(
                    f"Hash-chain break at line {line_no}: expected prev={expected_prev[:12]}, "
                    f"got {str(recorded_prev)[:12]}"
                )
            recorded_hash = parsed.get("frame_sha256")
            if not isinstance(recorded_hash, str) or len(recorded_hash) != 64:
                raise ValueError(f"Missing/invalid 64-hex frame_sha256 at line {line_no}")
            body = {k: v for k, v in parsed.items() if k != "frame_sha256"}
            actual_hash = sha256_jcs_value(body)
            if actual_hash != recorded_hash:
                raise ValueError(
                    f"Frame SHA-256 mismatch at line {line_no}: expected {actual_hash[:16]}, "
                    f"got {recorded_hash[:16]}"
                )
            expected_prev = recorded_hash
            frames.append(parsed)

    if not frames:
        raise ValueError(f"Empty snapshots.jsonl: {snapshots_path}")
    return frames


def load_outcomes_json(outcomes_path: Path) -> dict[str, GameOutcome]:
    raw = json.loads(outcomes_path.read_text(encoding="utf-8"))
    items = raw.get("outcomes", raw) if isinstance(raw, dict) else raw
    if not isinstance(items, list):
        raise ValueError(f"Expected list of game outcomes in {outcomes_path}")
    out: dict[str, GameOutcome] = {}
    for row in items:
        outcome = GameOutcome(
            poly_slug=str(row["poly_slug"]),
            date_iso=str(row["date_iso"]),
            away_team=normalize_espn_team_abbr(str(row["away_team"])),
            home_team=normalize_espn_team_abbr(str(row["home_team"])),
            winner_team=normalize_espn_team_abbr(str(row["winner_team"])),
            away_score=row.get("away_score"),
            home_score=row.get("home_score"),
            espn_verified=bool(row.get("espn_verified", False)),
            poly_verified=bool(row.get("poly_verified", False)),
            kalshi_verified=bool(row.get("kalshi_verified", False)),
            status=str(row.get("status", "final")),
        )
        if outcome.winner_team not in (outcome.away_team, outcome.home_team):
            raise ValueError(
                f"Invalid winner_team '{outcome.winner_team}' for {outcome.poly_slug}"
            )
        out[outcome.poly_slug] = outcome
    return out


def parse_polymarket_gamma_winner(event_payload: dict[str, Any]) -> str | None:
    """Extract resolved winner 3-letter team code from closed Polymarket Gamma event."""
    markets = event_payload.get("markets") or []
    for mkt in markets:
        if not mkt.get("closed"):
            continue
        raw_outcomes = mkt.get("outcomes")
        raw_prices = mkt.get("outcomePrices")
        if isinstance(raw_outcomes, str):
            raw_outcomes = json.loads(raw_outcomes)
        if isinstance(raw_prices, str):
            raw_prices = json.loads(raw_prices)
        if not (
            isinstance(raw_outcomes, list)
            and isinstance(raw_prices, list)
            and len(raw_outcomes) == 2
            and len(raw_prices) == 2
        ):
            continue
        team0 = nba_team_code_from_label(str(raw_outcomes[0]))
        team1 = nba_team_code_from_label(str(raw_outcomes[1]))
        if not team0 or not team1 or team0 == team1:
            continue
        try:
            p0 = float(raw_prices[0])
            p1 = float(raw_prices[1])
        except (TypeError, ValueError):
            continue
        if p0 >= 0.99 and p1 <= 0.01:
            return team0
        if p1 >= 0.99 and p0 <= 0.01:
            return team1
    return None


def resolve_live_outcomes_for_games(
    games_meta: list[dict[str, str]],
    *,
    fetch_fn: Any = fetch_json_https,
) -> tuple[dict[str, GameOutcome], list[dict[str, Any]]]:
    """Fetch finalized NBA winners from ESPN and cross-verify against Polymarket Gamma.

    Fails closed on venue disagreement or unfinalized games by recording explicit issues
    and omitting disputed games from the settled map.
    """
    dates = sorted({g["date_iso"] for g in games_meta if g.get("date_iso")})
    espn_by_date_pair: dict[tuple[str, str, str], dict[str, Any]] = {}
    issues: list[dict[str, Any]] = []

    for date_iso in dates:
        compact = date_iso.replace("-", "")
        url = (
            "https://site.api.espn.com/apis/site/v2/sports/basketball/nba/scoreboard"
            f"?dates={compact}"
        )
        try:
            payload = fetch_fn(url)
        except Exception as exc:
            issues.append({"date_iso": date_iso, "reason": f"espn_fetch_failed:{exc}"})
            continue
        for ev in payload.get("events", []):
            comps = ev.get("competitions") or []
            if not comps:
                continue
            comp = comps[0]
            st_type = (comp.get("status") or {}).get("type") or {}
            if not st_type.get("completed") or st_type.get("state") != "post":
                continue
            away_c = None
            home_c = None
            for c in comp.get("competitors") or []:
                if c.get("homeAway") == "away":
                    away_c = c
                elif c.get("homeAway") == "home":
                    home_c = c
            if not away_c or not home_c:
                continue
            away_team = normalize_espn_team_abbr(
                str((away_c.get("team") or {}).get("abbreviation", ""))
            )
            home_team = normalize_espn_team_abbr(
                str((home_c.get("team") or {}).get("abbreviation", ""))
            )
            try:
                away_score = int(away_c.get("score"))
                home_score = int(home_c.get("score"))
            except (TypeError, ValueError):
                continue
            if away_score == home_score:
                continue
            winner = away_team if away_score > home_score else home_team
            espn_by_date_pair[(date_iso, away_team, home_team)] = {
                "winner": winner,
                "away_score": away_score,
                "home_score": home_score,
            }

    resolved: dict[str, GameOutcome] = {}
    seen_slugs: set[str] = set()
    for g in games_meta:
        slug = g["poly_slug"]
        if slug in seen_slugs:
            continue
        seen_slugs.add(slug)
        date_iso = g["date_iso"]
        away = normalize_espn_team_abbr(g["away_team"])
        home = normalize_espn_team_abbr(g["home_team"])
        espn_rec = espn_by_date_pair.get((date_iso, away, home))

        poly_winner: str | None = None
        try:
            gamma = fetch_fn(
                f"https://gamma-api.polymarket.com/events?slug={urllib.parse.quote(slug)}"
            )
            if isinstance(gamma, list) and gamma:
                poly_winner = parse_polymarket_gamma_winner(gamma[0])
        except Exception as exc:
            issues.append({"poly_slug": slug, "reason": f"gamma_fetch_failed:{exc}"})

        if espn_rec is None and poly_winner is None:
            issues.append({"poly_slug": slug, "reason": "not_yet_settled"})
            continue
        if espn_rec is not None and poly_winner is not None and espn_rec["winner"] != poly_winner:
            issues.append(
                {
                    "poly_slug": slug,
                    "reason": (
                        f"venue_winner_disagreement:espn={espn_rec['winner']}!=poly={poly_winner}"
                    ),
                }
            )
            continue
        if espn_rec is None:
            issues.append({"poly_slug": slug, "reason": "espn_final_unverified"})
            continue

        resolved[slug] = GameOutcome(
            poly_slug=slug,
            date_iso=date_iso,
            away_team=away,
            home_team=home,
            winner_team=espn_rec["winner"],
            away_score=espn_rec["away_score"],
            home_score=espn_rec["home_score"],
            espn_verified=True,
            poly_verified=(poly_winner == espn_rec["winner"]),
            status="final",
        )
    return resolved, issues


def settle_single_position(
    position: dict[str, Any], outcome: GameOutcome
) -> dict[str, Any]:
    """Compute exact binary contract PnL matching Rust `ask_execution_for_usd` semantics."""
    entry_price = float(position["entry_price"])
    fee_per_share = float(position.get("fee_per_share", 0.0))
    notional_usd = float(position["notional_usd"])
    if not (0.0 < entry_price < 1.0) or notional_usd <= 0.0 or fee_per_share < 0.0:
        raise ValueError(f"Invalid position economics: {position}")

    shares = notional_usd / entry_price
    fee_usd = shares * fee_per_share
    total_cost_usd = notional_usd + fee_usd
    team = normalize_espn_team_abbr(str(position["team"]))
    won = team == outcome.winner_team
    payout_usd = shares if won else 0.0
    realized_pnl_usd = round(payout_usd - total_cost_usd, 4)

    settled = dict(position)
    settled["won"] = won
    settled["winner_team"] = outcome.winner_team
    settled["shares"] = round(shares, 6)
    settled["fee_usd"] = round(fee_usd, 4)
    settled["total_cost_usd"] = round(total_cost_usd, 4)
    settled["payout_usd"] = round(payout_usd, 4)
    settled["realized_pnl_usd"] = realized_pnl_usd
    settled["settlement_verified"] = {
        "espn_verified": outcome.espn_verified,
        "poly_verified": outcome.poly_verified,
        "kalshi_verified": outcome.kalshi_verified,
    }
    return settled


def _brier(prob: float, y: float) -> float:
    return (prob - y) ** 2


def _logloss(prob: float, y: float) -> float:
    p = min(max(prob, 1e-6), 1.0 - 1e-6)
    return -(y * math.log(p) + (1.0 - y) * math.log(1.0 - p))


def compute_forecast_metrics(
    latest_pregame_by_slug: dict[str, dict[str, Any]],
    outcomes: dict[str, GameOutcome],
) -> dict[str, Any]:
    """Evaluate Brier score and log-loss on the latest pre-game snapshot per settled game."""
    series: dict[str, list[tuple[float, float]]] = {
        "fair_prob_l2": [],
        "poly_mid": [],
        "kalshi_mid": [],
        "sportsbook_prob": [],
        "bpi_prob": [],
    }
    matched_games = 0
    for slug, game_report in sorted(latest_pregame_by_slug.items()):
        outcome = outcomes.get(slug)
        if outcome is None:
            continue
        away_rep = game_report.get("away_report") or {}
        away_team = normalize_espn_team_abbr(str(game_report.get("away_team", "")))
        if not away_team:
            continue
        y_away = 1.0 if outcome.winner_team == away_team else 0.0
        matched_games += 1
        for key in series:
            val = away_rep.get(key)
            if isinstance(val, (int, float)) and is_valid_prob(float(val)):
                series[key].append((float(val), y_away))

    summary: dict[str, Any] = {"settled_pregame_games": matched_games, "models": {}}
    for key, pairs in series.items():
        if not pairs:
            summary["models"][key] = {"n": 0, "brier": None, "log_loss": None}
            continue
        brier_val = sum(_brier(p, y) for p, y in pairs) / len(pairs)
        ll_val = sum(_logloss(p, y) for p, y in pairs) / len(pairs)
        summary["models"][key] = {
            "n": len(pairs),
            "brier": round(brier_val, 6),
            "log_loss": round(ll_val, 6),
        }

    b_model = summary["models"]["fair_prob_l2"]["brier"]
    b_poly = summary["models"]["poly_mid"]["brier"]
    if b_model is not None and b_poly is not None and b_poly > 0:
        summary["brier_skill_vs_poly"] = round(1.0 - (b_model / b_poly), 6)
    else:
        summary["brier_skill_vs_poly"] = None
    return summary


def settle_shadow_state_dir(
    state_dir: Path,
    *,
    outcomes: dict[str, GameOutcome],
    spec: NbaBacktestSpec | None = None,
    unresolved_issues: list[dict[str, Any]] | None = None,
) -> dict[str, Any]:
    """Verify hash-chained snapshots, settle filled positions, and compute full report."""
    cfg = spec or NbaBacktestSpec()
    snapshots_path = state_dir / "snapshots.jsonl"
    ledger_path = state_dir / "shadow_ledger.json"

    frames = verify_and_load_snapshots(snapshots_path)
    if not ledger_path.is_file():
        raise FileNotFoundError(f"Missing shadow_ledger.json: {ledger_path}")
    ledger = json.loads(ledger_path.read_text(encoding="utf-8"))

    # Collect latest `pre_game_safe` game report per slug for Brier/calibration attribution.
    latest_pregame_by_slug: dict[str, dict[str, Any]] = {}
    for frame in frames:
        for g in frame.get("games") or []:
            if g.get("clock_window") == "pre_game_safe" and g.get("poly_slug"):
                latest_pregame_by_slug[str(g["poly_slug"])] = g

    filled_positions = list(ledger.get("filled_positions") or [])
    filled_positions.sort(key=lambda p: (int(p.get("filled_utc_ms", 0)), str(p.get("quote_key", ""))))

    settled_positions: list[dict[str, Any]] = []
    unsettled_positions: list[dict[str, Any]] = []
    by_mode: dict[str, dict[str, float | int]] = {}

    nav = cfg.reference_capital_usd
    peak_nav = nav
    max_drawdown_pct = 0.0
    equity_curve: list[dict[str, Any]] = [
        {"step": 0, "nav_usd": round(nav, 2), "drawdown_pct": 0.0}
    ]

    for pos in filled_positions:
        slug = str(pos.get("poly_slug", ""))
        outcome = outcomes.get(slug)
        if outcome is None:
            unsettled_positions.append(dict(pos))
            continue
        settled = settle_single_position(pos, outcome)
        settled_positions.append(settled)

        mode = str(settled.get("fill_mode", "unknown"))
        bucket = by_mode.setdefault(
            mode,
            {
                "trades": 0,
                "wins": 0,
                "notional_usd": 0.0,
                "fee_usd": 0.0,
                "realized_pnl_usd": 0.0,
            },
        )
        bucket["trades"] = int(bucket["trades"]) + 1
        bucket["wins"] = int(bucket["wins"]) + (1 if settled["won"] else 0)
        bucket["notional_usd"] = round(float(bucket["notional_usd"]) + float(settled["notional_usd"]), 4)
        bucket["fee_usd"] = round(float(bucket["fee_usd"]) + float(settled["fee_usd"]), 4)
        bucket["realized_pnl_usd"] = round(
            float(bucket["realized_pnl_usd"]) + float(settled["realized_pnl_usd"]), 4
        )

        nav += float(settled["realized_pnl_usd"])
        if nav > peak_nav:
            peak_nav = nav
        dd_pct = ((peak_nav - nav) / peak_nav) * 100.0 if peak_nav > 0 else 0.0
        if dd_pct > max_drawdown_pct:
            max_drawdown_pct = dd_pct
        equity_curve.append(
            {
                "step": len(settled_positions),
                "quote_key": settled["quote_key"],
                "filled_utc_ms": settled["filled_utc_ms"],
                "won": settled["won"],
                "realized_pnl_usd": settled["realized_pnl_usd"],
                "nav_usd": round(nav, 4),
                "drawdown_pct": round(dd_pct, 4),
            }
        )

    total_notional = round(sum(float(p["notional_usd"]) for p in settled_positions), 4)
    total_fees = round(sum(float(p["fee_usd"]) for p in settled_positions), 4)
    total_pnl = round(sum(float(p["realized_pnl_usd"]) for p in settled_positions), 4)
    wins = sum(1 for p in settled_positions if p["won"])
    settled_count = len(settled_positions)

    cancel_reasons: dict[str, int] = {}
    for ev in ledger.get("canceled_quotes") or []:
        reason = str(ev.get("reason", "unknown"))
        cancel_reasons[reason] = cancel_reasons.get(reason, 0) + 1

    forecast = compute_forecast_metrics(latest_pregame_by_slug, outcomes)

    report_body = {
        "schema_version": "monday.nba_shadow_settlement_report.v1",
        "execution_mode": cfg.execution_mode,
        "data_fidelity": "RECORDED_L2_SHADOW_REPLAY",
        "frame_count": len(frames),
        "latest_frame_sha256": frames[-1]["frame_sha256"],
        "reference_capital_usd": cfg.reference_capital_usd,
        "ending_nav_usd": round(nav, 4),
        "settled_trade_count": settled_count,
        "unsettled_trade_count": len(unsettled_positions),
        "open_maker_quote_count": len(ledger.get("open_maker_quotes") or {}),
        "wins": wins,
        "losses": settled_count - wins,
        "win_rate": round(wins / settled_count, 4) if settled_count > 0 else None,
        "total_notional_usd": total_notional,
        "total_fees_usd": total_fees,
        "total_realized_pnl_usd": total_pnl,
        "roi_on_notional_pct": (
            round((total_pnl / total_notional) * 100.0, 4) if total_notional > 0 else None
        ),
        "return_on_capital_pct": round((total_pnl / cfg.reference_capital_usd) * 100.0, 4),
        "max_drawdown_pct": round(max_drawdown_pct, 4),
        "by_fill_mode": by_mode,
        "cancel_reason_counts": cancel_reasons,
        "forecast_metrics": forecast,
        "settled_positions": settled_positions,
        "unsettled_positions": unsettled_positions,
        "unresolved_outcome_issues": unresolved_issues or [],
        "equity_curve": equity_curve,
    }
    report_body["report_sha256"] = sha256_jcs_value(report_body)
    return report_body


def extract_games_meta_from_state_dir(state_dir: Path) -> list[dict[str, str]]:
    frames = verify_and_load_snapshots(state_dir / "snapshots.jsonl")
    by_slug: dict[str, dict[str, str]] = {}
    for frame in frames:
        for g in frame.get("games") or []:
            slug = g.get("poly_slug")
            if slug and slug not in by_slug:
                by_slug[str(slug)] = {
                    "poly_slug": str(slug),
                    "date_iso": str(g.get("date_iso", frame.get("date_iso", ""))),
                    "away_team": str(g.get("away_team", "")),
                    "home_team": str(g.get("home_team", "")),
                }
    return list(by_slug.values())


def write_json_canonical(path: Path, payload: Any) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_suffix(path.suffix + ".tmp")
    tmp.write_text(json.dumps(payload, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    tmp.replace(path)
