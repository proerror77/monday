"""Shadow ledger verification, multi-venue outcome resolution, and PnL/Brier settlement.

Consumes `snapshots.jsonl` and `shadow_ledger.json` emitted by `polymarket-nba-cross-market`,
verifies RFC-8785 JCS SHA-256 hash chains fail-closed, cross-checks official game winners
across ESPN and Polymarket Gamma, and computes realized Shadow PnL, drawdown, Brier score,
log-loss, and maker/taker attribution.
"""

from __future__ import annotations

import datetime as dt
import json
import math
import ssl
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
        "clob.polymarket.com",
        "api.elections.kalshi.com",
        "data-api.polymarket.com",
        "www.deribit.com",
        "api.binance.com",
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


def _parse_iso_to_utc_ms(raw: str | None) -> int | None:
    if not raw:
        return None
    text = raw.strip()
    if text.endswith("Z"):
        text = text[:-1] + "+00:00"
    try:
        parsed = dt.datetime.fromisoformat(text)
    except ValueError:
        return None
    if parsed.tzinfo is None:
        parsed = parsed.replace(tzinfo=dt.timezone.utc)
    return int(parsed.timestamp() * 1000)


_TLS_CONTEXT = ssl.create_default_context()


def _build_https_only_opener() -> urllib.request.OpenerDirector:
    """Build a strict HTTPS-only OpenerDirector (no FileHandler, HTTPHandler, or FTPHandler)."""
    opener = urllib.request.OpenerDirector()
    opener.add_handler(urllib.request.HTTPSHandler(context=_TLS_CONTEXT))
    opener.add_handler(urllib.request.HTTPErrorProcessor())
    return opener


_HTTPS_OPENER = _build_https_only_opener()


def fetch_json_https(url: str, timeout_secs: float = 15.0) -> Any:
    parsed = urllib.parse.urlparse(url)
    host = parsed.hostname
    if parsed.scheme != "https" or host not in ALLOWED_PUBLIC_HOSTS:
        raise ValueError(f"Refusing non-allowlisted or non-HTTPS URL: {url}")
    if parsed.username or parsed.password:
        raise ValueError("Refusing URL with embedded credentials")
    req = urllib.request.Request(
        url,
        headers={"User-Agent": "monday-nba-backtest/1.0", "Accept": "application/json"},
    )
    with _HTTPS_OPENER.open(req, timeout=timeout_secs) as resp:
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
    settled_utc_ms: int | None = None
    espn_verified: bool = False
    poly_verified: bool = False
    kalshi_verified: bool = False
    status: str = "final"
    authoritative_tipoff_utc_ms: int | None = None
    game_id: str | None = None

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


def _normalize_sport_team_id(raw: str) -> str:
    text = str(raw or "").strip().upper()
    if text.startswith(("NCAAM:", "NCAAW:")):
        return text
    return normalize_espn_team_abbr(text)


def load_outcomes_json(outcomes_path: Path) -> dict[str, GameOutcome]:
    raw = json.loads(outcomes_path.read_text(encoding="utf-8"))
    items = raw.get("outcomes", raw) if isinstance(raw, dict) else raw
    if not isinstance(items, list):
        raise ValueError(f"Expected list of game outcomes in {outcomes_path}")
    out: dict[str, GameOutcome] = {}
    for row in items:
        raw_auth_tip = row.get("authoritative_tipoff_utc_ms")
        if raw_auth_tip is None:
            auth_tip_ms: int | None = None
        elif isinstance(raw_auth_tip, bool) or not isinstance(raw_auth_tip, int):
            raise ValueError(
                f"Invalid authoritative_tipoff_utc_ms {raw_auth_tip!r} for {row.get('poly_slug')}"
            )
        else:
            auth_tip_ms = raw_auth_tip
        raw_gid = row.get("game_id")
        gid_str = str(raw_gid).strip() if raw_gid is not None and str(raw_gid).strip() else None
        outcome = GameOutcome(
            poly_slug=str(row["poly_slug"]),
            date_iso=str(row["date_iso"]),
            away_team=_normalize_sport_team_id(str(row["away_team"])),
            home_team=_normalize_sport_team_id(str(row["home_team"])),
            winner_team=_normalize_sport_team_id(str(row["winner_team"])),
            away_score=row.get("away_score"),
            home_score=row.get("home_score"),
            settled_utc_ms=(
                int(row["settled_utc_ms"]) if row.get("settled_utc_ms") is not None else None
            ),
            espn_verified=bool(row.get("espn_verified", False)),
            poly_verified=bool(row.get("poly_verified", False)),
            kalshi_verified=bool(row.get("kalshi_verified", False)),
            status=str(row.get("status", "final")),
            authoritative_tipoff_utc_ms=auth_tip_ms,
            game_id=gid_str,
        )
        if outcome.winner_team not in (outcome.away_team, outcome.home_team):
            raise ValueError(
                f"Invalid winner_team '{outcome.winner_team}' for {outcome.poly_slug}"
            )
        out[outcome.poly_slug] = outcome
    return out


def is_full_game_moneyline_market(mkt: dict[str, Any]) -> bool:
    """Return True only for a full-game NBA Moneyline market (never spreads, totals, or halves)."""
    smt = mkt.get("sportsMarketType")
    if smt is not None and str(smt).strip():
        return str(smt).strip().lower() == "moneyline"
    question = str(mkt.get("question") or "").lower()
    slug = str(mkt.get("slug") or "").lower()
    group_title = str(mkt.get("groupItemTitle") or "").lower()
    combined = f"{question} {slug} {group_title}"
    disallowed = (
        "spread",
        "handicap",
        "o/u",
        "over/under",
        "total",
        "1h",
        "2h",
        "first half",
        "second half",
        "1st half",
        "2nd half",
        "quarter",
        "1q",
        "2q",
        "3q",
        "4q",
        "points",
        "rebounds",
        "assists",
    )
    return not any(tok in combined for tok in disallowed)


def parse_polymarket_gamma_resolution(
    event_payload: dict[str, Any],
) -> tuple[str | None, int | None]:
    """Extract (winner_team, closed_utc_ms) from a closed full-game Moneyline Polymarket Gamma NBA event.

    Uses only actual `closedTime` (never substituting `endDate`), returning `None` for
    `closed_utc_ms` when actual settlement time is unavailable.
    """
    markets = event_payload.get("markets") or []
    for mkt in markets:
        if not mkt.get("closed"):
            continue
        if not is_full_game_moneyline_market(mkt):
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
        closed_ms = _parse_iso_to_utc_ms(
            mkt.get("closedTime") or event_payload.get("closedTime")
        )
        if p0 >= 0.99 and p1 <= 0.01:
            return team0, closed_ms
        if p1 >= 0.99 and p0 <= 0.01:
            return team1, closed_ms
    return None, None


def parse_polymarket_gamma_winner(event_payload: dict[str, Any]) -> str | None:
    """Extract resolved winner 3-letter team code from closed Polymarket Gamma event."""
    winner, _ = parse_polymarket_gamma_resolution(event_payload)
    return winner


def resolve_live_outcomes_for_games(
    games_meta: list[dict[str, str]],
    *,
    fetch_fn: Any = fetch_json_https,
) -> tuple[dict[str, GameOutcome], list[dict[str, Any]]]:
    """Fetch finalized NBA or NCAA D1 (`NCAAM` / `NCAAW`) winners and verify outcomes fail-closed.

    - NBA games cross-verify ESPN Scoreboard against Polymarket Gamma Moneyline resolution.
    - NCAA D1 Men's (`NCAAM`) and Women's (`NCAAW`) games resolve official finalized Division I
      outcomes from ESPN (`groups=50`), failing closed on postponed/cancelled/forfeited/unsettled games.
    """
    ncaa_by_league: dict[str, list[dict[str, str]]] = {}
    nba_games_meta: list[dict[str, str]] = []
    for g in games_meta:
        lg = str(g.get("league") or "NBA").strip().upper()
        if lg in ("NCAAM", "NCAAW"):
            ncaa_by_league.setdefault(lg, []).append(g)
        else:
            nba_games_meta.append(g)

    resolved: dict[str, GameOutcome] = {}
    issues: list[dict[str, Any]] = []

    if ncaa_by_league:
        from .ncaa import (
            fetch_espn_ncaa_schedule_window,
            get_ncaa_league_spec,
            resolve_ncaa_outcomes_from_schedule_games,
            shift_iso_date,
        )

        for lg, lg_games in sorted(ncaa_by_league.items()):
            lg_spec = get_ncaa_league_spec(lg)
            lg_dates_set: set[str] = set()
            for g in lg_games:
                for d in (g.get("date_iso"), g.get("date_utc")):
                    if isinstance(d, str) and d and d != "0000-00-00":
                        lg_dates_set.add(d)
                obs_dates = g.get("observed_slate_dates")
                if isinstance(obs_dates, (list, tuple, set)):
                    for d in obs_dates:
                        if isinstance(d, str) and d and d != "0000-00-00":
                            lg_dates_set.add(d)
            lg_dates = sorted(lg_dates_set)
            if not lg_dates:
                continue
            try:
                _, sched_games = fetch_espn_ncaa_schedule_window(
                    lg_spec.league,
                    shift_iso_date(lg_dates[0], -1),
                    shift_iso_date(lg_dates[-1], 1),
                    fetch_fn=fetch_fn,
                )
            except Exception as exc:
                issues.append({"league": lg_spec.league, "reason": f"espn_fetch_failed:{exc}"})
                continue
            lg_res, lg_issues = resolve_ncaa_outcomes_from_schedule_games(
                lg_games, sched_games, spec=lg_spec
            )
            resolved.update(lg_res)
            issues.extend(lg_issues)

    if not nba_games_meta:
        return resolved, issues

    dates = sorted({g["date_iso"] for g in nba_games_meta if g.get("date_iso")})
    espn_by_date_pair: dict[tuple[str, str, str], dict[str, Any]] = {}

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

    seen_slugs: set[str] = set()
    for g in nba_games_meta:
        slug = g["poly_slug"]
        if slug in seen_slugs:
            continue
        seen_slugs.add(slug)
        date_iso = g["date_iso"]
        away = normalize_espn_team_abbr(g["away_team"])
        home = normalize_espn_team_abbr(g["home_team"])
        espn_rec = espn_by_date_pair.get((date_iso, away, home))

        poly_winner: str | None = None
        poly_closed_ms: int | None = None
        gamma_failed = False
        try:
            gamma = fetch_fn(
                f"https://gamma-api.polymarket.com/events?slug={urllib.parse.quote(slug)}"
            )
            if isinstance(gamma, list) and gamma:
                poly_winner, poly_closed_ms = parse_polymarket_gamma_resolution(gamma[0])
        except Exception as exc:
            gamma_failed = True
            issues.append({"poly_slug": slug, "reason": f"gamma_fetch_failed:{exc}"})

        if espn_rec is None and poly_winner is None:
            if not gamma_failed:
                issues.append({"poly_slug": slug, "reason": "not_yet_settled"})
            continue
        if espn_rec is None:
            issues.append({"poly_slug": slug, "reason": "espn_final_unverified"})
            continue
        if poly_winner is None:
            if not gamma_failed:
                issues.append({"poly_slug": slug, "reason": "polymarket_final_unverified"})
            continue
        if espn_rec["winner"] != poly_winner:
            issues.append(
                {
                    "poly_slug": slug,
                    "reason": (
                        f"venue_winner_disagreement:espn={espn_rec['winner']}!=poly={poly_winner}"
                    ),
                }
            )
            continue

        resolved[slug] = GameOutcome(
            poly_slug=slug,
            date_iso=date_iso,
            away_team=away,
            home_team=home,
            winner_team=espn_rec["winner"],
            away_score=espn_rec["away_score"],
            home_score=espn_rec["home_score"],
            settled_utc_ms=poly_closed_ms,
            espn_verified=True,
            poly_verified=True,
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
    team = _normalize_sport_team_id(str(position["team"]))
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


def _is_finite_open_unit_prob(val: Any) -> bool:
    return (
        isinstance(val, (int, float))
        and not isinstance(val, bool)
        and math.isfinite(float(val))
        and 0.0 < float(val) < 1.0
    )


def _infer_ncaa_league_from_row(g: dict[str, Any], *, default_league: str = "") -> str | None:
    lg = str(g.get("league") or default_league or "").strip().upper()
    if lg in ("NCAAM", "NCAAW"):
        return lg
    gid = str(g.get("game_id") or "").strip().lower()
    if gid.startswith("ncaam:espn:"):
        return "NCAAM"
    if gid.startswith("ncaaw:espn:"):
        return "NCAAW"
    return None


def _is_valid_pregame_forecast_row(
    g: dict[str, Any],
    *,
    default_league: str = "",
) -> bool:
    """Shared strict pre-game forecast validator across `settlement.py` and `ncaa.py`.

    1. Requires `clock_window == "pre_game_safe"` and a non-empty string `poly_slug`.
    2. Whenever `known_at_utc_ms` or `tipoff_utc_ms` is present (and mandatorily on all
       NCAA rows), requires both to be `int` (not `bool`) with `0 < known_at_utc_ms < tipoff_utc_ms`.
    3. On NCAA rows (`NCAAM` / `NCAAW` or `ncaam:espn:*` / `ncaaw:espn:*`), requires a valid
       finite probability in `(0, 1)` on `fair_prob_l2` / `predicted_away_win_prob` (rejecting
       `None`, `NaN`, `Inf`, `<= 0`, or `>= 1`).
    4. Preserves 100% backward compatibility for legacy NBA rows that omit `known_at_utc_ms`
       and `tipoff_utc_ms`.
    """
    if not isinstance(g, dict):
        return False
    if g.get("clock_window") != "pre_game_safe":
        return False
    slug = g.get("poly_slug")
    if not isinstance(slug, str) or not slug.strip():
        return False

    ncaa_league = _infer_ncaa_league_from_row(g, default_league=default_league)
    is_ncaa = ncaa_league is not None
    known_ms = g.get("known_at_utc_ms")
    tip_ms = g.get("tipoff_utc_ms")
    if is_ncaa or known_ms is not None or tip_ms is not None:
        if (
            not isinstance(known_ms, int)
            or isinstance(known_ms, bool)
            or not isinstance(tip_ms, int)
            or isinstance(tip_ms, bool)
        ):
            return False
        if not (0 < known_ms < tip_ms):
            return False

    if is_ncaa:
        away_rep = g.get("away_report")
        rep_prob = away_rep.get("fair_prob_l2") if isinstance(away_rep, dict) else None
        top_prob = g.get("predicted_away_win_prob")
        effective_prob = rep_prob if rep_prob is not None else top_prob
        if not _is_finite_open_unit_prob(effective_prob):
            return False
        if "away_report" in g:
            if not isinstance(away_rep, dict) or not _is_finite_open_unit_prob(
                away_rep.get("fair_prob_l2")
            ):
                return False
        if "predicted_away_win_prob" in g and not _is_finite_open_unit_prob(top_prob):
            return False

    return True


def _is_ncaa_outcome(outcome: GameOutcome) -> bool:
    if str(outcome.away_team).startswith(("NCAAM:", "NCAAW:")) or str(
        outcome.home_team
    ).startswith(("NCAAM:", "NCAAW:")):
        return True
    gid = str(outcome.game_id or "").strip().lower()
    if gid.startswith(("ncaam:espn:", "ncaaw:espn:")):
        return True
    return str(outcome.poly_slug).strip().lower().startswith(("ncaam-", "ncaaw-"))


def _validate_authoritative_tipoff_for_row(
    prediction_row: dict[str, Any],
    outcome: GameOutcome,
    *,
    default_league: str = "",
) -> str | None:
    """Validate pre-game `known_at_utc_ms` against BOTH scheduled and authoritative final tipoff.

    Returns `None` when valid, or an explicit structured issue reason string:
      - `"game_id_mismatch"` if both prediction and outcome carry conflicting canonical `game_id`s.
      - `"missing_authoritative_tipoff"` on NCAA rows/outcomes lacking a positive integer
        `outcome.authoritative_tipoff_utc_ms` (fail-closed, zero silent fallback).
      - `"prediction_not_before_scheduled_tipoff"` if `known_at_utc_ms >= tipoff_utc_ms`.
      - `"prediction_not_before_authoritative_tipoff"` if `known_at_utc_ms >= authoritative_tipoff_utc_ms`
        (covers both early tipoff and equal tipoff!).
    Preserves 100% backward compatibility for NBA outcomes where `authoritative_tipoff_utc_ms` is `None`.
    """
    pred_gid = str(prediction_row.get("game_id") or "").strip()
    out_gid = str(outcome.game_id or "").strip()
    if pred_gid and out_gid and pred_gid != out_gid:
        return "game_id_mismatch"

    is_ncaa = (
        _infer_ncaa_league_from_row(prediction_row, default_league=default_league) is not None
        or _is_ncaa_outcome(outcome)
    )
    auth_tip_ms = outcome.authoritative_tipoff_utc_ms
    known_ms = prediction_row.get("known_at_utc_ms")
    pred_tip_ms = prediction_row.get("tipoff_utc_ms")

    if is_ncaa:
        if (
            not isinstance(auth_tip_ms, int)
            or isinstance(auth_tip_ms, bool)
            or auth_tip_ms <= 0
        ):
            return "missing_authoritative_tipoff"
        if (
            not isinstance(known_ms, int)
            or isinstance(known_ms, bool)
            or not isinstance(pred_tip_ms, int)
            or isinstance(pred_tip_ms, bool)
            or not (0 < known_ms < pred_tip_ms)
        ):
            return "prediction_not_before_scheduled_tipoff"
        if known_ms >= auth_tip_ms:
            return "prediction_not_before_authoritative_tipoff"
        return None

    # NBA / non-NCAA path: 100% backward-compatible when `authoritative_tipoff_utc_ms` is omitted;
    # still enforces strict inequality whenever both timestamps are present.
    if auth_tip_ms is not None:
        if isinstance(auth_tip_ms, bool) or not isinstance(auth_tip_ms, int) or auth_tip_ms <= 0:
            return "missing_authoritative_tipoff"
        if isinstance(known_ms, int) and not isinstance(known_ms, bool) and known_ms >= auth_tip_ms:
            return "prediction_not_before_authoritative_tipoff"
    return None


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
        "zero_fit_elo_prob": [],
        "poly_mid": [],
        "kalshi_mid": [],
        "sportsbook_prob": [],
        "bpi_prob": [],
    }
    matched_games = 0
    paired_l2: list[tuple[float, float]] = []
    paired_poly: list[tuple[float, float]] = []
    for slug, game_report in sorted(latest_pregame_by_slug.items()):
        if not isinstance(game_report, dict):
            continue
        candidate_row = (
            game_report
            if ("clock_window" in game_report and "poly_slug" in game_report)
            else {
                **game_report,
                "clock_window": game_report.get("clock_window", "pre_game_safe"),
                "poly_slug": game_report.get("poly_slug", slug),
            }
        )
        if not _is_valid_pregame_forecast_row(candidate_row):
            continue
        outcome = outcomes.get(slug)
        if outcome is None or outcome.status != "final":
            continue
        if _validate_authoritative_tipoff_for_row(candidate_row, outcome) is not None:
            continue
        away_rep = game_report.get("away_report") or {}
        away_team = _normalize_sport_team_id(str(game_report.get("away_team", "")))
        if not away_team:
            continue
        y_away = 1.0 if outcome.winner_team == away_team else 0.0
        matched_games += 1
        is_ncaa = _infer_ncaa_league_from_row(game_report) is not None
        for key in series:
            val = away_rep.get(key)
            if isinstance(val, (int, float)) and not isinstance(val, bool):
                fval = float(val)
                valid_entry = (
                    (math.isfinite(fval) and 0.0 < fval < 1.0)
                    if is_ncaa
                    else is_valid_prob(fval)
                )
                if valid_entry:
                    series[key].append((fval, y_away))
        l2_raw = away_rep.get("fair_prob_l2")
        poly_raw = away_rep.get("poly_mid")
        if (
            isinstance(l2_raw, (int, float))
            and isinstance(poly_raw, (int, float))
            and is_valid_prob(float(l2_raw))
            and is_valid_prob(float(poly_raw))
        ):
            paired_l2.append((float(l2_raw), y_away))
            paired_poly.append((float(poly_raw), y_away))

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

    summary["paired_l2_vs_poly_n"] = len(paired_l2)
    if paired_l2:
        b_model = sum(_brier(p, y) for p, y in paired_l2) / len(paired_l2)
        b_poly = sum(_brier(p, y) for p, y in paired_poly) / len(paired_poly)
        summary["paired_l2_brier"] = round(b_model, 6)
        summary["paired_poly_brier"] = round(b_poly, 6)
        summary["brier_skill_vs_poly"] = (
            round(1.0 - (b_model / b_poly), 6) if b_poly > 0 else None
        )
    else:
        summary["paired_l2_brier"] = None
        summary["paired_poly_brier"] = None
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

    latest_frame_sha = frames[-1]["frame_sha256"]
    ledger_frame_sha = ledger.get("last_applied_frame_sha256")
    if ledger_frame_sha != latest_frame_sha:
        raise ValueError(
            "shadow_ledger.json last_applied_frame_sha256 does not match verified "
            f"snapshots.jsonl tail: ledger={ledger_frame_sha}, snapshots={latest_frame_sha}"
        )

    # Reject mixed live/replay clock modes across frames in a single state_dir.
    observed_clock_modes = {str(f["clock_mode"]) for f in frames if f.get("clock_mode")}
    observed_replay_flags = {
        bool(f["is_replay"]) for f in frames if f.get("is_replay") is not None
    }
    if len(observed_clock_modes) > 1 or len(observed_replay_flags) > 1:
        raise ValueError(
            f"Mixed live/replay clock modes detected in {snapshots_path}: "
            f"clock_modes={sorted(observed_clock_modes)}, is_replay={sorted(observed_replay_flags)}"
        )

    # Collect latest valid `pre_game_safe` game report per canonical game_id / slug for Brier attribution.
    latest_pregame_by_slug: dict[str, dict[str, Any]] = {}
    pregame_slug_by_game_id: dict[str, str] = {}
    for frame in frames:
        frame_league = str(frame.get("league") or "").strip()
        for g in frame.get("games") or []:
            if _is_valid_pregame_forecast_row(g, default_league=frame_league):
                slug_str = str(g["poly_slug"]).strip()
                gid_str = str(g.get("game_id") or "").strip()
                if gid_str:
                    prior_slug = pregame_slug_by_game_id.get(gid_str)
                    if prior_slug and prior_slug != slug_str:
                        latest_pregame_by_slug.pop(prior_slug, None)
                    pregame_slug_by_game_id[gid_str] = slug_str
                row = dict(g)
                if frame_league and not row.get("league"):
                    row["league"] = frame_league
                latest_pregame_by_slug[slug_str] = row

    filled_positions = list(ledger.get("filled_positions") or [])
    filled_positions.sort(key=lambda p: (int(p.get("filled_utc_ms", 0)), str(p.get("quote_key", ""))))

    settled_positions: list[dict[str, Any]] = []
    unsettled_positions: list[dict[str, Any]] = []
    by_mode: dict[str, dict[str, float | int]] = {}
    settled_by_game: dict[str, dict[str, Any]] = {}

    raw_final_outcomes = {
        slug: out
        for slug, out in outcomes.items()
        if out.status == "final" and out.winner_team in (out.away_team, out.home_team)
    }
    combined_issues: list[dict[str, Any]] = list(unresolved_issues or [])
    recorded_issue_keys: set[tuple[str, str]] = {
        (str(item.get("poly_slug") or ""), str(item.get("reason") or ""))
        for item in combined_issues
        if isinstance(item, dict)
    }
    final_outcomes: dict[str, GameOutcome] = {}
    for slug, out in sorted(raw_final_outcomes.items()):
        pred_row = latest_pregame_by_slug.get(slug)
        if pred_row is not None:
            tip_err = _validate_authoritative_tipoff_for_row(pred_row, out)
            if tip_err is not None:
                key = (slug, tip_err)
                if key not in recorded_issue_keys:
                    issue_entry: dict[str, Any] = {
                        "poly_slug": slug,
                        "game_id": str(pred_row.get("game_id") or out.game_id or ""),
                        "reason": tip_err,
                    }
                    if pred_row.get("known_at_utc_ms") is not None:
                        issue_entry["known_at_utc_ms"] = pred_row.get("known_at_utc_ms")
                    if pred_row.get("tipoff_utc_ms") is not None:
                        issue_entry["scheduled_tipoff_utc_ms"] = pred_row.get("tipoff_utc_ms")
                    issue_entry["authoritative_tipoff_utc_ms"] = out.authoritative_tipoff_utc_ms
                    combined_issues.append(issue_entry)
                    recorded_issue_keys.add(key)
                continue
        elif _is_ncaa_outcome(out):
            if (
                not isinstance(out.authoritative_tipoff_utc_ms, int)
                or isinstance(out.authoritative_tipoff_utc_ms, bool)
                or out.authoritative_tipoff_utc_ms <= 0
            ):
                key = (slug, "missing_authoritative_tipoff")
                if key not in recorded_issue_keys:
                    combined_issues.append(
                        {
                            "poly_slug": slug,
                            "game_id": str(out.game_id or ""),
                            "authoritative_tipoff_utc_ms": out.authoritative_tipoff_utc_ms,
                            "reason": "missing_authoritative_tipoff",
                        }
                    )
                    recorded_issue_keys.add(key)
                continue
        final_outcomes[slug] = out

    for pos in filled_positions:
        slug = str(pos.get("poly_slug", ""))
        outcome = final_outcomes.get(slug)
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

        event_agg = settled_by_game.setdefault(
            slug,
            {
                "poly_slug": slug,
                "date_iso": outcome.date_iso,
                "winner_team": outcome.winner_team,
                "settled_utc_ms": outcome.settled_utc_ms,
                "position_count": 0,
                "notional_usd": 0.0,
                "fee_usd": 0.0,
                "realized_pnl_usd": 0.0,
            },
        )
        event_agg["position_count"] = int(event_agg["position_count"]) + 1
        event_agg["notional_usd"] = round(
            float(event_agg["notional_usd"]) + float(settled["notional_usd"]), 4
        )
        event_agg["fee_usd"] = round(
            float(event_agg["fee_usd"]) + float(settled["fee_usd"]), 4
        )
        event_agg["realized_pnl_usd"] = round(
            float(event_agg["realized_pnl_usd"]) + float(settled["realized_pnl_usd"]), 4
        )

    total_notional = round(sum(float(p["notional_usd"]) for p in settled_positions), 4)
    total_fees = round(sum(float(p["fee_usd"]) for p in settled_positions), 4)
    total_pnl = round(sum(float(p["realized_pnl_usd"]) for p in settled_positions), 4)
    wins = sum(1 for p in settled_positions if p["won"])
    settled_count = len(settled_positions)

    # Aggregate realized NAV and drawdown strictly by game settlement event.
    # If any settled game lacks a verified `settled_utc_ms`, refuse to fabricate
    # settlement-time drawdown from fill order (fail closed -> `max_drawdown_pct: None`).
    game_events = list(settled_by_game.values())
    all_have_settlement_time = all(ev["settled_utc_ms"] is not None for ev in game_events)
    if all_have_settlement_time:
        game_events.sort(key=lambda ev: (int(ev["settled_utc_ms"]), str(ev["poly_slug"])))
        nav = cfg.reference_capital_usd
        peak_nav = nav
        max_drawdown_pct: float | None = 0.0
        equity_curve: list[dict[str, Any]] = [
            {"step": 0, "nav_usd": round(nav, 4), "drawdown_pct": 0.0}
        ]
        for idx, ev in enumerate(game_events, start=1):
            nav += float(ev["realized_pnl_usd"])
            if nav > peak_nav:
                peak_nav = nav
            dd_pct = ((peak_nav - nav) / peak_nav) * 100.0 if peak_nav > 0 else 0.0
            assert max_drawdown_pct is not None
            if dd_pct > max_drawdown_pct:
                max_drawdown_pct = dd_pct
            equity_curve.append(
                {
                    "step": idx,
                    "poly_slug": ev["poly_slug"],
                    "settled_utc_ms": ev["settled_utc_ms"],
                    "position_count": ev["position_count"],
                    "realized_pnl_usd": ev["realized_pnl_usd"],
                    "nav_usd": round(nav, 4),
                    "drawdown_pct": round(dd_pct, 4),
                }
            )
        equity_curve_order = "settled_utc_ms"
    else:
        game_events.sort(key=lambda ev: (str(ev["date_iso"]), str(ev["poly_slug"])))
        nav = round(cfg.reference_capital_usd + total_pnl, 4)
        max_drawdown_pct = None
        equity_curve = []
        equity_curve_order = "unavailable_missing_settled_utc_ms"

    cancel_reasons: dict[str, int] = {}
    for ev in ledger.get("canceled_quotes") or []:
        reason = str(ev.get("reason", "unknown"))
        cancel_reasons[reason] = cancel_reasons.get(reason, 0) + 1

    forecast = compute_forecast_metrics(latest_pregame_by_slug, final_outcomes)

    report_body = {
        "schema_version": "monday.nba_shadow_settlement_report.v1",
        "execution_mode": cfg.execution_mode,
        "data_fidelity": "RECORDED_L2_SHADOW_REPLAY",
        "frame_count": len(frames),
        "latest_frame_sha256": latest_frame_sha,
        "reference_capital_usd": cfg.reference_capital_usd,
        "ending_nav_usd": round(nav, 4),
        "settled_trade_count": settled_count,
        "settled_game_count": len(game_events),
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
        "max_drawdown_pct": round(max_drawdown_pct, 4) if max_drawdown_pct is not None else None,
        "equity_curve_order": equity_curve_order,
        "by_fill_mode": by_mode,
        "cancel_reason_counts": cancel_reasons,
        "forecast_metrics": forecast,
        "game_settlement_events": game_events,
        "settled_positions": settled_positions,
        "unsettled_positions": unsettled_positions,
        "unresolved_outcome_issues": combined_issues,
        "equity_curve": equity_curve,
    }
    report_body["report_sha256"] = sha256_jcs_value(report_body)
    return report_body


def extract_games_meta_from_state_dir(state_dir: Path) -> list[dict[str, Any]]:
    frames = verify_and_load_snapshots(state_dir / "snapshots.jsonl")
    by_slug: dict[str, dict[str, Any]] = {}
    slug_by_game_id: dict[str, str] = {}
    observed_ncaa_dates: dict[str, set[str]] = {}

    def _record_ncaa_date(lg: str, raw_date: Any) -> None:
        if isinstance(raw_date, str) and raw_date and raw_date != "0000-00-00":
            observed_ncaa_dates.setdefault(lg, set()).add(raw_date)

    for frame in frames:
        frame_league = str(frame.get("league") or "").strip()
        frame_ncaa_lg = (
            frame_league.upper() if frame_league.upper() in ("NCAAM", "NCAAW") else None
        )
        if frame_ncaa_lg is not None:
            _record_ncaa_date(frame_ncaa_lg, frame.get("date_iso"))

        for sk in frame.get("skipped_games") or []:
            if not isinstance(sk, dict):
                continue
            sk_ncaa_lg = _infer_ncaa_league_from_row(sk, default_league=frame_league)
            if sk_ncaa_lg is not None:
                _record_ncaa_date(sk_ncaa_lg, sk.get("date_iso"))
                _record_ncaa_date(sk_ncaa_lg, sk.get("date_utc"))

        for g in frame.get("games") or []:
            if not isinstance(g, dict):
                continue
            ncaa_lg = _infer_ncaa_league_from_row(g, default_league=frame_league)
            if ncaa_lg is not None:
                _record_ncaa_date(ncaa_lg, frame.get("date_iso"))
                _record_ncaa_date(ncaa_lg, g.get("date_iso"))
                _record_ncaa_date(ncaa_lg, g.get("date_utc"))
                if not _is_valid_pregame_forecast_row(g, default_league=frame_league):
                    continue

            slug = g.get("poly_slug")
            if not isinstance(slug, str) or not slug.strip():
                continue
            slug_str = slug.strip()
            gid_str = str(g.get("game_id") or "").strip()
            if gid_str:
                prior_slug = slug_by_game_id.get(gid_str)
                if prior_slug and prior_slug != slug_str:
                    by_slug.pop(prior_slug, None)
                slug_by_game_id[gid_str] = slug_str
            elif slug_str in by_slug:
                continue
            meta: dict[str, Any] = {
                "poly_slug": slug_str,
                "date_iso": str(g.get("date_iso", frame.get("date_iso", ""))),
                "away_team": str(g.get("away_team", "")),
                "home_team": str(g.get("home_team", "")),
            }
            league = ncaa_lg or str(g.get("league") or frame_league).strip()
            if league:
                meta["league"] = league
            if gid_str:
                meta["game_id"] = gid_str
            if g.get("espn_event_id"):
                meta["espn_event_id"] = str(g["espn_event_id"])
            if g.get("date_utc"):
                meta["date_utc"] = str(g["date_utc"])
            if isinstance(g.get("known_at_utc_ms"), int) and not isinstance(
                g.get("known_at_utc_ms"), bool
            ):
                meta["known_at_utc_ms"] = int(g["known_at_utc_ms"])
            if isinstance(g.get("tipoff_utc_ms"), int) and not isinstance(
                g.get("tipoff_utc_ms"), bool
            ):
                meta["tipoff_utc_ms"] = int(g["tipoff_utc_ms"])
            if g.get("known_at_utc"):
                meta["known_at_utc"] = str(g["known_at_utc"])
            if g.get("tipoff_utc"):
                meta["tipoff_utc"] = str(g["tipoff_utc"])
            by_slug[slug_str] = meta

    for meta in by_slug.values():
        lg_upper = str(meta.get("league") or "").strip().upper()
        if lg_upper in ("NCAAM", "NCAAW") and lg_upper in observed_ncaa_dates:
            meta["observed_slate_dates"] = sorted(observed_ncaa_dates[lg_upper])

    return list(by_slug.values())


def write_json_canonical(path: Path, payload: Any) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_suffix(path.suffix + ".tmp")
    tmp.write_text(json.dumps(payload, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    tmp.replace(path)
