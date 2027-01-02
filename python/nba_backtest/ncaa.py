"""NCAA Division I Men's (`NCAAM`) and Women's (`NCAAW`) Basketball Prediction Pipeline.

Integrates NCAA Division I Men's and Women's Basketball into Monday's existing sports
prediction, RFC-8785 JCS SHA-256 hash-chained `snapshots.jsonl` + `shadow_ledger.json`
output channel, `settle` historical outcome backfill/reconciliation path, and local
Research ETL snapshots (`SHADOW_ONLY_ZERO_REAL_MONEY`, `executable = false`).

Key Engineering Invariants:
  1. Strict Men's (`NCAAM`) vs Women's (`NCAAW`) isolation:
     - League-scoped canonical team IDs (`NCAAM:<espn_id>` vs `NCAAW:<espn_id>`) and
       canonical game IDs (`ncaam:espn:<event_id>` vs `ncaaw:espn:<event_id>`).
     - Separate D1 team registries, rating tables, schedule/margin histories, and
       walk-forward L2 logistic calibration models; cross-league lookups fail closed.
  2. Venue, Neutral-Site, Status & Timezone Hygiene:
     - Requires explicit ISO-8601 timezone offsets and normalizes all timestamps to UTC
       (`tipoff_utc`, `tipoff_utc_ms`, plus `America/New_York` slate date).
     - Enforces `effective_home_adv_elo = 0.0` and antisymmetric zero-intercept neutral
       features whenever `neutral_site == True` so `P(A vs B | neutral) = 1 - P(B vs A | neutral)`.
     - Classifies `postponed`, `cancelled`, `forfeited`, `rescheduled`, `suspended`,
       `tbd_unscheduled`, `in_progress`, `scheduled`, and `final` explicitly before
       checking ESPN's generic `state == "post"` flag.
     - Deterministic deduplication by `(league, espn_event_id)` across multi-day windows
       and idempotent re-runs on `--state-dir`.
  3. Zero Outcome Leakage & Explicit Skip on Missing Data:
     - Hard `known_at_utc_ms < tipoff_utc_ms` pre-game guard.
     - Historical completed games enter team features and calibration training ONLY when
       `available_at_utc_ms <= known_at_utc_ms` (verified `settled_utc_ms` or conservative
       `tipoff_utc_ms + 4h`), preventing overlapping same-day games from leaking scores.
     - Non-D1 opponents and teams with `< min_prior_d1_games` settled prior D1 games are
       explicitly skipped with structured reasons — NEVER emitting fabricated 50/50 defaults.
"""

from __future__ import annotations

import concurrent.futures
import datetime as dt
import json
import math
import os
import re
import stat
import sys
import time
import unicodedata
from collections import Counter, defaultdict, deque
from collections.abc import Iterator
from contextlib import contextmanager, suppress
from dataclasses import asdict, dataclass
from pathlib import Path
from typing import Any
from zoneinfo import ZoneInfo

from .alpha_study import _fit_l2_logistic_residual
from .settlement import (
    GameOutcome,
    _build_outcomes_by_game_id,
    _is_valid_pregame_forecast_row,
    _lookup_outcome_for_prediction_row,
    _validate_outcome_for_prediction_row,
    fetch_json_https,
    settle_shadow_state_dir,
    verify_and_load_snapshots,
    write_json_canonical,
)
from .spec import (
    EXECUTION_MODE,
    NbaBacktestSpec,
    canonical_jcs_string,
    devig_two_way_moneylines,
    is_valid_prob,
    logit,
    sha256_jcs_value,
    sigmoid,
)

NCAA_SNAPSHOT_SPEC_VERSION = "monday.ncaa_d1_basketball.v1"
NCAA_PREDICTION_REPORT_SCHEMA = "monday.ncaa_d1_prediction_report.v1"
NCAA_BACKFILL_REPORT_SCHEMA = "monday.ncaa_d1_outcome_backfill_report.v1"
NCAA_BACKTEST_REPORT_SCHEMA = "monday.ncaa_d1_walkforward_backtest_report.v1"
NCAA_MONDAY_V3_PROJECTION_SCHEMA = "monday.ncaa_research_etl_snapshot.v1"

US_EASTERN_TZ = ZoneInfo("America/New_York")
_SLUG_CLEAN_RE = re.compile(r"[^a-z0-9]+")

FORBIDDEN_LIVE_SHADOW_SOURCES = frozenset(
    {
        "ExecutionReceiptSource",
        "PortfolioSource",
        "MarginAccountSource",
        "BalanceSource",
        "TradingMandateSource",
        "ExecutionTelemetrySource",
    }
)


@dataclass(frozen=True)
class NcaaLeagueSpec:
    league: str
    division: str
    espn_sport_slug: str
    espn_d1_group_id: str
    polymarket_sport_slug: str
    polymarket_series_id: str
    kalshi_series_ticker: str
    regulation_periods: int
    period_minutes: int
    elo_base: float
    elo_home_adv: float
    elo_scale: float
    elo_k_base: float
    mov_cap_pts: float
    elo_pts_per_point: float
    b2b_logit_penalty: float
    rest_logit_per_day: float
    min_prior_d1_games: int
    min_calibration_train_games: int
    l2_ridge_lambda: float
    historical_completion_buffer_secs: int
    tipoff_freeze_seconds: int
    prior_season_carryover_weight: float
    model_id: str
    model_version: str
    execution_mode: str = EXECUTION_MODE
    spec_version: str = NCAA_SNAPSHOT_SPEC_VERSION

    def validate(self) -> None:
        if self.league not in ("NCAAM", "NCAAW"):
            raise ValueError(f"Unsupported NCAA league '{self.league}': expected NCAAM or NCAAW")
        if self.execution_mode != EXECUTION_MODE:
            raise ValueError(
                f"Invalid execution_mode '{self.execution_mode}': expected '{EXECUTION_MODE}'"
            )
        if self.regulation_periods not in (2, 4) or self.period_minutes <= 0:
            raise ValueError("Invalid NCAA regulation period structure")
        if self.elo_home_adv < 0.0 or self.elo_scale <= 0.0 or self.elo_k_base <= 0.0:
            raise ValueError("Invalid NCAA Elo hyperparameters")
        if self.min_prior_d1_games < 1:
            raise ValueError("min_prior_d1_games must be >= 1 to prevent cold-start defaults")
        if self.historical_completion_buffer_secs < 7200:
            raise ValueError("historical_completion_buffer_secs must be >= 7200s (2h)")

    def to_dict(self) -> dict[str, Any]:
        return asdict(self)

    def sha256(self) -> str:
        return sha256_jcs_value(self.to_dict())


NCAAM_SPEC = NcaaLeagueSpec(
    league="NCAAM",
    division="NCAA_D1_MENS_BASKETBALL",
    espn_sport_slug="mens-college-basketball",
    espn_d1_group_id="50",
    polymarket_sport_slug="cbb",
    polymarket_series_id="10470",
    kalshi_series_ticker="KXNCAAMBGAME",
    regulation_periods=2,
    period_minutes=20,
    elo_base=1500.0,
    elo_home_adv=85.0,
    elo_scale=400.0,
    elo_k_base=24.0,
    mov_cap_pts=28.0,
    elo_pts_per_point=24.0,
    b2b_logit_penalty=0.06,
    rest_logit_per_day=0.015,
    min_prior_d1_games=3,
    min_calibration_train_games=120,
    l2_ridge_lambda=12.0,
    historical_completion_buffer_secs=4 * 3600,
    tipoff_freeze_seconds=180,
    prior_season_carryover_weight=0.65,
    model_id="monday.ncaam_d1_pregame_pit_l2.v1",
    model_version="1.0.0",
)

NCAAW_SPEC = NcaaLeagueSpec(
    league="NCAAW",
    division="NCAA_D1_WOMENS_BASKETBALL",
    espn_sport_slug="womens-college-basketball",
    espn_d1_group_id="50",
    polymarket_sport_slug="cwbb",
    polymarket_series_id="10471",
    kalshi_series_ticker="KXNCAAWBGAME",
    regulation_periods=4,
    period_minutes=10,
    elo_base=1500.0,
    elo_home_adv=75.0,
    elo_scale=440.0,
    elo_k_base=28.0,
    mov_cap_pts=35.0,
    elo_pts_per_point=22.0,
    b2b_logit_penalty=0.05,
    rest_logit_per_day=0.012,
    min_prior_d1_games=3,
    min_calibration_train_games=120,
    l2_ridge_lambda=12.0,
    historical_completion_buffer_secs=4 * 3600,
    tipoff_freeze_seconds=180,
    prior_season_carryover_weight=0.65,
    model_id="monday.ncaaw_d1_pregame_pit_l2.v1",
    model_version="1.0.0",
)


def get_ncaa_league_spec(league: str) -> NcaaLeagueSpec:
    norm = str(league or "").strip().upper()
    if norm in ("NCAAM", "MENS", "NCAAB_M", "CBB"):
        NCAAM_SPEC.validate()
        return NCAAM_SPEC
    if norm in ("NCAAW", "WOMENS", "NCAAB_W", "CWBB"):
        NCAAW_SPEC.validate()
        return NCAAW_SPEC
    raise ValueError(f"Unsupported NCAA league '{league}': expected 'NCAAM' or 'NCAAW'")


def make_canonical_ncaa_team_id(league: str, espn_team_id: str) -> str:
    spec = get_ncaa_league_spec(league)
    tid = str(espn_team_id or "").strip()
    if not tid or not tid.isdigit() or int(tid) <= 0:
        raise ValueError(f"Invalid ESPN numeric team_id '{espn_team_id}' for {spec.league}")
    return f"{spec.league}:{tid}"


def make_canonical_ncaa_game_id(league: str, espn_event_id: str) -> str:
    spec = get_ncaa_league_spec(league)
    eid = str(espn_event_id or "").strip()
    if not eid or not eid.isdigit() or int(eid) <= 0:
        raise ValueError(f"Invalid ESPN numeric event_id '{espn_event_id}' for {spec.league}")
    return f"{spec.league.lower()}:espn:{eid}"


def _slug_token(raw: str, fallback: str = "team") -> str:
    cleaned = _SLUG_CLEAN_RE.sub("", str(raw or "").strip().lower())
    return cleaned[:16] if cleaned else fallback


def make_canonical_ncaa_event_slug(
    league: str,
    away_abbr: str,
    home_abbr: str,
    slate_date_iso: str,
    espn_event_id: str,
) -> str:
    spec = get_ncaa_league_spec(league)
    eid = str(espn_event_id or "").strip()
    if not eid:
        raise ValueError("espn_event_id is required for canonical NCAA event slug")
    a_tok = _slug_token(away_abbr, "away")
    h_tok = _slug_token(home_abbr, "home")
    return f"{spec.league.lower()}-{a_tok}-{h_tok}-{slate_date_iso}-{eid}"


def parse_iso_utc_strict(raw: str | None) -> dt.datetime | None:
    """Parse an ISO-8601 timestamp requiring an explicit timezone offset, normalized to UTC."""
    if not isinstance(raw, str):
        return None
    text = raw.strip()
    if not text:
        return None
    if text.endswith(("Z", "z")):
        text = text[:-1] + "+00:00"
    elif re.search(r"[+-]\d{2}$", text):
        # ESPN frequently emits short hour-only offsets like `2026-12-21T19:00-05` or `2026-12-22T00:00Z`
        text = text + ":00"
    elif re.search(r"[+-]\d{4}$", text):
        text = text[:-2] + ":" + text[-2:]
    try:
        parsed = dt.datetime.fromisoformat(text)
    except ValueError:
        return None
    if parsed.tzinfo is None or parsed.utcoffset() is None:
        return None
    return parsed.astimezone(dt.timezone.utc)


def format_utc_iso(utc_ms: int) -> str:
    dt_obj = dt.datetime.fromtimestamp(utc_ms / 1000.0, tz=dt.timezone.utc)
    if utc_ms % 1000 == 0:
        return dt_obj.strftime("%Y-%m-%dT%H:%M:%SZ")
    return dt_obj.isoformat(timespec="milliseconds").replace("+00:00", "Z")


def utc_ms_to_eastern_slate_date(utc_ms: int) -> str:
    """Map UTC epoch ms to ESPN US basketball broadcast slate date (`04:00 America/New_York` rollover)."""
    dt_utc = dt.datetime.fromtimestamp(utc_ms / 1000.0, tz=dt.timezone.utc)
    return (dt_utc.astimezone(US_EASTERN_TZ) - dt.timedelta(hours=4)).date().isoformat()


def shift_iso_date(date_iso: str, delta_days: int) -> str:
    """Shift an ISO `YYYY-MM-DD` date string by `delta_days` calendar days."""
    return (dt.date.fromisoformat(date_iso) + dt.timedelta(days=delta_days)).isoformat()


def iter_iso_dates(start_date: str, end_date: str) -> list[str]:
    start = dt.date.fromisoformat(start_date)
    end = dt.date.fromisoformat(end_date)
    if end < start:
        raise ValueError(f"end_date ({end_date}) must be >= start_date ({start_date})")
    out: list[str] = []
    cur = start
    while cur <= end:
        out.append(cur.isoformat())
        cur += dt.timedelta(days=1)
    return out


@dataclass(frozen=True)
class NcaaTeamRecord:
    canonical_team_id: str
    league: str
    espn_team_id: str
    abbreviation: str
    display_name: str
    short_display_name: str
    location: str
    is_d1: bool = True

    def to_dict(self) -> dict[str, Any]:
        return asdict(self)


class NcaaTeamRegistry:
    """Strictly league-scoped NCAA Division I team registry (`NCAAM` or `NCAAW`)."""

    def __init__(self, league: str, teams: list[NcaaTeamRecord]) -> None:
        self.spec = get_ncaa_league_spec(league)
        self.league = self.spec.league
        self._by_id: dict[str, NcaaTeamRecord] = {}
        for team in teams:
            if team.league != self.league:
                raise ValueError(
                    f"Cross-league team collision blocked: cannot insert {team.league} team "
                    f"'{team.canonical_team_id}' into {self.league} registry"
                )
            expected_id = make_canonical_ncaa_team_id(self.league, team.espn_team_id)
            if team.canonical_team_id != expected_id:
                raise ValueError(
                    f"Invalid canonical_team_id '{team.canonical_team_id}': expected '{expected_id}'"
                )
            self._by_id[team.canonical_team_id] = team

    def __len__(self) -> int:
        return len(self._by_id)

    def assert_league_team_id_format(self, canonical_team_id: str) -> None:
        prefix = f"{self.league}:"
        if not str(canonical_team_id or "").startswith(prefix):
            raise ValueError(
                f"Cross-league team lookup blocked in {self.league} registry: '{canonical_team_id}'"
            )

    def is_verified_d1_team(self, canonical_team_id: str) -> bool:
        self.assert_league_team_id_format(canonical_team_id)
        rec = self._by_id.get(canonical_team_id)
        return bool(rec is not None and rec.is_d1)

    def get(self, canonical_team_id: str) -> NcaaTeamRecord | None:
        self.assert_league_team_id_format(canonical_team_id)
        return self._by_id.get(canonical_team_id)

    def all_teams(self) -> list[NcaaTeamRecord]:
        return [self._by_id[k] for k in sorted(self._by_id)]


def parse_espn_ncaa_teams_payload(league: str, payload: dict[str, Any]) -> NcaaTeamRegistry:
    """Parse ESPN `/apis/site/v2/sports/basketball/<slug>/teams?groups=50` into `NcaaTeamRegistry`."""
    spec = get_ncaa_league_spec(league)
    raw_teams: list[dict[str, Any]] = []
    for sp in payload.get("sports") or []:
        for lg in sp.get("leagues") or []:
            for wrapper in lg.get("teams") or []:
                t_obj = wrapper.get("team") if isinstance(wrapper, dict) and "team" in wrapper else wrapper
                if isinstance(t_obj, dict):
                    raw_teams.append(t_obj)
    if not raw_teams and isinstance(payload.get("teams"), list):
        for wrapper in payload["teams"]:
            t_obj = wrapper.get("team") if isinstance(wrapper, dict) and "team" in wrapper else wrapper
            if isinstance(t_obj, dict):
                raw_teams.append(t_obj)

    records: list[NcaaTeamRecord] = []
    for t_obj in raw_teams:
        tid = str(t_obj.get("id") or "").strip()
        if not tid.isdigit() or int(tid) <= 0:
            continue
        if t_obj.get("isActive") is False:
            continue
        canonical_id = make_canonical_ncaa_team_id(spec.league, tid)
        abbr = str(t_obj.get("abbreviation") or tid).strip().upper()
        display_name = str(t_obj.get("displayName") or t_obj.get("name") or abbr).strip()
        short_name = str(t_obj.get("shortDisplayName") or display_name).strip()
        location = str(t_obj.get("location") or "").strip()
        records.append(
            NcaaTeamRecord(
                canonical_team_id=canonical_id,
                league=spec.league,
                espn_team_id=tid,
                abbreviation=abbr,
                display_name=display_name,
                short_display_name=short_name,
                location=location,
                is_d1=True,
            )
        )
    if not records:
        raise ValueError(f"Empty or invalid ESPN D1 teams payload for {spec.league}")
    return NcaaTeamRegistry(spec.league, records)


def fetch_espn_ncaa_d1_team_registry(
    league: str,
    *,
    fetch_fn: Any = fetch_json_https,
) -> NcaaTeamRegistry:
    spec = get_ncaa_league_spec(league)
    url = (
        f"https://site.api.espn.com/apis/site/v2/sports/basketball/"
        f"{spec.espn_sport_slug}/teams?groups={spec.espn_d1_group_id}&limit=1000"
    )
    payload = fetch_fn(url)
    return parse_espn_ncaa_teams_payload(spec.league, payload)


@dataclass(frozen=True)
class NcaaVenueInfo:
    venue_id: str | None
    full_name: str | None
    city: str | None
    state: str | None

    def to_dict(self) -> dict[str, Any]:
        return asdict(self)


@dataclass(frozen=True)
class NcaaScheduleGame:
    canonical_game_id: str
    espn_event_id: str
    poly_slug: str
    league: str
    division: str
    season_year: int | None
    season_type: int | None
    slate_date_iso: str
    date_utc: str | None
    tipoff_utc: str | None
    tipoff_utc_ms: int | None
    time_valid: bool
    status: str
    raw_espn_status_name: str
    raw_espn_status_detail: str
    neutral_site: bool
    conference_competition: bool
    venue: NcaaVenueInfo
    away_team_id: str | None
    home_team_id: str | None
    away_espn_team_id: str | None
    home_espn_team_id: str | None
    away_team_abbr: str
    home_team_abbr: str
    away_team_name: str
    home_team_name: str
    away_is_d1: bool
    home_is_d1: bool
    away_score: int | None
    home_score: int | None
    winner_team_id: str | None
    completed_periods: int | None
    settled_utc_ms: int | None
    away_sportsbook_prob: float | None = None
    home_sportsbook_prob: float | None = None
    odds_quoted_at_utc_ms: int | None = None
    rescheduled_from_dates: tuple[str, ...] = ()

    def available_at_utc_ms(self, spec: NcaaLeagueSpec) -> int | None:
        """Conservative UTC timestamp when a completed game's final score is PIT-available."""
        if self.status != "final":
            return None
        if self.settled_utc_ms is not None:
            return self.settled_utc_ms
        if self.tipoff_utc_ms is None:
            return None
        return self.tipoff_utc_ms + spec.historical_completion_buffer_secs * 1000

    def to_dict(self) -> dict[str, Any]:
        d = asdict(self)
        d["rescheduled_from_dates"] = list(self.rescheduled_from_dates)
        return d


def _is_placeholder_team(team_obj: dict[str, Any]) -> bool:
    tid = str(team_obj.get("id") or "").strip()
    if not tid or not tid.isdigit() or int(tid) <= 0:
        return True
    abbr = str(team_obj.get("abbreviation") or "").strip().upper()
    name = str(team_obj.get("displayName") or team_obj.get("name") or "").strip().upper()
    if abbr in ("TBD", "TBA") or name in ("TBD", "TBA") or name.startswith("TBD "):
        return True
    return False


def classify_espn_ncaa_game_status(
    *,
    status_name: str,
    state: str,
    completed: bool,
    detail: str,
    short_detail: str,
    notes_text: str,
    time_valid: bool,
    tipoff_utc_ms: int | None,
    has_placeholder_team: bool,
    away_score: int | None,
    home_score: int | None,
) -> str:
    """Classify ESPN NCAA competition status fail-closed BEFORE trusting `state == 'post'`."""
    if has_placeholder_team:
        return "tbd_unscheduled"

    s_name = status_name.strip().upper()
    s_state = state.strip().lower()
    combined_detail = f"{detail} {short_detail} {notes_text}".strip().lower()

    if "FORFEIT" in s_name or "forfeit" in combined_detail:
        return "forfeited"
    if s_name in ("STATUS_CANCELED", "STATUS_CANCELLED", "STATUS_ABANDONED") or (
        "cancel" in s_name.lower()
    ):
        return "cancelled"
    if s_name == "STATUS_RESCHEDULED" or "rescheduled" in combined_detail:
        return "rescheduled"
    if s_name == "STATUS_POSTPONED" or "postponed" in combined_detail:
        return "postponed"
    if s_name in ("STATUS_SUSPENDED", "STATUS_DELAYED", "STATUS_RAIN_DELAY") or (
        "suspended" in combined_detail and not completed
    ):
        return "suspended"

    # Explicit final check BEFORE checking `timeValid`, because historical completed games can
    # occasionally leave `timeValid` unset while having a valid timestamp and final score.
    if s_name == "STATUS_FINAL" or (completed and s_state == "post"):
        if tipoff_utc_ms is None:
            return "tbd_unscheduled"
        if away_score is None or home_score is None or away_score < 0 or home_score < 0:
            return "invalid_final_score"
        if away_score == home_score:
            return "invalid_final_score"
        return "final"

    if (
        not time_valid
        or tipoff_utc_ms is None
        or s_name in ("STATUS_TBD", "STATUS_UNSCHEDULED")
        or re.search(r"\b(tbd|tba)\b", f"{detail} {short_detail}".lower()) is not None
    ):
        return "tbd_unscheduled"

    if s_state == "in" or s_name in (
        "STATUS_IN_PROGRESS",
        "STATUS_HALFTIME",
        "STATUS_END_PERIOD",
        "STATUS_OVERTIME",
    ):
        return "in_progress"

    if s_state == "pre" or s_name == "STATUS_SCHEDULED":
        return "scheduled"

    return "unknown_status"


def parse_espn_ncaa_scoreboard_event(
    league: str,
    event: dict[str, Any],
    registry: NcaaTeamRegistry,
    *,
    query_date_iso: str | None = None,
) -> NcaaScheduleGame | None:
    """Parse one ESPN NCAA scoreboard event with strict venue, status, and UTC normalization."""
    spec = get_ncaa_league_spec(league)
    if registry.league != spec.league:
        raise ValueError(f"Registry league {registry.league} != target league {spec.league}")

    ev_id = str(event.get("id") or "").strip()
    if not ev_id.isdigit() or int(ev_id) <= 0:
        return None
    comps = event.get("competitions") or []
    if not comps or not isinstance(comps[0], dict):
        return None
    comp = comps[0]

    # Season type: 2 = Regular Season, 3 = Postseason (Conference Tournaments / March Madness / NIT / WBIT)
    season_obj = event.get("season") or {}
    season_year_raw = season_obj.get("year")
    season_type_raw = season_obj.get("type")
    season_year = int(season_year_raw) if isinstance(season_year_raw, int) else None
    season_type = int(season_type_raw) if isinstance(season_type_raw, int) else None
    if season_type is not None and season_type not in (2, 3):
        return None

    competitors = comp.get("competitors") or []
    away_c = next((c for c in competitors if isinstance(c, dict) and c.get("homeAway") == "away"), None)
    home_c = next((c for c in competitors if isinstance(c, dict) and c.get("homeAway") == "home"), None)
    if away_c is None or home_c is None:
        return None

    away_t = away_c.get("team") or {}
    home_t = home_c.get("team") or {}
    has_placeholder = _is_placeholder_team(away_t) or _is_placeholder_team(home_t)

    away_espn_id = str(away_t.get("id") or "").strip() if not _is_placeholder_team(away_t) else None
    home_espn_id = str(home_t.get("id") or "").strip() if not _is_placeholder_team(home_t) else None
    away_team_id = (
        make_canonical_ncaa_team_id(spec.league, away_espn_id) if away_espn_id is not None else None
    )
    home_team_id = (
        make_canonical_ncaa_team_id(spec.league, home_espn_id) if home_espn_id is not None else None
    )

    away_reg = registry.get(away_team_id) if away_team_id is not None else None
    home_reg = registry.get(home_team_id) if home_team_id is not None else None
    away_is_d1 = away_reg is not None
    home_is_d1 = home_reg is not None

    away_abbr = (
        away_reg.abbreviation
        if away_reg is not None
        else (str(away_t.get("abbreviation") or "TBD").strip().upper() or "TBD")
    )
    home_abbr = (
        home_reg.abbreviation
        if home_reg is not None
        else (str(home_t.get("abbreviation") or "TBD").strip().upper() or "TBD")
    )
    away_name = (
        away_reg.display_name
        if away_reg is not None
        else (str(away_t.get("displayName") or away_t.get("name") or away_abbr).strip() or "TBD")
    )
    home_name = (
        home_reg.display_name
        if home_reg is not None
        else (str(home_t.get("displayName") or home_t.get("name") or home_abbr).strip() or "TBD")
    )

    raw_date = comp.get("date") or event.get("date")
    parsed_dt = parse_iso_utc_strict(raw_date if isinstance(raw_date, str) else None)
    tipoff_utc_ms = int(round(parsed_dt.timestamp() * 1000)) if parsed_dt is not None else None
    tipoff_utc = format_utc_iso(tipoff_utc_ms) if tipoff_utc_ms is not None else None
    date_utc = parsed_dt.date().isoformat() if parsed_dt is not None else None
    slate_date_iso = (
        utc_ms_to_eastern_slate_date(tipoff_utc_ms)
        if tipoff_utc_ms is not None
        else (query_date_iso or "0000-00-00")
    )

    time_valid_raw = comp.get("timeValid")
    time_valid = True if time_valid_raw is None else bool(time_valid_raw)

    st_obj = comp.get("status") or event.get("status") or {}
    st_type = st_obj.get("type") or {}
    status_name = str(st_type.get("name") or "")
    state = str(st_type.get("state") or "")
    completed = bool(st_type.get("completed", False))
    detail = str(st_type.get("detail") or st_type.get("description") or "")
    short_detail = str(st_type.get("shortDetail") or "")
    period_raw = st_obj.get("period")
    completed_periods = int(period_raw) if isinstance(period_raw, int) and period_raw > 0 else None

    notes_parts: list[str] = []
    for note in comp.get("notes") or []:
        if isinstance(note, dict) and note.get("headline"):
            notes_parts.append(str(note["headline"]))
    notes_text = " ".join(notes_parts)

    def _parse_score(comp_entry: dict[str, Any]) -> int | None:
        raw_sc = comp_entry.get("score")
        if raw_sc is None or raw_sc == "":
            return None
        try:
            return int(str(raw_sc).strip())
        except (TypeError, ValueError):
            return None

    raw_away_sc = _parse_score(away_c)
    raw_home_sc = _parse_score(home_c)

    status = classify_espn_ncaa_game_status(
        status_name=status_name,
        state=state,
        completed=completed,
        detail=detail,
        short_detail=short_detail,
        notes_text=notes_text,
        time_valid=time_valid,
        tipoff_utc_ms=tipoff_utc_ms,
        has_placeholder_team=has_placeholder,
        away_score=raw_away_sc,
        home_score=raw_home_sc,
    )

    if status == "final":
        assert raw_away_sc is not None and raw_home_sc is not None
        assert away_team_id is not None and home_team_id is not None
        away_score: int | None = raw_away_sc
        home_score: int | None = raw_home_sc
        winner_team_id: str | None = away_team_id if raw_away_sc > raw_home_sc else home_team_id
    else:
        away_score = None
        home_score = None
        winner_team_id = None

    neutral_site = bool(comp.get("neutralSite", False))
    conference_competition = bool(comp.get("conferenceCompetition", False))
    venue_raw = comp.get("venue") or {}
    addr_raw = venue_raw.get("address") or {}
    venue = NcaaVenueInfo(
        venue_id=str(venue_raw["id"]).strip() if venue_raw.get("id") is not None else None,
        full_name=str(venue_raw["fullName"]).strip() if venue_raw.get("fullName") else None,
        city=str(addr_raw["city"]).strip() if addr_raw.get("city") else None,
        state=str(addr_raw["state"]).strip() if addr_raw.get("state") else None,
    )

    away_sb_prob: float | None = None
    home_sb_prob: float | None = None
    odds_list = comp.get("odds") or []
    if isinstance(odds_list, list) and odds_list and isinstance(odds_list[0], dict):
        odds0 = odds_list[0]
        away_ml = (odds0.get("awayTeamOdds") or {}).get("moneyLine")
        home_ml = (odds0.get("homeTeamOdds") or {}).get("moneyLine")
        if away_ml is not None and home_ml is not None:
            try:
                devigged = devig_two_way_moneylines(float(away_ml), float(home_ml))
                if devigged is not None:
                    away_sb_prob = round(devigged[0], 6)
                    home_sb_prob = round(devigged[1], 6)
            except (TypeError, ValueError):
                pass

    canonical_game_id = make_canonical_ncaa_game_id(spec.league, ev_id)
    poly_slug = make_canonical_ncaa_event_slug(
        spec.league, away_abbr, home_abbr, slate_date_iso, ev_id
    )

    return NcaaScheduleGame(
        canonical_game_id=canonical_game_id,
        espn_event_id=ev_id,
        poly_slug=poly_slug,
        league=spec.league,
        division=spec.division,
        season_year=season_year,
        season_type=season_type,
        slate_date_iso=slate_date_iso,
        date_utc=date_utc,
        tipoff_utc=tipoff_utc,
        tipoff_utc_ms=tipoff_utc_ms,
        time_valid=time_valid,
        status=status,
        raw_espn_status_name=status_name,
        raw_espn_status_detail=short_detail or detail,
        neutral_site=neutral_site,
        conference_competition=conference_competition,
        venue=venue,
        away_team_id=away_team_id,
        home_team_id=home_team_id,
        away_espn_team_id=away_espn_id,
        home_espn_team_id=home_espn_id,
        away_team_abbr=away_abbr,
        home_team_abbr=home_abbr,
        away_team_name=away_name,
        home_team_name=home_name,
        away_is_d1=away_is_d1,
        home_is_d1=home_is_d1,
        away_score=away_score,
        home_score=home_score,
        winner_team_id=winner_team_id,
        completed_periods=completed_periods,
        settled_utc_ms=None,
        away_sportsbook_prob=away_sb_prob,
        home_sportsbook_prob=home_sb_prob,
    )


_STATUS_AUTHORITY_RANK: dict[str, int] = {
    "final": 90,
    "in_progress": 80,
    "scheduled": 70,
    "suspended": 60,
    "rescheduled": 50,
    "postponed": 40,
    "cancelled": 30,
    "forfeited": 25,
    "tbd_unscheduled": 20,
    "invalid_final_score": 10,
    "unknown_status": 0,
}


def deduplicate_ncaa_games(games: list[NcaaScheduleGame]) -> list[NcaaScheduleGame]:
    """Deterministically deduplicate NCAA games by `canonical_game_id`.

    When a rescheduled or cross-midnight game appears across multiple scoreboard dates,
    retains the most authoritative record while recording any prior observed slate dates
    in `rescheduled_from_dates`.
    """
    by_id: dict[str, list[NcaaScheduleGame]] = defaultdict(list)
    for g in games:
        by_id[g.canonical_game_id].append(g)

    deduped: list[NcaaScheduleGame] = []
    for gid in sorted(by_id):
        group = by_id[gid]
        leagues = {g.league for g in group}
        if len(leagues) != 1:
            raise ValueError(f"Cross-league canonical_game_id collision on {gid}: {leagues}")
        if len(group) == 1:
            deduped.append(group[0])
            continue
        group_sorted = sorted(
            group,
            key=lambda g: (
                _STATUS_AUTHORITY_RANK.get(g.status, 0),
                g.tipoff_utc_ms if g.tipoff_utc_ms is not None else -1,
                g.slate_date_iso,
            ),
        )
        best = group_sorted[-1]
        prior_dates = tuple(
            sorted({g.slate_date_iso for g in group_sorted[:-1] if g.slate_date_iso != best.slate_date_iso})
        )
        if prior_dates and prior_dates != best.rescheduled_from_dates:
            merged_prior = tuple(sorted(set(best.rescheduled_from_dates).union(prior_dates)))
            best = NcaaScheduleGame(
                **{
                    **asdict(best),
                    "venue": best.venue,
                    "rescheduled_from_dates": merged_prior,
                }
            )
        deduped.append(best)

    deduped.sort(
        key=lambda g: (
            g.tipoff_utc_ms if g.tipoff_utc_ms is not None else (1 << 60),
            g.slate_date_iso,
            g.canonical_game_id,
        )
    )
    return deduped


def fetch_espn_ncaa_schedule_window(
    league: str,
    start_date: str,
    end_date: str,
    *,
    registry: NcaaTeamRegistry | None = None,
    max_workers: int = 8,
    fetch_fn: Any = fetch_json_https,
) -> tuple[NcaaTeamRegistry, list[NcaaScheduleGame]]:
    """Fetch and deduplicate NCAA D1 (`NCAAM` or `NCAAW`) games across `[start_date, end_date]`."""
    spec = get_ncaa_league_spec(league)
    reg = registry if registry is not None else fetch_espn_ncaa_d1_team_registry(spec.league, fetch_fn=fetch_fn)
    if reg.league != spec.league:
        raise ValueError(f"Registry league {reg.league} != requested league {spec.league}")

    dates = iter_iso_dates(start_date, end_date)

    def _fetch_one(d_iso: str) -> tuple[str, dict[str, Any]]:
        compact = d_iso.replace("-", "")
        url = (
            f"https://site.api.espn.com/apis/site/v2/sports/basketball/"
            f"{spec.espn_sport_slug}/scoreboard?dates={compact}"
            f"&groups={spec.espn_d1_group_id}&limit=1000"
        )
        return d_iso, fetch_fn(url)

    workers = max(1, min(int(max_workers), len(dates) or 1))
    if workers == 1:
        raw_days = [_fetch_one(d) for d in dates]
    else:
        with concurrent.futures.ThreadPoolExecutor(max_workers=workers) as pool:
            raw_days = list(pool.map(_fetch_one, dates))

    parsed_all: list[NcaaScheduleGame] = []
    for d_iso, sb_payload in raw_days:
        for ev in sb_payload.get("events") or []:
            if not isinstance(ev, dict):
                continue
            parsed = parse_espn_ncaa_scoreboard_event(
                spec.league, ev, reg, query_date_iso=d_iso
            )
            if parsed is not None:
                parsed_all.append(parsed)

    return reg, deduplicate_ncaa_games(parsed_all)


def compute_ncaa_elo_win_prob(
    away_elo: float,
    home_elo: float,
    *,
    neutral_site: bool,
    spec: NcaaLeagueSpec,
) -> float:
    """Compute pre-game Elo win probability for `away_team`, zeroing home-court advantage on neutral sites."""
    effective_home_adv = 0.0 if neutral_site else spec.elo_home_adv
    return 1.0 / (1.0 + 10.0 ** ((home_elo + effective_home_adv - away_elo) / spec.elo_scale))


def update_ncaa_mov_elo(
    away_elo: float,
    home_elo: float,
    *,
    away_score: int,
    home_score: int,
    neutral_site: bool,
    away_prior_games: int,
    home_prior_games: int,
    spec: NcaaLeagueSpec,
) -> tuple[float, float]:
    """Update NCAA D1 team Elo ratings with capped Margin-of-Victory and neutral-site symmetry."""
    effective_home_adv = 0.0 if neutral_site else spec.elo_home_adv
    p_away = compute_ncaa_elo_win_prob(
        away_elo, home_elo, neutral_site=neutral_site, spec=spec
    )
    away_won = away_score > home_score
    actual_away = 1.0 if away_won else 0.0
    capped_mov = min(float(abs(away_score - home_score)), spec.mov_cap_pts)
    elo_diff_winner = (
        (away_elo - (home_elo + effective_home_adv))
        if away_won
        else ((home_elo + effective_home_adv) - away_elo)
    )
    mov_mult = math.log(capped_mov + 1.0) * (2.2 / (elo_diff_winner * 0.001 + 2.2))
    mov_mult = max(0.25, min(mov_mult, 2.75))

    min_gp = max(0, min(int(away_prior_games), int(home_prior_games)))
    k_eff = spec.elo_k_base * (1.0 + 0.75 / (1.0 + 0.25 * float(min_gp)))
    delta = k_eff * mov_mult * (actual_away - p_away)
    return away_elo + delta, home_elo - delta


def _game_broadcast_slate_date(game: NcaaScheduleGame) -> dt.date:
    if game.slate_date_iso and game.slate_date_iso != "0000-00-00":
        try:
            return dt.date.fromisoformat(game.slate_date_iso)
        except ValueError:
            pass
    if game.tipoff_utc_ms is not None:
        return dt.date.fromisoformat(utc_ms_to_eastern_slate_date(game.tipoff_utc_ms))
    raise ValueError(f"Cannot determine broadcast slate date for game {game.canonical_game_id}")


@dataclass
class _LeagueRatingState:
    league: str
    spec: NcaaLeagueSpec
    elos: dict[str, float]
    prior_d1_games: dict[str, int]
    sos_adj_margins: dict[str, list[float]]
    raw_margins: dict[str, list[float]]
    last5_margins: dict[str, deque[float]]
    played_slate_dates: dict[str, list[dt.date]]
    training_samples: list[tuple[list[float], float, float]]

    @classmethod
    def create(
        cls,
        spec: NcaaLeagueSpec,
        initial_elos: dict[str, float] | None = None,
    ) -> _LeagueRatingState:
        elos: dict[str, float] = defaultdict(lambda: spec.elo_base)
        if initial_elos:
            prefix = f"{spec.league}:"
            for tid, val in initial_elos.items():
                if not tid.startswith(prefix):
                    raise ValueError(
                        f"Cross-league initial Elo blocked in {spec.league}: '{tid}'"
                    )
                elos[tid] = float(val)
        return cls(
            league=spec.league,
            spec=spec,
            elos=elos,
            prior_d1_games=defaultdict(int),
            sos_adj_margins=defaultdict(list),
            raw_margins=defaultdict(list),
            last5_margins=defaultdict(lambda: deque(maxlen=5)),
            played_slate_dates=defaultdict(list),
            training_samples=[],
        )

    def _rest_stats(self, team_id: str, game_slate_date: dt.date) -> tuple[int, int]:
        dates = self.played_slate_dates[team_id]
        if not dates:
            return 4, 0
        delta_days = (game_slate_date - max(dates)).days
        if delta_days <= 0:
            return 1, 1
        rest = max(1, min(delta_days, 6))
        is_b2b = 1 if delta_days == 1 else 0
        return rest, is_b2b

    def extract_pregame_features(self, game: NcaaScheduleGame) -> dict[str, Any]:
        if game.league != self.league:
            raise ValueError(f"Cross-league feature extraction blocked: {game.league} != {self.league}")
        assert game.away_team_id is not None and game.home_team_id is not None
        assert game.tipoff_utc_ms is not None
        away_id = game.away_team_id
        home_id = game.home_team_id
        if not away_id.startswith(f"{self.league}:") or not home_id.startswith(f"{self.league}:"):
            raise ValueError(f"Cross-league team IDs in {self.league} game: {away_id}, {home_id}")

        a_elo = self.elos[away_id]
        h_elo = self.elos[home_id]
        a_gp = self.prior_d1_games[away_id]
        h_gp = self.prior_d1_games[home_id]
        effective_home_adv = 0.0 if game.neutral_site else self.spec.elo_home_adv
        home_court_active = 0.0 if game.neutral_site else 1.0

        a_sos_m = sum(self.sos_adj_margins[away_id]) / a_gp if a_gp > 0 else 0.0
        h_sos_m = sum(self.sos_adj_margins[home_id]) / h_gp if h_gp > 0 else 0.0
        a_raw_m = sum(self.raw_margins[away_id]) / a_gp if a_gp > 0 else 0.0
        h_raw_m = sum(self.raw_margins[home_id]) / h_gp if h_gp > 0 else 0.0
        a_l5 = (
            sum(self.last5_margins[away_id]) / len(self.last5_margins[away_id])
            if self.last5_margins[away_id]
            else 0.0
        )
        h_l5 = (
            sum(self.last5_margins[home_id]) / len(self.last5_margins[home_id])
            if self.last5_margins[home_id]
            else 0.0
        )

        game_slate_date = _game_broadcast_slate_date(game)
        a_rest, a_b2b = self._rest_stats(away_id, game_slate_date)
        h_rest, h_b2b = self._rest_stats(home_id, game_slate_date)

        elo_away_prob = compute_ncaa_elo_win_prob(
            a_elo, h_elo, neutral_site=game.neutral_site, spec=self.spec
        )
        rest_diff = a_rest - h_rest
        b2b_diff = a_b2b - h_b2b
        zero_fit_logit = (
            logit(elo_away_prob)
            - self.spec.b2b_logit_penalty * float(b2b_diff)
            + self.spec.rest_logit_per_day * float(rest_diff)
        )
        zero_fit_away_prob = sigmoid(zero_fit_logit)

        elo_diff = a_elo - h_elo
        sos_adj_margin_diff = a_sos_m - h_sos_m
        last5_margin_diff = a_l5 - h_l5

        # Antisymmetric design vector:
        # Column 0 (`-home_court_active`) is 0.0 on neutral sites (`neutral_site=True`),
        # ensuring exact symmetry `P(A vs B | neutral) = 1 - P(B vs A | neutral)` with zero
        # leaked home-court bias even after walk-forward L2 logistic calibration.
        design_vec = [
            -home_court_active,
            elo_diff / 100.0,
            sos_adj_margin_diff / 10.0,
            last5_margin_diff / 10.0,
            float(rest_diff),
            float(b2b_diff),
        ]

        return {
            "away_elo": round(a_elo, 3),
            "home_elo": round(h_elo, 3),
            "elo_diff": round(elo_diff, 3),
            "neutral_site": game.neutral_site,
            "effective_home_adv_elo": round(effective_home_adv, 3),
            "home_court_active": home_court_active,
            "elo_away_prob": round(elo_away_prob, 6),
            "zero_fit_away_prob": round(zero_fit_away_prob, 6),
            "away_prior_d1_games": a_gp,
            "home_prior_d1_games": h_gp,
            "away_sos_adj_margin": round(a_sos_m, 4),
            "home_sos_adj_margin": round(h_sos_m, 4),
            "sos_adj_margin_diff": round(sos_adj_margin_diff, 4),
            "raw_margin_diff": round(a_raw_m - h_raw_m, 4),
            "last5_margin_diff": round(last5_margin_diff, 4),
            "away_rest_days": a_rest,
            "home_rest_days": h_rest,
            "rest_days_diff": rest_diff,
            "away_is_b2b": a_b2b,
            "home_is_b2b": h_b2b,
            "b2b_diff": b2b_diff,
            "_design_vec": design_vec,
            "_zero_fit_logit": zero_fit_logit,
        }

    def apply_completed_d1_game(self, game: NcaaScheduleGame) -> None:
        """Apply a finalized D1-vs-D1 game strictly after its completion cutoff."""
        if game.league != self.league:
            raise ValueError(f"Cross-league rating update blocked: {game.league} != {self.league}")
        if game.status != "final" or not (game.away_is_d1 and game.home_is_d1):
            return
        if (
            game.away_team_id is None
            or game.home_team_id is None
            or game.away_score is None
            or game.home_score is None
            or game.tipoff_utc_ms is None
        ):
            return

        feats = self.extract_pregame_features(game)
        away_id = game.away_team_id
        home_id = game.home_team_id
        a_gp = feats["away_prior_d1_games"]
        h_gp = feats["home_prior_d1_games"]

        if (
            a_gp >= self.spec.min_prior_d1_games
            and h_gp >= self.spec.min_prior_d1_games
        ):
            y_away = 1.0 if game.away_score > game.home_score else 0.0
            self.training_samples.append(
                (list(feats["_design_vec"]), float(feats["_zero_fit_logit"]), y_away)
            )

        old_a_elo = self.elos[away_id]
        old_h_elo = self.elos[home_id]
        new_a_elo, new_h_elo = update_ncaa_mov_elo(
            old_a_elo,
            old_h_elo,
            away_score=game.away_score,
            home_score=game.home_score,
            neutral_site=game.neutral_site,
            away_prior_games=a_gp,
            home_prior_games=h_gp,
            spec=self.spec,
        )
        self.elos[away_id] = new_a_elo
        self.elos[home_id] = new_h_elo
        self.prior_d1_games[away_id] = a_gp + 1
        self.prior_d1_games[home_id] = h_gp + 1

        raw_diff_away = float(game.away_score - game.home_score)
        capped_diff_away = max(
            -self.spec.mov_cap_pts, min(self.spec.mov_cap_pts, raw_diff_away)
        )
        home_pts_equiv = (
            0.0
            if game.neutral_site
            else (self.spec.elo_home_adv / self.spec.elo_pts_per_point)
        )
        away_opp_strength_pts = (old_h_elo - self.spec.elo_base) / self.spec.elo_pts_per_point
        home_opp_strength_pts = (old_a_elo - self.spec.elo_base) / self.spec.elo_pts_per_point
        away_sos_perf = capped_diff_away + away_opp_strength_pts + home_pts_equiv
        home_sos_perf = -capped_diff_away + home_opp_strength_pts - home_pts_equiv

        self.raw_margins[away_id].append(capped_diff_away)
        self.raw_margins[home_id].append(-capped_diff_away)
        self.sos_adj_margins[away_id].append(away_sos_perf)
        self.sos_adj_margins[home_id].append(home_sos_perf)
        self.last5_margins[away_id].append(away_sos_perf)
        self.last5_margins[home_id].append(home_sos_perf)

        game_slate_date = _game_broadcast_slate_date(game)
        self.played_slate_dates[away_id].append(game_slate_date)
        self.played_slate_dates[home_id].append(game_slate_date)


def _fit_antisymmetric_calibrator(
    samples: list[tuple[list[float], float, float]],
    *,
    min_train_games: int,
    l2_lambda: float,
) -> tuple[list[float], list[float]] | None:
    """Fit zero-centered RMS-standardized L2 logistic residual weights on settled league games."""
    if len(samples) < min_train_games:
        return None
    dim = len(samples[0][0])
    rms_scales: list[float] = []
    for j in range(dim):
        if j == 0:
            # Keep `-home_court_active` in raw {0.0, -1.0} indicator units
            rms_scales.append(1.0)
            continue
        mean_sq = sum((row[0][j] ** 2) for row in samples) / len(samples)
        rms_scales.append(math.sqrt(mean_sq) if mean_sq > 1e-12 else 1.0)

    x_scaled = [[row[0][j] / rms_scales[j] for j in range(dim)] for row in samples]
    offsets = [row[1] for row in samples]
    y_vals = [row[2] for row in samples]
    weights, converged = _fit_l2_logistic_residual(
        x_scaled, offsets, y_vals, l2_lambda=l2_lambda
    )
    if not converged:
        return None
    return weights, rms_scales


def _predict_with_calibrator(
    feats: dict[str, Any],
    calibrator: tuple[list[float], list[float]] | None,
) -> tuple[float, str, int]:
    zero_fit_prob = float(feats["zero_fit_away_prob"])
    if calibrator is None:
        return round(zero_fit_prob, 6), "zero_fit_pit_elo", 0
    weights, rms_scales = calibrator
    raw_vec: list[float] = feats["_design_vec"]
    zero_logit = float(feats["_zero_fit_logit"])
    adj = sum(w * (x / s) for w, x, s in zip(weights, raw_vec, rms_scales))
    prob = sigmoid(zero_logit + adj)
    prob = min(max(prob, 1e-4), 1.0 - 1e-4)
    return round(prob, 6), "walkforward_l2_logistic", len(weights)


def compute_prior_season_carryover_elos(
    league: str,
    prior_season_games: list[NcaaScheduleGame],
    *,
    spec: NcaaLeagueSpec | None = None,
) -> dict[str, float]:
    """Compute regressed off-season carry-over Elo ratings strictly within one NCAA league."""
    cfg = spec or get_ncaa_league_spec(league)
    state = _LeagueRatingState.create(cfg)
    ordered = [
        g
        for g in deduplicate_ncaa_games(prior_season_games)
        if g.league == cfg.league and g.status == "final" and g.away_is_d1 and g.home_is_d1
    ]
    ordered.sort(key=lambda g: (g.available_at_utc_ms(cfg) or 0, g.canonical_game_id))
    for g in ordered:
        state.apply_completed_d1_game(g)
    w = cfg.prior_season_carryover_weight
    return {
        tid: round(w * elo + (1.0 - w) * cfg.elo_base, 4)
        for tid, elo in state.elos.items()
    }


CLOCK_MODE_LIVE_WALL = "live_wall_clock"
CLOCK_MODE_EXPLICIT_REPLAY = "explicit_replay_clock"
CLOCK_MODE_WALKFORWARD_REPLAY = "historical_walkforward_replay"
VALID_NCAA_CLOCK_MODES = (
    CLOCK_MODE_LIVE_WALL,
    CLOCK_MODE_EXPLICIT_REPLAY,
    CLOCK_MODE_WALKFORWARD_REPLAY,
)


def _default_wall_clock_utc_ms() -> int:
    return int(time.time() * 1000)


def evaluate_ncaa_pregame_predictions(
    league: str,
    *,
    season_games: list[NcaaScheduleGame],
    target_games: list[NcaaScheduleGame],
    known_at_utc_ms: int | None = None,
    per_game_known_at_freeze_secs: int | None = None,
    allow_historical_final_pregame_replay: bool = False,
    initial_elos: dict[str, float] | None = None,
    spec: NcaaLeagueSpec | None = None,
    clock_mode: str | None = None,
    fetch_completed_at_utc_ms: int | None = None,
) -> dict[str, Any]:
    """Generate strict-PIT pre-game NCAA D1 predictions and explicit skip records.

    Either `known_at_utc_ms` (single pre-game snapshot time for live/upcoming slates) OR
    `per_game_known_at_freeze_secs` (`knownAt = tipoff_utc_ms - freeze * 1000` for historical
    walk-forward replay) must be supplied.

    Anti-leakage invariant:
      - Every emitted prediction satisfies `game_known_at_utc_ms < game.tipoff_utc_ms`.
      - Only completed D1-vs-D1 games with `available_at_utc_ms <= game_known_at_utc_ms`
        are ingested into team ratings, margins, rest stats, or calibration weights.
    """
    cfg = spec or get_ncaa_league_spec(league)
    cfg.validate()
    if (known_at_utc_ms is None) == (per_game_known_at_freeze_secs is None):
        raise ValueError(
            "Provide exactly one of known_at_utc_ms or per_game_known_at_freeze_secs"
        )
    if per_game_known_at_freeze_secs is not None and per_game_known_at_freeze_secs <= 0:
        raise ValueError("per_game_known_at_freeze_secs must be > 0 so knownAt < tipoff_utc")

    if clock_mode is None:
        resolved_clock_mode = (
            CLOCK_MODE_WALKFORWARD_REPLAY
            if per_game_known_at_freeze_secs is not None
            else CLOCK_MODE_EXPLICIT_REPLAY
        )
    else:
        if clock_mode not in VALID_NCAA_CLOCK_MODES:
            raise ValueError(
                f"Invalid NCAA clock_mode '{clock_mode}': expected one of {VALID_NCAA_CLOCK_MODES}"
            )
        resolved_clock_mode = clock_mode

    is_replay = resolved_clock_mode != CLOCK_MODE_LIVE_WALL
    if not is_replay:
        if allow_historical_final_pregame_replay or per_game_known_at_freeze_secs is not None:
            raise ValueError("live_wall_clock mode cannot enable historical final replay")
        if (
            fetch_completed_at_utc_ms is not None
            and known_at_utc_ms is not None
            and int(known_at_utc_ms) != int(fetch_completed_at_utc_ms)
        ):
            raise ValueError(
                "live_wall_clock mode requires known_at_utc_ms == fetch_completed_at_utc_ms"
            )
    norm_fetch_completed_ms = (
        int(fetch_completed_at_utc_ms) if fetch_completed_at_utc_ms is not None else None
    )

    for g in season_games:
        if g.league != cfg.league:
            raise ValueError(
                f"Cross-league contamination blocked: found {g.league} game in {cfg.league} season_games"
            )
    for g in target_games:
        if g.league != cfg.league:
            raise ValueError(
                f"Cross-league contamination blocked: found {g.league} game in {cfg.league} target_games"
            )

    dedup_season = deduplicate_ncaa_games(season_games)
    dedup_targets = deduplicate_ncaa_games(target_games)

    completed_d1_history: list[tuple[int, NcaaScheduleGame]] = []
    for g in dedup_season:
        if g.status == "final" and g.away_is_d1 and g.home_is_d1:
            avail_ms = g.available_at_utc_ms(cfg)
            if avail_ms is not None:
                completed_d1_history.append((avail_ms, g))
    completed_d1_history.sort(key=lambda item: (item[0], item[1].canonical_game_id))

    # Prepare evaluation order by each target game's `game_known_at_utc_ms` so the rating state
    # advances monotonically without ever peeking past `game_known_at_utc_ms`.
    indexed_targets: list[tuple[int, str, NcaaScheduleGame]] = []
    for g in dedup_targets:
        if known_at_utc_ms is not None:
            g_known_ms = int(known_at_utc_ms)
        else:
            assert per_game_known_at_freeze_secs is not None
            g_known_ms = (
                g.tipoff_utc_ms - int(per_game_known_at_freeze_secs) * 1000
                if g.tipoff_utc_ms is not None
                else -1
            )
        indexed_targets.append((g_known_ms, g.canonical_game_id, g))
    indexed_targets.sort(key=lambda item: (item[0], item[1]))

    state = _LeagueRatingState.create(cfg, initial_elos=initial_elos)
    hist_idx = 0
    cached_calibrator: tuple[list[float], list[float]] | None = None
    cached_calibrator_n = -1

    predicted_games: list[dict[str, Any]] = []
    skipped_games: list[dict[str, Any]] = []

    def _record_skip(g: NcaaScheduleGame, g_known_ms: int, reason: str, extra: dict[str, Any] | None = None) -> None:
        entry: dict[str, Any] = {
            "game_id": g.canonical_game_id,
            "espn_event_id": g.espn_event_id,
            "poly_slug": g.poly_slug,
            "league": cfg.league,
            "division": cfg.division,
            "date_iso": g.slate_date_iso,
            "tipoff_utc": g.tipoff_utc,
            "tipoff_utc_ms": g.tipoff_utc_ms,
            "known_at_utc": format_utc_iso(g_known_ms) if g_known_ms > 0 else None,
            "known_at_utc_ms": g_known_ms if g_known_ms > 0 else None,
            "clock_mode": resolved_clock_mode,
            "is_replay": is_replay,
            "status": g.status,
            "raw_espn_status_name": g.raw_espn_status_name,
            "neutral_site": g.neutral_site,
            "away_team_id": g.away_team_id,
            "home_team_id": g.home_team_id,
            "away_team_abbr": g.away_team_abbr,
            "home_team_abbr": g.home_team_abbr,
            "away_team_name": g.away_team_name,
            "home_team_name": g.home_team_name,
            "away_is_d1": g.away_is_d1,
            "home_is_d1": g.home_is_d1,
            "skip_reason": reason,
        }
        if g.rescheduled_from_dates:
            entry["rescheduled_from_dates"] = list(g.rescheduled_from_dates)
        if extra:
            entry.update(extra)
        skipped_games.append(entry)

    for g_known_ms, _gid, g in indexed_targets:
        # 1. Status & schedule metadata hygiene checks BEFORE advancing or emitting
        if g.status == "postponed":
            _record_skip(g, g_known_ms, "game_status_postponed")
            continue
        if g.status == "cancelled":
            _record_skip(g, g_known_ms, "game_status_cancelled")
            continue
        if g.status == "forfeited":
            _record_skip(g, g_known_ms, "game_status_forfeited")
            continue
        if g.status == "rescheduled":
            _record_skip(g, g_known_ms, "game_status_rescheduled")
            continue
        if g.status == "suspended":
            _record_skip(g, g_known_ms, "game_status_suspended")
            continue
        if g.status == "tbd_unscheduled":
            reason = (
                "tbd_or_missing_team"
                if (g.away_team_id is None or g.home_team_id is None)
                else "game_time_tbd_or_unscheduled"
            )
            _record_skip(g, g_known_ms, reason)
            continue
        if g.status == "in_progress":
            _record_skip(g, g_known_ms, "game_already_in_progress")
            continue
        if g.status == "final" and not allow_historical_final_pregame_replay:
            _record_skip(g, g_known_ms, "game_already_completed")
            continue
        if g.status == "invalid_final_score":
            _record_skip(g, g_known_ms, "invalid_or_tied_final_score")
            continue
        if g.status not in ("scheduled", "final"):
            _record_skip(g, g_known_ms, "unrecognized_game_status")
            continue
        if g.tipoff_utc_ms is None or g_known_ms <= 0:
            _record_skip(g, g_known_ms, "missing_or_invalid_tipoff_timestamp")
            continue

        # 2. Strict pre-game `knownAt < tipoff_utc` anti-leakage guard
        if g_known_ms >= g.tipoff_utc_ms:
            _record_skip(g, g_known_ms, "known_at_not_before_tipoff")
            continue

        # 3. Division I membership verification
        if g.away_team_id is None or g.home_team_id is None:
            _record_skip(g, g_known_ms, "tbd_or_missing_team")
            continue
        if not (g.away_is_d1 and g.home_is_d1):
            _record_skip(g, g_known_ms, "non_d1_opponent")
            continue

        # 4. Advance PIT historical state ONLY through completed games available at `g_known_ms`
        while (
            hist_idx < len(completed_d1_history)
            and completed_d1_history[hist_idx][0] <= g_known_ms
        ):
            avail_ms, hist_game = completed_d1_history[hist_idx]
            hist_idx += 1
            if hist_game.canonical_game_id == g.canonical_game_id:
                continue
            assert avail_ms <= g_known_ms
            state.apply_completed_d1_game(hist_game)

        # 5. Extract strictly pre-game PIT features (never reading `g.away_score`/`g.winner_team_id`)
        raw_feats = state.extract_pregame_features(g)
        if (
            raw_feats["away_prior_d1_games"] < cfg.min_prior_d1_games
            or raw_feats["home_prior_d1_games"] < cfg.min_prior_d1_games
        ):
            _record_skip(
                g,
                g_known_ms,
                "insufficient_team_history",
                extra={
                    "away_prior_d1_games": raw_feats["away_prior_d1_games"],
                    "home_prior_d1_games": raw_feats["home_prior_d1_games"],
                    "min_required_prior_d1_games": cfg.min_prior_d1_games,
                },
            )
            continue

        # Refresh walk-forward L2 logistic calibrator only when new settled training rows arrive
        n_train = len(state.training_samples)
        if n_train >= cfg.min_calibration_train_games and n_train != cached_calibrator_n:
            cached_calibrator = _fit_antisymmetric_calibrator(
                state.training_samples,
                min_train_games=cfg.min_calibration_train_games,
                l2_lambda=cfg.l2_ridge_lambda,
            )
            cached_calibrator_n = n_train

        away_win_prob, calibration_mode, _ = _predict_with_calibrator(
            raw_feats, cached_calibrator
        )
        home_win_prob = round(1.0 - away_win_prob, 6)
        zero_fit_away = float(raw_feats["zero_fit_away_prob"])
        zero_fit_home = round(1.0 - zero_fit_away, 6)

        public_features = {
            k: v for k, v in raw_feats.items() if not k.startswith("_")
        }
        known_at_iso = format_utc_iso(g_known_ms)
        # Preserve current sportsbook odds ONLY in real-time `live_wall_clock` pre-game queries
        # (`is_replay == False`, where `known_at_utc_ms == fetch_completed_at_utc_ms < tipoff_utc_ms`)
        # OR when an explicit verifiable quote timestamp `0 < odds_quoted_at_utc_ms <= g_known_ms`
        # is present. Replay / walk-forward backtests strip un-timestamped live ESPN odds!
        has_verified_sb_odds = g.status == "scheduled" and _has_pit_verified_ncaa_sportsbook_odds(
            g.odds_quoted_at_utc_ms,
            g_known_ms,
            is_replay=is_replay,
            clock_mode=resolved_clock_mode,
        )
        pit_away_sb = g.away_sportsbook_prob if has_verified_sb_odds else None
        pit_home_sb = g.home_sportsbook_prob if has_verified_sb_odds else None
        verified_quote_fields = (
            {"odds_quoted_at_utc_ms": int(g.odds_quoted_at_utc_ms)}
            if (
                has_verified_sb_odds
                and isinstance(g.odds_quoted_at_utc_ms, int)
                and not isinstance(g.odds_quoted_at_utc_ms, bool)
            )
            else {}
        )

        predicted_games.append(
            {
                "game_id": g.canonical_game_id,
                "espn_event_id": g.espn_event_id,
                "poly_slug": g.poly_slug,
                "league": cfg.league,
                "division": cfg.division,
                "date_iso": g.slate_date_iso,
                "date_utc": g.date_utc,
                "tipoff_utc": g.tipoff_utc,
                "tipoff_utc_ms": g.tipoff_utc_ms,
                "known_at_utc": known_at_iso,
                "known_at_utc_ms": g_known_ms,
                "lead_time_seconds": round((g.tipoff_utc_ms - g_known_ms) / 1000.0, 3),
                "clock_window": "pre_game_safe",
                "clock_mode": resolved_clock_mode,
                "is_replay": is_replay,
                "neutral_site": g.neutral_site,
                "conference_competition": g.conference_competition,
                "venue": g.venue.to_dict(),
                "rescheduled_from_dates": list(g.rescheduled_from_dates),
                "model_id": cfg.model_id,
                "model_version": cfg.model_version,
                "calibration_mode": calibration_mode,
                "calibration_train_games": n_train if calibration_mode == "walkforward_l2_logistic" else 0,
                "data_source": f"espn:{cfg.espn_sport_slug}:d1_group_{cfg.espn_d1_group_id}",
                "execution_mode": EXECUTION_MODE,
                "away_team": g.away_team_id,
                "home_team": g.home_team_id,
                "away_team_abbr": g.away_team_abbr,
                "home_team_abbr": g.home_team_abbr,
                "away_team_name": g.away_team_name,
                "home_team_name": g.home_team_name,
                "predicted_away_win_prob": away_win_prob,
                "predicted_home_win_prob": home_win_prob,
                "zero_fit_away_win_prob": zero_fit_away,
                "zero_fit_home_win_prob": zero_fit_home,
                "predicted_winner_team": (
                    g.away_team_id if away_win_prob >= 0.5 else g.home_team_id
                ),
                "predicted_winner_abbr": (
                    g.away_team_abbr if away_win_prob >= 0.5 else g.home_team_abbr
                ),
                "features": public_features,
                # Exact compatibility fields for Monday's `snapshots.jsonl` + `settlement.py` (`settle`)
                "away_report": {
                    "team": g.away_team_id,
                    "team_abbr": g.away_team_abbr,
                    "team_name": g.away_team_name,
                    "token_id": f"{g.poly_slug}:{g.away_team_id}",
                    "poly_best_bid": None,
                    "poly_best_ask": None,
                    "poly_mid": None,
                    "kalshi_mid": None,
                    "sportsbook_prob": pit_away_sb,
                    **verified_quote_fields,
                    "bpi_prob": None,
                    "zero_fit_elo_prob": zero_fit_away,
                    "fair_prob_l2": away_win_prob,
                    "action": "no_trade",
                    "recommended_usd": 0.0,
                    "reason": "prediction_only_shadow_airgap",
                },
                "home_report": {
                    "team": g.home_team_id,
                    "team_abbr": g.home_team_abbr,
                    "team_name": g.home_team_name,
                    "token_id": f"{g.poly_slug}:{g.home_team_id}",
                    "poly_best_bid": None,
                    "poly_best_ask": None,
                    "poly_mid": None,
                    "kalshi_mid": None,
                    "sportsbook_prob": pit_home_sb,
                    **verified_quote_fields,
                    "bpi_prob": None,
                    "zero_fit_elo_prob": zero_fit_home,
                    "fair_prob_l2": home_win_prob,
                    "action": "no_trade",
                    "recommended_usd": 0.0,
                    "reason": "prediction_only_shadow_airgap",
                },
            }
        )

    predicted_games.sort(key=lambda r: (int(r["tipoff_utc_ms"]), str(r["game_id"])))
    skipped_games.sort(
        key=lambda r: (
            int(r["tipoff_utc_ms"]) if r.get("tipoff_utc_ms") is not None else (1 << 60),
            str(r["game_id"]),
        )
    )
    skip_counts = dict(sorted(Counter(r["skip_reason"] for r in skipped_games).items()))
    total_target = len(dedup_targets)

    return {
        "schema_version": NCAA_PREDICTION_REPORT_SCHEMA,
        "execution_mode": EXECUTION_MODE,
        "clock_mode": resolved_clock_mode,
        "is_replay": is_replay,
        "fetch_completed_at_utc_ms": norm_fetch_completed_ms,
        "fetch_completed_at_utc": (
            format_utc_iso(norm_fetch_completed_ms)
            if norm_fetch_completed_ms is not None
            else None
        ),
        "league": cfg.league,
        "division": cfg.division,
        "model_id": cfg.model_id,
        "model_version": cfg.model_version,
        "spec_sha256": cfg.sha256(),
        "data_source": f"espn:{cfg.espn_sport_slug}:d1_group_{cfg.espn_d1_group_id}",
        "total_schedule_games_evaluated": total_target,
        "predicted_game_count": len(predicted_games),
        "skipped_game_count": len(skipped_games),
        "coverage_ratio": round(len(predicted_games) / total_target, 4) if total_target > 0 else 0.0,
        "neutral_site_predicted_count": sum(1 for g in predicted_games if g["neutral_site"]),
        "campus_site_predicted_count": sum(1 for g in predicted_games if not g["neutral_site"]),
        "skip_reason_counts": skip_counts,
        "predictions": predicted_games,
        "skipped_games": skipped_games,
    }


ALLOWED_NCAA_STATE_DIR_FILES = frozenset(
    {"snapshots.jsonl", "shadow_ledger.json", "predictions.json"}
)


def _has_pit_verified_ncaa_sportsbook_odds(
    odds_quoted_at_utc_ms: int | None,
    known_at_utc_ms: int,
    *,
    is_replay: bool,
    clock_mode: str,
) -> bool:
    if isinstance(odds_quoted_at_utc_ms, bool):
        return False
    if is_replay or clock_mode != CLOCK_MODE_LIVE_WALL:
        return (
            isinstance(odds_quoted_at_utc_ms, int)
            and 0 < odds_quoted_at_utc_ms <= known_at_utc_ms
        )
    if odds_quoted_at_utc_ms is None:
        return True
    return isinstance(odds_quoted_at_utc_ms, int) and 0 < odds_quoted_at_utc_ms <= known_at_utc_ms


def _build_ncaa_shadow_ledger_payload(
    *,
    cfg: NcaaLeagueSpec,
    batch_clock_mode: str,
    batch_is_replay: bool,
    frame_sha256: str,
) -> dict[str, Any]:
    return {
        "canceled_quotes": [],
        "clock_mode": batch_clock_mode,
        "division": cfg.division,
        "execution_mode": EXECUTION_MODE,
        "filled_positions": [],
        "is_replay": batch_is_replay,
        "last_applied_frame_sha256": frame_sha256,
        "league": cfg.league,
        "model_id": cfg.model_id,
        "open_maker_quotes": {},
        "spec_sha256": cfg.sha256(),
        "spec_version": cfg.spec_version,
    }


def _validate_ncaa_state_dir_for_write(
    state_dir: Path,
    *,
    cfg: NcaaLeagueSpec,
    batch_clock_mode: str | None = None,
    batch_is_replay: bool | None = None,
) -> list[dict[str, Any]]:
    """Fail-closed state directory ownership & spec-version guard BEFORE any filesystem write.

    Guarantees zero bytes are created, opened, or mutated when `state_dir` belongs to an NBA
    scanner, contains filled/open/canceled shadow positions or quotes, belongs to the other
    NCAA division (`NCAAM` vs `NCAAW`), mixes live and replay clocks, or contains unknown files.
    """
    if not state_dir.exists():
        return []
    if not state_dir.is_dir():
        raise ValueError(f"Refusing to write NCAA state: {state_dir} exists and is not a directory")

    entries = sorted(state_dir.iterdir(), key=lambda p: p.name)
    if not entries:
        return []

    for entry in entries:
        if entry.name not in ALLOWED_NCAA_STATE_DIR_FILES or entry.is_dir() or not entry.is_file():
            raise ValueError(
                f"State directory ownership check failed in {state_dir}: unexpected non-NCAA entry "
                f"{entry.name!r} (allowed: {sorted(ALLOWED_NCAA_STATE_DIR_FILES)})"
            )

    snapshots_path = state_dir / "snapshots.jsonl"
    ledger_path = state_dir / "shadow_ledger.json"
    predictions_path = state_dir / "predictions.json"

    if not snapshots_path.is_file():
        raise ValueError(
            f"State directory ownership check failed in {state_dir}: non-empty state_dir "
            f"({[e.name for e in entries]}) is missing NCAA snapshots.jsonl"
        )

    existing_frames = verify_and_load_snapshots(snapshots_path)
    for line_idx, prior in enumerate(existing_frames, start=1):
        raw_prior_league = prior.get("league")
        if not isinstance(raw_prior_league, str) or not raw_prior_league.strip():
            raise ValueError(
                f"State directory ownership check failed at {snapshots_path}:{line_idx}: "
                f"existing snapshot lacks explicit NCAA 'league' (expected {cfg.league!r}; "
                "refusing to overwrite potential NBA state_dir)"
            )
        prior_league = raw_prior_league.strip().upper()
        if prior_league != cfg.league:
            raise ValueError(
                f"Cross-league state_dir collision blocked at {snapshots_path}:{line_idx}: "
                f"existing snapshots belong to {prior_league!r}, refusing to write {cfg.league!r}"
            )
        prior_spec_ver = prior.get("spec_version")
        if not isinstance(prior_spec_ver, str) or prior_spec_ver != cfg.spec_version:
            raise ValueError(
                f"State directory spec_version check failed at {snapshots_path}:{line_idx}: "
                f"existing spec_version={prior_spec_ver!r}, expected {cfg.spec_version!r}"
            )
        prior_exec_mode = prior.get("execution_mode")
        if prior_exec_mode != EXECUTION_MODE:
            raise ValueError(
                f"State directory execution_mode check failed at {snapshots_path}:{line_idx}: "
                f"existing execution_mode={prior_exec_mode!r}, expected {EXECUTION_MODE!r}"
            )
        prior_clock_mode = prior.get("clock_mode")
        prior_is_replay = prior.get("is_replay")
        if (
            batch_is_replay is not None
            and prior_is_replay is not None
            and bool(prior_is_replay) != batch_is_replay
        ):
            raise ValueError(
                f"Clock-mode mixing blocked in {state_dir}: existing snapshots have "
                f"clock_mode={prior_clock_mode!r} (is_replay={prior_is_replay}), "
                f"refusing to mix with clock_mode={batch_clock_mode!r} (is_replay={batch_is_replay})"
            )
        if batch_clock_mode is not None and prior_clock_mode and prior_clock_mode != batch_clock_mode:
            raise ValueError(
                f"Clock-mode mixing blocked in {state_dir}: existing snapshots have "
                f"clock_mode={prior_clock_mode!r}, refusing to mix with {batch_clock_mode!r}"
            )

    if ledger_path.is_file():
        try:
            existing_ledger = json.loads(ledger_path.read_text(encoding="utf-8"))
        except Exception as exc:
            raise ValueError(f"Corrupt shadow_ledger.json in {state_dir}: {exc}") from exc
        if not isinstance(existing_ledger, dict):
            raise ValueError(f"Invalid shadow_ledger.json in {state_dir}: expected JSON object")

        raw_ledger_league = existing_ledger.get("league")
        if not isinstance(raw_ledger_league, str) or raw_ledger_league.strip().upper() != cfg.league:
            raise ValueError(
                f"Shadow ledger ownership check failed in {ledger_path}: "
                f"league={raw_ledger_league!r}, expected {cfg.league!r}"
            )
        ledger_spec_ver = existing_ledger.get("spec_version")
        if not isinstance(ledger_spec_ver, str) or ledger_spec_ver != cfg.spec_version:
            raise ValueError(
                f"Shadow ledger spec_version check failed in {ledger_path}: "
                f"spec_version={ledger_spec_ver!r}, expected {cfg.spec_version!r}"
            )
        if existing_ledger.get("execution_mode") != EXECUTION_MODE:
            raise ValueError(
                f"Shadow ledger execution_mode check failed in {ledger_path}: "
                f"execution_mode={existing_ledger.get('execution_mode')!r}, expected {EXECUTION_MODE!r}"
            )
        if existing_ledger.get("last_applied_frame_sha256") != existing_frames[-1]["frame_sha256"]:
            raise ValueError(
                f"Shadow ledger frame digest mismatch in {ledger_path}: "
                f"last_applied_frame_sha256={existing_ledger.get('last_applied_frame_sha256')!r} != "
                f"snapshots tail {existing_frames[-1]['frame_sha256']!r}"
            )

        omq = existing_ledger.get("open_maker_quotes")
        if not isinstance(omq, dict) or len(omq) > 0:
            raise ValueError(
                f"Refusing to overwrite non-empty or malformed open_maker_quotes in {ledger_path}"
            )
        fp = existing_ledger.get("filled_positions")
        if not isinstance(fp, list) or len(fp) > 0:
            raise ValueError(
                f"Refusing to overwrite non-empty or malformed filled_positions in {ledger_path}"
            )
        cq = existing_ledger.get("canceled_quotes")
        if not isinstance(cq, list) or len(cq) > 0:
            raise ValueError(
                f"Refusing to overwrite non-empty or malformed canceled_quotes in {ledger_path}"
            )

        ledger_clock_mode = existing_ledger.get("clock_mode")
        ledger_is_replay = existing_ledger.get("is_replay")
        if (
            batch_is_replay is not None
            and ledger_is_replay is not None
            and bool(ledger_is_replay) != batch_is_replay
        ):
            raise ValueError(
                f"Clock-mode mixing blocked in {ledger_path}: "
                f"existing is_replay={ledger_is_replay!r} vs {batch_is_replay!r}"
            )
        if batch_clock_mode is not None and ledger_clock_mode and ledger_clock_mode != batch_clock_mode:
            raise ValueError(
                f"Clock-mode mixing blocked in {ledger_path}: "
                f"existing clock_mode={ledger_clock_mode!r} vs {batch_clock_mode!r}"
            )

    if predictions_path.is_file():
        try:
            existing_pred = json.loads(predictions_path.read_text(encoding="utf-8"))
        except Exception as exc:
            raise ValueError(f"Corrupt predictions.json in {state_dir}: {exc}") from exc
        if not isinstance(existing_pred, dict):
            raise ValueError(f"Invalid predictions.json in {state_dir}: expected JSON object")
        if existing_pred.get("schema_version") != NCAA_PREDICTION_REPORT_SCHEMA:
            raise ValueError(
                f"predictions.json schema check failed in {predictions_path}: "
                f"schema_version={existing_pred.get('schema_version')!r}, "
                f"expected {NCAA_PREDICTION_REPORT_SCHEMA!r}"
            )
        raw_pred_league = existing_pred.get("league")
        if not isinstance(raw_pred_league, str) or raw_pred_league.strip().upper() != cfg.league:
            raise ValueError(
                f"predictions.json league check failed in {predictions_path}: "
                f"league={raw_pred_league!r}, expected {cfg.league!r}"
            )

    return existing_frames


def persist_ncaa_prediction_state_dir(
    state_dir: Path,
    prediction_batch: dict[str, Any],
    *,
    captured_utc_ms: int,
    date_iso: str,
    spec: NcaaLeagueSpec | None = None,
) -> dict[str, Any]:
    """Persist NCAA predictions into Monday's hash-chained `snapshots.jsonl` + `shadow_ledger.json`.

    Idempotent deduplication: if the tail frame in `snapshots.jsonl` already has the exact
    same `(league, date_iso, predictions, skipped_games)` payload digest, returns the existing
    verified frame receipt without appending duplicate frames!
    """
    league = str(prediction_batch["league"])
    cfg = spec or get_ncaa_league_spec(league)
    if cfg.league != league.strip().upper():
        raise ValueError(
            f"prediction_batch league {league!r} does not match spec league {cfg.league!r}"
        )

    batch_clock_mode = str(
        prediction_batch.get("clock_mode") or CLOCK_MODE_EXPLICIT_REPLAY
    )
    if batch_clock_mode not in VALID_NCAA_CLOCK_MODES:
        raise ValueError(f"Invalid prediction_batch clock_mode '{batch_clock_mode}'")
    batch_is_replay = bool(
        prediction_batch.get("is_replay", batch_clock_mode != CLOCK_MODE_LIVE_WALL)
    )
    if batch_is_replay != (batch_clock_mode != CLOCK_MODE_LIVE_WALL):
        raise ValueError(
            f"Inconsistent clock_mode={batch_clock_mode!r} vs is_replay={batch_is_replay!r}"
        )
    fetch_completed_ms = prediction_batch.get("fetch_completed_at_utc_ms")
    fetch_completed_iso = (
        format_utc_iso(int(fetch_completed_ms))
        if isinstance(fetch_completed_ms, int) and not isinstance(fetch_completed_ms, bool)
        else None
    )

    # Validate ownership, spec_version, ledger emptiness, and clock-mode BEFORE creating or mutating any file!
    existing_frames = _validate_ncaa_state_dir_for_write(
        state_dir,
        cfg=cfg,
        batch_clock_mode=batch_clock_mode,
        batch_is_replay=batch_is_replay,
    )

    state_dir.mkdir(parents=True, exist_ok=True)
    snapshots_path = state_dir / "snapshots.jsonl"
    ledger_path = state_dir / "shadow_ledger.json"
    predictions_path = state_dir / "predictions.json"

    content_fingerprint = sha256_jcs_value(
        {
            "clock_mode": batch_clock_mode,
            "date_iso": date_iso,
            "is_replay": batch_is_replay,
            "league": cfg.league,
            "predictions": prediction_batch["predictions"],
            "skipped_games": prediction_batch["skipped_games"],
            "spec_sha256": cfg.sha256(),
        }
    )

    if existing_frames and existing_frames[-1].get("content_sha256") == content_fingerprint:
        tail = existing_frames[-1]
        if not ledger_path.is_file():
            write_json_canonical(
                ledger_path,
                _build_ncaa_shadow_ledger_payload(
                    cfg=cfg,
                    batch_clock_mode=batch_clock_mode,
                    batch_is_replay=batch_is_replay,
                    frame_sha256=str(tail["frame_sha256"]),
                ),
            )
        return {
            "idempotent_reused": True,
            "frame_count": len(existing_frames),
            "frame_sha256": tail["frame_sha256"],
            "content_sha256": content_fingerprint,
            "clock_mode": batch_clock_mode,
            "is_replay": batch_is_replay,
            "snapshots_path": snapshots_path.name,
            "ledger_path": ledger_path.name,
            "predictions_path": predictions_path.name,
        }

    prev_sha = existing_frames[-1]["frame_sha256"] if existing_frames else ("0" * 64)
    frame_body = {
        "captured_utc_ms": int(captured_utc_ms),
        "clock_mode": batch_clock_mode,
        "content_sha256": content_fingerprint,
        "date_iso": date_iso,
        "division": cfg.division,
        "execution_mode": EXECUTION_MODE,
        "fetch_completed_at_utc": fetch_completed_iso,
        "fetch_completed_at_utc_ms": (
            int(fetch_completed_ms)
            if isinstance(fetch_completed_ms, int) and not isinstance(fetch_completed_ms, bool)
            else None
        ),
        "games": prediction_batch["predictions"],
        "is_replay": batch_is_replay,
        "league": cfg.league,
        "model_id": cfg.model_id,
        "model_version": cfg.model_version,
        "prev_frame_sha256": prev_sha,
        "skip_reason_counts": prediction_batch["skip_reason_counts"],
        "skipped_games": prediction_batch["skipped_games"],
        "spec_params": cfg.to_dict(),
        "spec_sha256": cfg.sha256(),
        "spec_version": cfg.spec_version,
    }
    frame_sha = sha256_jcs_value(frame_body)
    signed_frame = {**frame_body, "frame_sha256": frame_sha}

    with snapshots_path.open("a", encoding="utf-8") as fh:
        fh.write(canonical_jcs_string(signed_frame) + "\n")

    write_json_canonical(
        ledger_path,
        _build_ncaa_shadow_ledger_payload(
            cfg=cfg,
            batch_clock_mode=batch_clock_mode,
            batch_is_replay=batch_is_replay,
            frame_sha256=frame_sha,
        ),
    )

    report_to_write = dict(prediction_batch)
    report_to_write["clock_mode"] = batch_clock_mode
    report_to_write["is_replay"] = batch_is_replay
    report_to_write["captured_utc_ms"] = int(captured_utc_ms)
    report_to_write["captured_utc"] = format_utc_iso(int(captured_utc_ms))
    report_to_write["frame_sha256"] = frame_sha
    report_to_write["report_sha256"] = sha256_jcs_value(report_to_write)
    write_json_canonical(predictions_path, report_to_write)

    return {
        "idempotent_reused": False,
        "frame_count": len(existing_frames) + 1,
        "frame_sha256": frame_sha,
        "content_sha256": content_fingerprint,
        "clock_mode": batch_clock_mode,
        "is_replay": batch_is_replay,
        "snapshots_path": snapshots_path.name,
        "ledger_path": ledger_path.name,
        "predictions_path": predictions_path.name,
    }


def build_ncaa_monday_v3_projection(
    frame: dict[str, Any],
    *,
    now_utc_ms: int | None = None,
) -> dict[str, Any]:
    """Build local research tables. The legacy CLI path never carries live stream batches."""
    league = str(frame.get("league") or "").upper()
    cfg = get_ncaa_league_spec(league)
    frame_sha = str(frame.get("frame_sha256") or "")
    spec_sha = str(frame.get("spec_sha256") or "")
    if not all(re.fullmatch(r"[0-9a-fA-F]{64}", value) for value in (frame_sha, spec_sha)):
        raise ValueError("Valid 64-hex frame_sha256 and spec_sha256 required for NCAA research ETL")

    captured_ms = int(frame["captured_utc_ms"])
    obs_iso = format_utc_iso(captured_ms)
    now_iso = format_utc_iso(int(now_utc_ms if now_utc_ms is not None else captured_ms))
    date_iso = str(frame["date_iso"])
    year_month = date_iso[:7]
    lg_low = cfg.league.lower()
    frame_clock_mode = str(frame.get("clock_mode") or CLOCK_MODE_EXPLICIT_REPLAY)
    frame_is_replay = bool(
        frame.get("is_replay", frame_clock_mode != CLOCK_MODE_LIVE_WALL)
    )
    source_system = (
        f"monday:python-{lg_low}-pit-predictor:replay"
        if frame_is_replay
        else f"monday:python-{lg_low}-pit-predictor:live"
    )

    program_id = f"src:program:{lg_low}-d1-pregame-pit-l2-v1:{year_month}"
    venues = [
        {
            "key": "src:market:espn-d1-model-reference",
            "properties": {
                "title": "Monday NCAA D1 Pre-Game PIT Model Reference Surface",
                "venueCode": "monday-pit-model",
                "kind": "broker",
                "exchangeModel": "cex",
                "timeRegime": "continuous_clob",
                "capabilities": {"supportsPostOnly": false_bool(), "supportsBatchOrders": false_bool()},
                "settlementModel": "internal_ledger",
                "custodyModel": "custodial",
                "rulesVersion": cfg.model_id,
                "status": "active",
            },
        }
    ]
    underlyings: list[dict[str, Any]] = [
        {
            "key": "src:underlying:USD",
            "properties": {
                "title": "US Dollar (USD)",
                "symbol": "USD",
                "kind": "fiat",
                "assetClass": "fiat",
            },
        }
    ]
    instruments: list[dict[str, Any]] = []
    markets: list[dict[str, Any]] = []
    regimes: list[dict[str, Any]] = []
    opportunities: list[dict[str, Any]] = []
    target_underlying_refs: list[str] = []

    for g in frame.get("games") or []:
        eid = str(g["espn_event_id"])
        g_date = str(g["date_iso"])
        g_date_compact = g_date.replace("-", "")
        away_id = str(g["away_team"])
        home_id = str(g["home_team"])
        away_num = away_id.split(":")[-1]
        home_num = home_id.split(":")[-1]
        away_abbr = str(g.get("away_team_abbr") or away_num)
        home_abbr = str(g.get("home_team_abbr") or home_num)
        known_iso = str(g["known_at_utc"])
        tipoff_iso = str(g["tipoff_utc"])
        neutral = bool(g.get("neutral_site", False))
        sep = "vs" if neutral else "@"

        u_id = f"src:underlying:{lg_low}:{g_date}:{eid}"
        target_underlying_refs.append(u_id)
        underlyings.append(
            {
                "key": u_id,
                "properties": {
                    "title": f"{cfg.league} {g_date} {away_abbr} {sep} {home_abbr} Official Game Winner",
                    "symbol": f"{cfg.league}-{g_date_compact}-{eid}",
                    "kind": "world_event",
                    "assetClass": "prediction_market",
                    "eventOutcomeSpace": [away_id, home_id],
                    "expectedResolutionAt": tipoff_iso,
                    "eventCheckpoint": {
                        "domainArchetype": "pre_event_parity",
                        "lifecycleStage": "pre_event",
                        "windowRegime": "quiescent_safe",
                        "checkpointCode": "PREGAME_KNOWN_AT_VERIFIED",
                        "invalidationShock": False,
                        "domainContextJson": canonical_jcs_string(
                            {
                                "league": cfg.league,
                                "division": cfg.division,
                                "clockMode": frame_clock_mode,
                                "isReplay": frame_is_replay,
                                "neutralSite": neutral,
                                "awayTeamId": away_id,
                                "homeTeamId": home_id,
                                "tipoffUtc": tipoff_iso,
                            }
                        ),
                        "observedAt": known_iso,
                        "knownAt": known_iso,
                    },
                },
            }
        )

        away_inst_id = f"src:instrument:{lg_low}:{g_date}:{eid}:{away_num}"
        home_inst_id = f"src:instrument:{lg_low}:{g_date}:{eid}:{home_num}"
        sides = [
            (away_id, away_num, away_abbr, away_inst_id, home_inst_id, float(g["predicted_away_win_prob"])),
            (home_id, home_num, home_abbr, home_inst_id, away_inst_id, float(g["predicted_home_win_prob"])),
        ]
        for team_id, team_num, team_abbr, inst_id, peer_inst_id, win_prob in sides:
            rules_digest = sha256_jcs_value(
                {
                    "division": cfg.division,
                    "espn_event_id": eid,
                    "includes_overtime": True,
                    "league": cfg.league,
                    "outcome_team_id": team_id,
                }
            )
            instruments.append(
                {
                    "key": inst_id,
                    "properties": {
                        "title": f"{cfg.league} {g_date} {away_abbr}{sep}{home_abbr} — {team_abbr} Wins (Incl. OT)",
                        "underlyingRef": u_id,
                        "quoteUnderlyingRef": "src:underlying:USD",
                        "parityPeerRefs": [peer_inst_id],
                        "productKind": "prediction_outcome",
                        "payoffShape": "binary_event",
                        "status": "trading",
                        "predictionSpec": {
                            "eventId": str(g["poly_slug"]),
                            "marketId": f"{g['poly_slug']}:{team_num}",
                            "outcomeId": team_id,
                            "resolutionOracle": f"Official-{cfg.league}-Final-Score",
                            "resolutionSource": f"ESPN / NCAA Official {cfg.division} Final Score (Includes Overtime)",
                            "ruleBasisRiskLevel": "low",
                            "rulesDigest": rules_digest,
                            "closesAt": tipoff_iso,
                            "resolutionState": "open",
                        },
                    },
                }
            )
            mkt_id = f"src:market:model:{lg_low}:{g_date}:{eid}:{team_num}"
            markets.append(
                {
                    "key": mkt_id,
                    "properties": {
                        "title": f"{cfg.league} Pre-Game PIT Model {away_abbr}{sep}{home_abbr} ({team_abbr})",
                        "venueRef": "src:market:espn-d1-model-reference",
                        "instrumentRef": inst_id,
                        "venueSymbol": f"{cfg.league}-{g_date_compact}-{eid}-{team_num}",
                        "marketMechanism": "rfq",
                        "timeRegime": "continuous_clob",
                        "feePpm": 0,
                        "status": "trading",
                    },
                }
            )
            prob_str = f"{win_prob:.6f}".rstrip("0").rstrip(".") or "0"
            regimes.append(
                {
                    "key": f"src:regime:model:{lg_low}:{g_date}:{eid}:{team_num}",
                    "properties": {
                        "title": f"{cfg.league} PIT Forecast {away_abbr}{sep}{home_abbr} [{team_abbr}]",
                        "marketRef": mkt_id,
                        "regimeState": "normal",
                        "midPrice": prob_str,
                        "pricingSurface": {"markPrice": prob_str, "probabilitySum": 1.0},
                        "eventAt": known_iso,
                        "knownAt": known_iso,
                        "sourceSystem": source_system,
                        "evidenceDigest": frame_sha,
                    },
                }
            )
            opp_id = f"src:opp:{lg_low}:{g_date}:{eid}:{team_num}"
            uncertainty = round(math.sqrt(max(win_prob * (1.0 - win_prob), 0.0)) * 0.10, 6)
            opportunities.append(
                {
                    "key": opp_id,
                    "properties": {
                        "title": f"{cfg.league} {away_abbr}{sep}{home_abbr} [{team_abbr}] Pre-Game WinProb={win_prob:.4f} (neutral={neutral})",
                        "programRef": program_id,
                        "paradigm": "prediction_parity",
                        "opportunityFamily": "prediction_arb",
                        "horizonKind": "until_resolution",
                        "principal": {"assetId": "USD", "amount": "0"},
                        "estimatedEdgeBps": 0.0,
                        "estimatedCostBps": 0.0,
                        "costCoverage": "complete",
                        "costBreakdown": {"totalCostBps": 0.0, "coverage": "complete"},
                        "forecastAssessment": {
                            "domainArchetype": "pre_event_parity",
                            "modelId": cfg.model_id,
                            "modelArtifactDigest": spec_sha,
                            "marketAnchorProb": win_prob,
                            "posteriorProb": win_prob,
                            "uncertaintyProb": uncertainty,
                            "posteriorShiftBps": 0.0,
                            "windowRegime": "quiescent_safe",
                            "invalidationShockVeto": False,
                            "recommendedExecutionTier": "no_trade",
                            "cancelBeforeLiveResume": True,
                            "causalSummary": (
                                f"{cfg.league} strict-PIT pre-game forecast ({g.get('calibration_mode')}, "
                                f"clockMode={frame_clock_mode}, isReplay={frame_is_replay}, "
                                f"neutralSite={neutral}, knownAt={known_iso} < tipoff={tipoff_iso})"
                            ),
                            "assessedAt": known_iso,
                        },
                        "riskState": "rejected",
                        "rejectionReason": "no_gross_edge",
                        "atomicRequired": False,
                        "isBenchmark": True,
                        "executable": False,
                        "detectedAt": known_iso,
                        "knownAt": known_iso,
                        "sourceSystem": source_system,
                        "evidenceDigest": frame_sha,
                    },
                }
            )

    programs = [
        {
            "key": program_id,
            "properties": {
                "title": f"{cfg.league} Division I Pre-Game Strict-PIT Forecast Program ({year_month})",
                "archetype": "EventDriven",
                "paradigm": "prediction_parity",
                "targetUnderlyingRefs": target_underlying_refs,
                "objective": (
                    f"Read-only {cfg.division} pre-game win-probability forecasting with neutral-site "
                    f"home-advantage zeroing and strict knownAt < tipoff_utc anti-leakage ({EXECUTION_MODE})"
                ),
                "executionRules": {"toxicityGuardMode": "pull_quotes", "legFailurePolicy": "passive_flatten"},
                "applicableRegimes": ["normal"],
                "codeDigest": spec_sha,
                "parameterDigest": spec_sha,
                "knownAt": obs_iso,
            },
        }
    ]

    tables = {
        "ExecutionVenue": venues,
        "Underlying": underlyings,
        "Instrument": instruments,
        "Market": markets,
        "MarketRegime": regimes,
        "PlaybookProgram": programs,
        "Opportunity": opportunities,
    }
    projection = {
        "schema_version": NCAA_MONDAY_V3_PROJECTION_SCHEMA,
        "ontology_write_blocked": True,
        "execution_mode": EXECUTION_MODE,
        "clock_mode": frame_clock_mode,
        "is_replay": frame_is_replay,
        "fetch_completed_at_utc_ms": frame.get("fetch_completed_at_utc_ms"),
        "fetch_completed_at_utc": frame.get("fetch_completed_at_utc"),
        "executable": False,
        "league": cfg.league,
        "division": cfg.division,
        "observed_iso": obs_iso,
        "now_iso": now_iso,
        "frame_sha256": frame_sha,
        "program_id": program_id,
        "game_count": len(frame.get("games") or []),
        "spec_sha256": spec_sha,
        "research_tables": tables,
        "row_counts": {name: len(records) for name, records in tables.items()},
    }
    projection["projection_sha256"] = sha256_jcs_value(projection)
    return projection


def _write_ncaa_research_snapshot(
    path: Path, snapshot: dict[str, Any], *, state_dir: Path | None = None
) -> None:
    tables = snapshot.get("research_tables")
    if (
        snapshot.get("schema_version") != NCAA_MONDAY_V3_PROJECTION_SCHEMA
        or snapshot.get("ontology_write_blocked") is not True
        or snapshot.get("executable") is not False
        or {"ordered_batches", "batches", "source", "stream", "rows", "submit_stream_batch"}.intersection(snapshot)
        or not isinstance(tables, dict)
        or any(name.endswith("Source") or f"{name}Source" in FORBIDDEN_LIVE_SHADOW_SOURCES for name in tables)
    ):
        raise ValueError("NCAA output requires a local research snapshot with Ontology writes blocked")
    write_ncaa_export(path, snapshot, state_dir=state_dir)


def false_bool() -> bool:
    return False


def resolve_ncaa_outcomes_from_schedule_games(
    games_meta: list[dict[str, Any]],
    schedule_games: list[NcaaScheduleGame],
    *,
    spec: NcaaLeagueSpec,
) -> tuple[dict[str, GameOutcome], list[dict[str, Any]]]:
    """Match predicted NCAA games against verified schedule outcomes fail-closed.

    Invariants:
      1. When `meta` carries a non-empty authoritative `game_id`, matches STRICTLY by
         `by_game_id.get(gid)` ONLY (never falling back to `by_slug`), preventing same-day
         same-team cross-ID collisions.
      2. When `game_id` is absent (`None` / `""`, legacy compatibility path only), matches
         by `poly_slug` ONLY if it maps to a single unique schedule game (`len > 1` fails
         closed with `ambiguous_slug_match`).
      3. Requires a positive integer `authoritative_tipoff_utc_ms` on every finalized game
         (`missing_authoritative_tipoff` otherwise) and rejects any prediction whose
         `known_at_utc_ms >= authoritative_tipoff_utc_ms` (`prediction_not_before_authoritative_tipoff`).
    """
    deduped_sched = deduplicate_ncaa_games(schedule_games)
    by_game_id: dict[str, NcaaScheduleGame] = {}
    by_slug_list: dict[str, list[NcaaScheduleGame]] = defaultdict(list)
    for sg in deduped_sched:
        if sg.league != spec.league:
            raise ValueError(
                f"Cross-league schedule outcome contamination: {sg.league} != {spec.league}"
            )
        by_game_id[sg.canonical_game_id] = sg
        by_slug_list[sg.poly_slug].append(sg)

    resolved: dict[str, GameOutcome] = {}
    issues: list[dict[str, Any]] = []
    deduped_meta_by_slug: dict[str, dict[str, Any]] = {}
    meta_slug_by_gid: dict[str, str] = {}
    for meta in games_meta:
        slug = str(meta.get("poly_slug") or "").strip()
        if not slug:
            continue
        raw_gid = meta.get("game_id")
        gid = str(raw_gid).strip() if raw_gid is not None else ""
        if gid:
            prior_slug = meta_slug_by_gid.get(gid)
            if prior_slug and prior_slug != slug:
                prior_meta = deduped_meta_by_slug.get(prior_slug)
                if prior_meta is not None and str(prior_meta.get("game_id") or "").strip() == gid:
                    deduped_meta_by_slug.pop(prior_slug, None)
            meta_slug_by_gid[gid] = slug
        elif slug in deduped_meta_by_slug:
            continue
        deduped_meta_by_slug[slug] = meta

    expected_gid_prefix = f"{spec.league.lower()}:espn:"
    for slug, meta in deduped_meta_by_slug.items():
        raw_gid = meta.get("game_id")
        gid = str(raw_gid).strip() if raw_gid is not None else ""
        meta_lg = str(meta.get("league") or spec.league).strip().upper()
        if meta_lg != spec.league:
            issues.append(
                {
                    "poly_slug": slug,
                    "game_id": gid,
                    "expected_league": spec.league,
                    "meta_league": meta_lg,
                    "reason": "league_identity_mismatch",
                }
            )
            continue

        sg: NcaaScheduleGame | None = None
        if gid:
            if not gid.lower().startswith(expected_gid_prefix):
                issues.append(
                    {
                        "poly_slug": slug,
                        "game_id": gid,
                        "expected_prefix": expected_gid_prefix,
                        "reason": "league_identity_mismatch",
                    }
                )
                continue
            sg = by_game_id.get(gid)
            if sg is None:
                issues.append({"poly_slug": slug, "game_id": gid, "reason": "game_not_found_on_espn"})
                continue
        else:
            exact_matches = by_slug_list.get(slug, [])
            if len(exact_matches) > 1:
                issues.append({"poly_slug": slug, "game_id": "", "reason": "ambiguous_slug_match"})
                continue
            if len(exact_matches) == 1:
                sg = exact_matches[0]
            else:
                prefix_matches = [
                    cand for cand in deduped_sched if cand.poly_slug.startswith(f"{slug}-")
                ]
                if len(prefix_matches) > 1:
                    issues.append(
                        {"poly_slug": slug, "game_id": "", "reason": "ambiguous_slug_match"}
                    )
                    continue
                if len(prefix_matches) == 1:
                    sg = prefix_matches[0]
            if sg is None:
                issues.append({"poly_slug": slug, "game_id": "", "reason": "game_not_found_on_espn"})
                continue

        if sg.status == "postponed":
            issues.append({"poly_slug": slug, "game_id": sg.canonical_game_id, "reason": "game_postponed"})
            continue
        if sg.status == "cancelled":
            issues.append({"poly_slug": slug, "game_id": sg.canonical_game_id, "reason": "game_cancelled"})
            continue
        if sg.status == "forfeited":
            issues.append({"poly_slug": slug, "game_id": sg.canonical_game_id, "reason": "game_forfeited"})
            continue
        if sg.status == "rescheduled":
            issues.append({"poly_slug": slug, "game_id": sg.canonical_game_id, "reason": "game_rescheduled"})
            continue
        if sg.status == "suspended":
            issues.append({"poly_slug": slug, "game_id": sg.canonical_game_id, "reason": "game_suspended"})
            continue
        if sg.status != "final" or sg.winner_team_id is None:
            issues.append({"poly_slug": slug, "game_id": sg.canonical_game_id, "reason": "not_yet_settled"})
            continue

        expected_away = str(meta.get("away_team") or "")
        expected_home = str(meta.get("home_team") or "")
        if (sg.away_team_id, sg.home_team_id) != (expected_away, expected_home):
            issues.append(
                {
                    "poly_slug": slug,
                    "game_id": sg.canonical_game_id,
                    "expected_teams": [expected_away, expected_home],
                    "actual_teams": [sg.away_team_id, sg.home_team_id],
                    "reason": "team_identity_mismatch",
                }
            )
            continue

        auth_tip_ms = sg.tipoff_utc_ms if sg.time_valid else None
        if (
            not isinstance(auth_tip_ms, int)
            or isinstance(auth_tip_ms, bool)
            or auth_tip_ms <= 0
        ):
            issues.append(
                {
                    "poly_slug": slug,
                    "game_id": sg.canonical_game_id,
                    "authoritative_tipoff_utc_ms": auth_tip_ms,
                    "reason": "missing_authoritative_tipoff",
                }
            )
            continue

        candidate_outcome = GameOutcome(
            poly_slug=slug,
            date_iso=sg.slate_date_iso,
            away_team=sg.away_team_id,
            home_team=sg.home_team_id,
            winner_team=sg.winner_team_id,
            away_score=sg.away_score,
            home_score=sg.home_score,
            settled_utc_ms=sg.available_at_utc_ms(spec),
            espn_verified=True,
            poly_verified=False,
            kalshi_verified=False,
            status="final",
            authoritative_tipoff_utc_ms=auth_tip_ms,
            game_id=sg.canonical_game_id,
        )

        if "known_at_utc_ms" in meta or "tipoff_utc_ms" in meta:
            val_meta = dict(meta)
            if not val_meta.get("game_id"):
                val_meta["game_id"] = sg.canonical_game_id
            tip_err = _validate_outcome_for_prediction_row(
                val_meta, candidate_outcome, default_league=spec.league
            )
            if tip_err is not None:
                issues.append(
                    {
                        "poly_slug": slug,
                        "game_id": sg.canonical_game_id,
                        "known_at_utc_ms": meta.get("known_at_utc_ms"),
                        "scheduled_tipoff_utc_ms": meta.get("tipoff_utc_ms"),
                        "authoritative_tipoff_utc_ms": auth_tip_ms,
                        "reason": tip_err,
                    }
                )
                continue

        resolved[slug] = candidate_outcome
    return resolved, issues


def _is_valid_ncaa_prob(p: Any) -> bool:
    return isinstance(p, (int, float)) and not isinstance(p, bool) and math.isfinite(float(p)) and 0.0 < float(p) < 1.0


def compute_ncaa_calibration_summary(
    latest_pregame_by_slug: dict[str, dict[str, Any]],
    outcomes: dict[str, GameOutcome],
) -> dict[str, Any]:
    """Compute Brier, Log-Loss, Accuracy, 5-bin calibration curve, and neutral/campus splits."""
    calibrated_pairs: list[tuple[float, float, bool]] = []
    zero_fit_pairs: list[tuple[float, float, bool]] = []
    reconciled_rows: list[dict[str, Any]] = []
    outcomes_by_gid = _build_outcomes_by_game_id(outcomes)

    for slug in sorted(latest_pregame_by_slug):
        g = latest_pregame_by_slug[slug]
        if not isinstance(g, dict):
            continue
        candidate_row = (
            g
            if ("clock_window" in g and "poly_slug" in g)
            else {
                **g,
                "clock_window": g.get("clock_window", "pre_game_safe"),
                "poly_slug": g.get("poly_slug", slug),
            }
        )
        if not _is_valid_pregame_forecast_row(candidate_row):
            continue
        out = _lookup_outcome_for_prediction_row(
            slug, candidate_row, outcomes, outcomes_by_gid
        )
        if out is None or str(out.status or "").strip().lower() != "final":
            continue
        if _validate_outcome_for_prediction_row(candidate_row, out) is not None:
            continue
        away_id = str(g.get("away_team") or "")
        home_id = str(g.get("home_team") or "")
        if out.winner_team not in (away_id, home_id):
            continue

        y_away = 1.0 if out.winner_team == away_id else 0.0
        neutral = bool(g.get("neutral_site", False))
        away_rep = g.get("away_report") or {}
        p_cal = away_rep.get("fair_prob_l2", g.get("predicted_away_win_prob"))
        p_zf = away_rep.get("zero_fit_elo_prob", g.get("zero_fit_away_win_prob"))

        if _is_valid_ncaa_prob(p_cal):
            calibrated_pairs.append((float(p_cal), y_away, neutral))
            pred_winner = away_id if float(p_cal) >= 0.5 else home_id
            reconciled_rows.append(
                {
                    "game_id": g.get("game_id"),
                    "espn_event_id": g.get("espn_event_id"),
                    "poly_slug": slug,
                    "league": g.get("league"),
                    "date_iso": g.get("date_iso"),
                    "tipoff_utc": g.get("tipoff_utc"),
                    "authoritative_tipoff_utc": (
                        format_utc_iso(int(out.authoritative_tipoff_utc_ms))
                        if isinstance(out.authoritative_tipoff_utc_ms, int)
                        else None
                    ),
                    "authoritative_tipoff_utc_ms": out.authoritative_tipoff_utc_ms,
                    "known_at_utc": g.get("known_at_utc"),
                    "neutral_site": neutral,
                    "away_team": away_id,
                    "home_team": home_id,
                    "away_team_abbr": g.get("away_team_abbr"),
                    "home_team_abbr": g.get("home_team_abbr"),
                    "away_team_name": g.get("away_team_name"),
                    "home_team_name": g.get("home_team_name"),
                    "predicted_away_win_prob": round(float(p_cal), 6),
                    "predicted_home_win_prob": round(1.0 - float(p_cal), 6),
                    "zero_fit_away_win_prob": round(float(p_zf), 6) if _is_valid_ncaa_prob(p_zf) else None,
                    "predicted_winner_team": pred_winner,
                    "actual_winner_team": out.winner_team,
                    "away_score": out.away_score,
                    "home_score": out.home_score,
                    "correct": pred_winner == out.winner_team,
                    "brier_loss": round((float(p_cal) - y_away) ** 2, 6),
                }
            )
        if _is_valid_ncaa_prob(p_zf):
            zero_fit_pairs.append((float(p_zf), y_away, neutral))

    def _summarize_slice(pairs: list[tuple[float, float, bool]]) -> dict[str, Any]:
        if not pairs:
            return {"n": 0, "brier": None, "log_loss": None, "accuracy": None, "coin_flip_brier_skill": None}
        n = len(pairs)
        brier = sum((p - y) ** 2 for p, y, _ in pairs) / n
        ll = 0.0
        correct = 0
        for p, y, _ in pairs:
            cp = min(max(p, 1e-6), 1.0 - 1e-6)
            ll += -(y * math.log(cp) + (1.0 - y) * math.log(1.0 - cp))
            if (p >= 0.5 and y == 1.0) or (p < 0.5 and y == 0.0):
                correct += 1
        return {
            "n": n,
            "brier": round(brier, 6),
            "log_loss": round(ll / n, 6),
            "accuracy": round(correct / n, 4),
            "coin_flip_brier_skill": round(1.0 - (brier / 0.25), 6),
        }

    bins_edges = [(0.0, 0.2), (0.2, 0.4), (0.4, 0.6), (0.6, 0.8), (0.8, 1.000001)]
    calibration_bins: list[dict[str, Any]] = []
    for lo, hi in bins_edges:
        in_bin = [(p, y) for p, y, _ in calibrated_pairs if lo <= p < hi]
        label = f"[{lo:.1f}, {min(hi, 1.0):.1f}{']' if hi > 1.0 else ')'}"
        if not in_bin:
            calibration_bins.append(
                {"bucket": label, "n": 0, "mean_pred_away_prob": None, "empirical_away_win_rate": None}
            )
        else:
            calibration_bins.append(
                {
                    "bucket": label,
                    "n": len(in_bin),
                    "mean_pred_away_prob": round(sum(p for p, _ in in_bin) / len(in_bin), 4),
                    "empirical_away_win_rate": round(sum(y for _, y in in_bin) / len(in_bin), 4),
                }
            )

    return {
        "reconciled_game_count": len(calibrated_pairs),
        "calibrated_model": _summarize_slice(calibrated_pairs),
        "zero_fit_elo_control": _summarize_slice(zero_fit_pairs),
        "by_venue_type": {
            "campus_home_away": _summarize_slice([t for t in calibrated_pairs if not t[2]]),
            "neutral_site": _summarize_slice([t for t in calibrated_pairs if t[2]]),
        },
        "calibration_bins": calibration_bins,
        "reconciled_games": reconciled_rows,
    }


def backfill_ncaa_outcomes_for_state_dir(
    state_dir: Path,
    *,
    outcomes: dict[str, GameOutcome] | None = None,
    fetch_live_outcomes: bool = False,
    max_workers: int = 8,
    fetch_fn: Any = fetch_json_https,
) -> dict[str, Any]:
    """Reconcile an NCAA `state_dir` using Monday's `settle_shadow_state_dir` + NCAA calibration."""
    frames = verify_and_load_snapshots(state_dir / "snapshots.jsonl")
    leagues = {str(f.get("league") or "").upper() for f in frames if f.get("league")}
    if len(leagues) != 1:
        raise ValueError(
            f"Expected single NCAA league in {state_dir / 'snapshots.jsonl'}, got {sorted(leagues)}"
        )
    spec = get_ncaa_league_spec(next(iter(leagues)))

    latest_pregame_by_slug: dict[str, dict[str, Any]] = {}
    pregame_slug_by_game_id: dict[str, str] = {}
    all_skipped_by_id: dict[str, dict[str, Any]] = {}
    frame_dates: set[str] = set()
    for f in frames:
        frame_league = str(f.get("league") or spec.league).strip()
        frame_clock_mode = f.get("clock_mode")
        frame_is_replay = f.get("is_replay")
        if f.get("date_iso"):
            frame_dates.add(str(f["date_iso"]))
        for g in f.get("games") or []:
            if isinstance(g, dict):
                if g.get("date_iso"):
                    frame_dates.add(str(g["date_iso"]))
                if g.get("date_utc"):
                    frame_dates.add(str(g["date_utc"]))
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
                if frame_clock_mode and not row.get("clock_mode"):
                    row["clock_mode"] = frame_clock_mode
                if frame_is_replay is not None and row.get("is_replay") is None:
                    row["is_replay"] = bool(frame_is_replay)
                latest_pregame_by_slug[slug_str] = row
        for sk in f.get("skipped_games") or []:
            if isinstance(sk, dict):
                if sk.get("date_iso"):
                    frame_dates.add(str(sk["date_iso"]))
                if sk.get("date_utc"):
                    frame_dates.add(str(sk["date_utc"]))
                if sk.get("game_id"):
                    all_skipped_by_id[str(sk["game_id"])] = sk

    dates: set[str] = set(frame_dates)
    for g in latest_pregame_by_slug.values():
        if g.get("date_iso"):
            dates.add(str(g["date_iso"]))
        if g.get("date_utc"):
            dates.add(str(g["date_utc"]))
    valid_dates = sorted(d for d in dates if d and d != "0000-00-00")

    unresolved_issues: list[dict[str, Any]] = []
    if outcomes is None:
        if not fetch_live_outcomes:
            raise ValueError("Provide either `outcomes` or `fetch_live_outcomes=True`")
        if valid_dates and latest_pregame_by_slug:
            min_d = shift_iso_date(valid_dates[0], -1)
            max_d = shift_iso_date(valid_dates[-1], 1)
            _, sched_games = fetch_espn_ncaa_schedule_window(
                spec.league, min_d, max_d, max_workers=max_workers, fetch_fn=fetch_fn
            )
            outcomes, unresolved_issues = resolve_ncaa_outcomes_from_schedule_games(
                list(latest_pregame_by_slug.values()), sched_games, spec=spec
            )
        else:
            outcomes = {}

    base_settlement = settle_shadow_state_dir(
        state_dir,
        outcomes=outcomes,
        spec=NbaBacktestSpec(),
        unresolved_issues=unresolved_issues,
    )
    merged_issues = list(base_settlement["unresolved_outcome_issues"])
    ncaa_calibration = compute_ncaa_calibration_summary(latest_pregame_by_slug, outcomes)
    predicted_game_keys = {
        (str(g.get("game_id") or "").strip() or slug)
        for slug, g in latest_pregame_by_slug.items()
    }
    reconciled_game_keys = {
        (str(r.get("game_id") or "").strip() or str(r["poly_slug"]))
        for r in ncaa_calibration["reconciled_games"]
    }
    unresolved_game_keys = predicted_game_keys - reconciled_game_keys
    assert len(reconciled_game_keys) + len(unresolved_game_keys) == len(latest_pregame_by_slug)

    clock_modes = sorted({str(f["clock_mode"]) for f in frames if f.get("clock_mode")})
    replay_flags = sorted(
        {bool(f["is_replay"]) for f in frames if f.get("is_replay") is not None}
    )
    if len(clock_modes) > 1 or len(replay_flags) > 1:
        raise ValueError(
            f"Mixed live/replay clock modes detected in {state_dir / 'snapshots.jsonl'}: "
            f"clock_modes={clock_modes}, is_replay={replay_flags}"
        )

    report = {
        "schema_version": NCAA_BACKFILL_REPORT_SCHEMA,
        "execution_mode": EXECUTION_MODE,
        "clock_mode": clock_modes[0] if len(clock_modes) == 1 else (clock_modes or None),
        "is_replay": replay_flags[0] if len(replay_flags) == 1 else None,
        "league": spec.league,
        "division": spec.division,
        "model_id": spec.model_id,
        "model_version": spec.model_version,
        "frame_count": base_settlement["frame_count"],
        "latest_frame_sha256": base_settlement["latest_frame_sha256"],
        "predicted_pregame_games": len(latest_pregame_by_slug),
        "skipped_pregame_games": len(all_skipped_by_id),
        "skip_reason_counts": dict(
            sorted(Counter(str(s.get("skip_reason", "unknown")) for s in all_skipped_by_id.values()).items())
        ),
        "reconciled_final_games": len(reconciled_game_keys),
        "unresolved_or_nonfinal_games": len(unresolved_game_keys),
        "unresolved_outcome_issues": merged_issues,
        "settlement_report_sha256": base_settlement["report_sha256"],
        "settlement_forecast_metrics": base_settlement["forecast_metrics"],
        "ncaa_calibration": ncaa_calibration,
    }
    report["report_sha256"] = sha256_jcs_value(report)
    return report


def _validate_ncaa_date_windows(
    *,
    season_start_date: str,
    window_start_date: str,
    window_end_date: str,
    window_start_label: str,
    window_end_label: str,
    prior_season_range: tuple[str, str] | None,
) -> None:
    s_dt = dt.date.fromisoformat(season_start_date)
    ws_dt = dt.date.fromisoformat(window_start_date)
    we_dt = dt.date.fromisoformat(window_end_date)
    if ws_dt > we_dt:
        raise ValueError(
            f"{window_start_label} ({window_start_date}) must be <= {window_end_label} ({window_end_date})"
        )
    if s_dt > ws_dt:
        raise ValueError(
            f"season_start_date ({season_start_date}) must be <= {window_start_label} ({window_start_date})"
        )
    if prior_season_range is not None:
        if (
            len(prior_season_range) != 2
            or not prior_season_range[0]
            or not prior_season_range[1]
        ):
            raise ValueError(
                "prior_season_range requires both non-empty (prior_season_start, prior_season_end)"
            )
        ps_dt = dt.date.fromisoformat(prior_season_range[0])
        pe_dt = dt.date.fromisoformat(prior_season_range[1])
        if ps_dt > pe_dt:
            raise ValueError(
                f"prior_season_start ({prior_season_range[0]}) must be <= prior_season_end ({prior_season_range[1]})"
            )
        if pe_dt >= s_dt:
            raise ValueError(
                f"prior_season_end ({prior_season_range[1]}) must be < season_start_date ({season_start_date})"
            )


def _case_insensitive_parent(path: Path) -> bool:
    # Probe an existing directory on the same volume without creating a file.
    for parent in path.parents:
        if not parent.exists():
            continue
        if parent.is_mount():
            break
        alternate = parent.name.swapcase()
        if alternate != parent.name:
            alias = parent.with_name(alternate)
            return alias.exists() and parent.samefile(alias)
    return sys.platform in {"darwin", "win32"}


def _ncaa_path_key(resolved: Path) -> Path:
    # Compare canonical spellings without changing the name used for I/O.
    name = unicodedata.normalize("NFC", str(resolved))
    return Path(name.casefold() if _case_insensitive_parent(resolved) else name)


def check_ncaa_paths_unchanged(*paths: Path | None) -> None:
    for path in paths:
        if path is not None and path.resolve() != path:
            raise ValueError(f"NCAA path changed after preflight: {path}")


@contextmanager
def _ncaa_export_parent(path: Path, state_dir: Path | None) -> Iterator[int]:
    check_ncaa_paths_unchanged(path, state_dir)
    state = state_dir.stat() if state_dir is not None and state_dir.exists() else None
    # Open each component relative to its verified parent. A swapped ancestor must
    # not redirect directory creation, clock checks, temporary files or replacement.
    flags = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW
    parent = os.open(path.anchor, flags)
    try:
        for name in path.parent.parts[1:]:
            try:
                child = os.open(name, flags, dir_fd=parent)
            except FileNotFoundError:
                with suppress(FileExistsError):
                    os.mkdir(name, dir_fd=parent)
                child = os.open(name, flags, dir_fd=parent)
            os.close(parent)
            parent = child
            if state is not None and os.path.samestat(os.fstat(parent), state):
                raise ValueError(f"NCAA output path collision with --state-dir: {path}")
        if not os.path.samestat(os.fstat(parent), path.parent.stat(follow_symlinks=False)):
            raise ValueError(f"NCAA path changed after preflight: {path}")
        yield parent
    finally:
        os.close(parent)


def write_ncaa_export(path: Path, payload: dict[str, Any], *, state_dir: Path | None) -> None:
    with _ncaa_export_parent(path, state_dir) as parent:
        try:
            fd = os.open(path.name, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=parent)
        except FileNotFoundError:
            existing = None
        else:
            with os.fdopen(fd, encoding="utf-8") as fh:
                info = os.fstat(fd)
                if not stat.S_ISREG(info.st_mode):
                    raise ValueError(f"NCAA output must be a regular file: {path}")
                existing = json.load(fh) if info.st_size else None
        if isinstance(existing, dict):
            prev_replay, new_replay = existing.get("is_replay"), payload.get("is_replay")
            prev_mode, new_mode = existing.get("clock_mode"), payload.get("clock_mode")
            if (
                prev_replay is not None
                and new_replay is not None
                and bool(prev_replay) != bool(new_replay)
            ) or (prev_mode and new_mode and prev_mode != new_mode):
                raise ValueError(
                    f"Clock-mode mixing blocked on {path}: "
                    f"existing is_replay={prev_replay} ({prev_mode!r}), new is_replay={new_replay} ({new_mode!r})"
                )
        write_json_canonical(path, payload, dir_fd=parent)


def validate_ncaa_output_paths(
    state_dir: Path, *, output_json: Path | None, monday_v3_out: Path | None = None
) -> None:
    state_key = _ncaa_path_key(state_dir.resolve())
    paths: dict[str, tuple[Path, Path]] = {}
    files = [(name, state_dir / name) for name in sorted(ALLOWED_NCAA_STATE_DIR_FILES)]
    for label, path in [*files, ("--monday-v3-out", monday_v3_out), ("--output-json", output_json)]:
        if path is None:
            continue
        resolved = path.resolve()
        key = _ncaa_path_key(resolved)
        if label not in ALLOWED_NCAA_STATE_DIR_FILES and key.is_relative_to(state_key):
            raise ValueError(f"NCAA output path collision between {label} and --state-dir")
        for other_label, (other, other_key) in paths.items():
            if key == other_key or (resolved.exists() and other.exists() and resolved.samefile(other)):
                raise ValueError(f"NCAA output path collision between {label} and {other_label}")
        paths[label] = (resolved, key)


def run_ncaa_live_schedule_prediction(
    league: str,
    *,
    target_start_date: str,
    target_end_date: str,
    season_start_date: str,
    state_dir: Path,
    known_at_utc_ms: int | None = None,
    prior_season_range: tuple[str, str] | None = None,
    monday_v3_out: Path | None = None,
    output_json: Path | None = None,
    max_workers: int = 8,
    fetch_fn: Any = fetch_json_https,
    clock_fn: Any = _default_wall_clock_utc_ms,
) -> dict[str, Any]:
    """Ingest NCAA D1 season history + target schedule and emit pre-game predictions into `state_dir`.

    Post-fetch wall-clock causality invariant:
      - `fetch_completed_at_utc_ms = int(clock_fn())` is captured strictly AFTER all ESPN team
        registry and schedule HTTP fetches complete.
      - In live wall-clock mode (`known_at_utc_ms is None`), `effective_known_at_utc_ms` is set
        to `fetch_completed_at_utc_ms` (`clock_mode = "live_wall_clock"`, `is_replay = False`),
        so any game that tipped off before or during the network fetch is skipped with
        `known_at_not_before_tipoff`.
      - When `known_at_utc_ms` is explicitly supplied, outputs are stamped with
        `clock_mode = "explicit_replay_clock"`, `is_replay = True`, preventing silent mixing
        with live wall-clock frames or local research snapshots.
    """
    state_dir = state_dir.resolve()
    if monday_v3_out is not None:
        monday_v3_out = monday_v3_out.resolve()
    if output_json is not None:
        output_json = output_json.resolve()
    validate_ncaa_output_paths(state_dir, output_json=output_json, monday_v3_out=monday_v3_out)
    spec = get_ncaa_league_spec(league)
    _validate_ncaa_date_windows(
        season_start_date=season_start_date,
        window_start_date=target_start_date,
        window_end_date=target_end_date,
        window_start_label="target_start_date",
        window_end_label="target_end_date",
        prior_season_range=prior_season_range,
    )
    if known_at_utc_ms is not None and (
        isinstance(known_at_utc_ms, bool) or int(known_at_utc_ms) <= 0
    ):
        raise ValueError(f"known_at_utc_ms must be a positive int, got {known_at_utc_ms!r}")

    expected_mode = (
        CLOCK_MODE_LIVE_WALL if known_at_utc_ms is None else CLOCK_MODE_EXPLICIT_REPLAY
    )
    _validate_ncaa_state_dir_for_write(
        state_dir,
        cfg=spec,
        batch_clock_mode=expected_mode,
        batch_is_replay=(known_at_utc_ms is not None),
    )

    registry = fetch_espn_ncaa_d1_team_registry(spec.league, fetch_fn=fetch_fn)

    initial_elos: dict[str, float] | None = None
    if prior_season_range is not None:
        _, raw_prior_games = fetch_espn_ncaa_schedule_window(
            spec.league,
            shift_iso_date(prior_season_range[0], -1),
            shift_iso_date(prior_season_range[1], 1),
            registry=registry,
            max_workers=max_workers,
            fetch_fn=fetch_fn,
        )
        prior_games = [
            g
            for g in raw_prior_games
            if prior_season_range[0] <= g.slate_date_iso <= prior_season_range[1]
        ]
        initial_elos = compute_prior_season_carryover_elos(
            spec.league, prior_games, spec=spec
        )

    _, fetched_games = fetch_espn_ncaa_schedule_window(
        spec.league,
        shift_iso_date(season_start_date, -1),
        shift_iso_date(target_end_date, 1),
        registry=registry,
        max_workers=max_workers,
        fetch_fn=fetch_fn,
    )
    fetch_completed_at_utc_ms = int(clock_fn())
    if fetch_completed_at_utc_ms <= 0:
        raise ValueError(
            f"clock_fn returned non-positive fetch_completed_at_utc_ms={fetch_completed_at_utc_ms}"
        )

    if known_at_utc_ms is None:
        clock_mode = CLOCK_MODE_LIVE_WALL
        is_replay = False
        now_ms = fetch_completed_at_utc_ms
        recorded_fetch_ms: int | None = fetch_completed_at_utc_ms
        recorded_fetch_iso: str | None = format_utc_iso(fetch_completed_at_utc_ms)
    else:
        clock_mode = CLOCK_MODE_EXPLICIT_REPLAY
        is_replay = True
        now_ms = int(known_at_utc_ms)
        recorded_fetch_ms = None
        recorded_fetch_iso = None

    all_games = [
        g for g in fetched_games if season_start_date <= g.slate_date_iso <= target_end_date
    ]
    target_games = [
        g for g in all_games if target_start_date <= g.slate_date_iso <= target_end_date
    ]

    pred_batch = evaluate_ncaa_pregame_predictions(
        spec.league,
        season_games=all_games,
        target_games=target_games,
        known_at_utc_ms=now_ms,
        allow_historical_final_pregame_replay=False,
        initial_elos=initial_elos,
        spec=spec,
        clock_mode=clock_mode,
        fetch_completed_at_utc_ms=recorded_fetch_ms,
    )
    check_ncaa_paths_unchanged(state_dir, monday_v3_out, output_json)
    persist_receipt = persist_ncaa_prediction_state_dir(
        state_dir,
        pred_batch,
        captured_utc_ms=now_ms,
        date_iso=target_start_date,
        spec=spec,
    )

    v3_projection_sha: str | None = None
    if monday_v3_out is not None:
        frames = verify_and_load_snapshots(state_dir / "snapshots.jsonl")
        proj = build_ncaa_monday_v3_projection(frames[-1], now_utc_ms=now_ms)
        _write_ncaa_research_snapshot(monday_v3_out, proj, state_dir=state_dir)
        v3_projection_sha = proj["projection_sha256"]

    summary = {
        **pred_batch,
        "clock_mode": clock_mode,
        "is_replay": is_replay,
        "fetch_completed_at_utc": recorded_fetch_iso,
        "fetch_completed_at_utc_ms": recorded_fetch_ms,
        "d1_team_registry_count": len(registry),
        "season_start_date": season_start_date,
        "target_date_range": [target_start_date, target_end_date],
        "known_at_utc": format_utc_iso(now_ms),
        "known_at_utc_ms": now_ms,
        "persistence": persist_receipt,
        "monday_v3_projection_sha256": v3_projection_sha,
    }
    summary["report_sha256"] = sha256_jcs_value(summary)
    return summary


def run_ncaa_walkforward_backtest_and_backfill(
    league: str,
    *,
    season_start_date: str,
    eval_start_date: str,
    end_date: str,
    state_dir: Path | None = None,
    tipoff_freeze_seconds: int | None = None,
    prior_season_range: tuple[str, str] | None = None,
    max_workers: int = 8,
    fetch_fn: Any = fetch_json_https,
    clock_fn: Any = _default_wall_clock_utc_ms,
) -> dict[str, Any]:
    """End-to-end historical walk-forward pre-game prediction (`knownAt = tipoff - freeze`) + outcome backfill."""
    spec = get_ncaa_league_spec(league)
    _validate_ncaa_date_windows(
        season_start_date=season_start_date,
        window_start_date=eval_start_date,
        window_end_date=end_date,
        window_start_label="eval_start_date",
        window_end_label="end_date",
        prior_season_range=prior_season_range,
    )
    freeze_secs = (
        int(tipoff_freeze_seconds)
        if tipoff_freeze_seconds is not None
        else spec.tipoff_freeze_seconds
    )
    if state_dir is not None:
        _validate_ncaa_state_dir_for_write(
            state_dir,
            cfg=spec,
            batch_clock_mode=CLOCK_MODE_WALKFORWARD_REPLAY,
            batch_is_replay=True,
        )
    registry = fetch_espn_ncaa_d1_team_registry(spec.league, fetch_fn=fetch_fn)

    initial_elos: dict[str, float] | None = None
    if prior_season_range is not None:
        _, raw_prior_games = fetch_espn_ncaa_schedule_window(
            spec.league,
            shift_iso_date(prior_season_range[0], -1),
            shift_iso_date(prior_season_range[1], 1),
            registry=registry,
            max_workers=max_workers,
            fetch_fn=fetch_fn,
        )
        prior_games = [
            g
            for g in raw_prior_games
            if prior_season_range[0] <= g.slate_date_iso <= prior_season_range[1]
        ]
        initial_elos = compute_prior_season_carryover_elos(
            spec.league, prior_games, spec=spec
        )

    _, fetched_season_games = fetch_espn_ncaa_schedule_window(
        spec.league,
        shift_iso_date(season_start_date, -1),
        shift_iso_date(end_date, 1),
        registry=registry,
        max_workers=max_workers,
        fetch_fn=fetch_fn,
    )
    season_games = [
        g for g in fetched_season_games if season_start_date <= g.slate_date_iso <= end_date
    ]
    eval_targets = [
        g for g in season_games if eval_start_date <= g.slate_date_iso <= end_date
    ]

    pred_batch = evaluate_ncaa_pregame_predictions(
        spec.league,
        season_games=season_games,
        target_games=eval_targets,
        per_game_known_at_freeze_secs=freeze_secs,
        allow_historical_final_pregame_replay=True,
        initial_elos=initial_elos,
        spec=spec,
        clock_mode=CLOCK_MODE_WALKFORWARD_REPLAY,
        fetch_completed_at_utc_ms=None,
    )

    outcomes, unresolved_issues = resolve_ncaa_outcomes_from_schedule_games(
        pred_batch["predictions"], season_games, spec=spec
    )

    persist_receipt: dict[str, Any] | None = None
    settlement_sha: str | None = None
    if state_dir is not None:
        fallback_end_ms = int(
            round(
                dt.datetime.fromisoformat(f"{end_date}T23:59:59+00:00").timestamp() * 1000
            )
        )
        max_known_ms = max(
            (int(p["known_at_utc_ms"]) for p in pred_batch["predictions"]),
            default=fallback_end_ms,
        )
        persist_receipt = persist_ncaa_prediction_state_dir(
            state_dir,
            pred_batch,
            captured_utc_ms=max_known_ms,
            date_iso=end_date,
            spec=spec,
        )
        settled_rep = settle_shadow_state_dir(
            state_dir,
            outcomes=outcomes,
            spec=NbaBacktestSpec(),
            unresolved_issues=unresolved_issues,
        )
        settlement_sha = settled_rep["report_sha256"]

    latest_by_slug = {str(p["poly_slug"]): p for p in pred_batch["predictions"]}
    calibration = compute_ncaa_calibration_summary(latest_by_slug, outcomes)
    bt_predicted_keys = {
        (str(p.get("game_id") or "").strip() or str(p["poly_slug"]))
        for p in pred_batch["predictions"]
    }
    bt_reconciled_keys = {
        (str(r.get("game_id") or "").strip() or str(r["poly_slug"]))
        for r in calibration["reconciled_games"]
    }
    bt_unresolved_keys = bt_predicted_keys - bt_reconciled_keys

    report = {
        "schema_version": NCAA_BACKTEST_REPORT_SCHEMA,
        "execution_mode": EXECUTION_MODE,
        "clock_mode": CLOCK_MODE_WALKFORWARD_REPLAY,
        "is_replay": True,
        "fetch_completed_at_utc": None,
        "fetch_completed_at_utc_ms": None,
        "paradigm": "prediction_parity",
        "datasetFamily": f"monday.{spec.league.lower()}_d1_pregame_pit.v1",
        "league": spec.league,
        "division": spec.division,
        "model_id": spec.model_id,
        "model_version": spec.model_version,
        "spec_sha256": spec.sha256(),
        "d1_team_registry_count": len(registry),
        "season_start_date": season_start_date,
        "date_range": [eval_start_date, end_date],
        "tipoff_freeze_seconds": freeze_secs,
        "season_games_ingested": len(season_games),
        "total_schedule_games_in_eval_window": pred_batch["total_schedule_games_evaluated"],
        "predicted_game_count": pred_batch["predicted_game_count"],
        "skipped_game_count": pred_batch["skipped_game_count"],
        "coverage_ratio": pred_batch["coverage_ratio"],
        "skip_reason_counts": pred_batch["skip_reason_counts"],
        "total_games": len(bt_reconciled_keys),
        "unresolved_or_nonfinal_count": len(bt_unresolved_keys),
        "unresolved_outcome_issues": unresolved_issues,
        "persistence": persist_receipt,
        "settlement_report_sha256": settlement_sha,
        "calibration_metrics": {
            "reconciled_game_count": calibration["reconciled_game_count"],
            "calibrated_model": calibration["calibrated_model"],
            "zero_fit_elo_control": calibration["zero_fit_elo_control"],
            "by_venue_type": calibration["by_venue_type"],
            "calibration_bins": calibration["calibration_bins"],
        },
        "sample_reconciled_games": calibration["reconciled_games"][:25],
        "sample_skipped_games": pred_batch["skipped_games"][:25],
    }
    report["report_sha256"] = sha256_jcs_value(report)
    return report


def format_ncaa_prediction_table(report: dict[str, Any], *, max_rows: int = 25) -> str:
    """Format a concise user-visible ASCII table for NCAA pre-game predictions & skips."""
    league = report["league"]
    preds = report.get("predictions") or []
    skips = report.get("skipped_games") or []
    lines = [
        (
            f"Monday {league} ({report['division']}) Pre-Game Predictions | "
            f"Evaluated={report['total_schedule_games_evaluated']} | "
            f"Predicted={report['predicted_game_count']} | "
            f"Skipped={report['skipped_game_count']} "
            f"({report.get('skip_reason_counts', {})})"
        ),
        (
            f"{'GameID':<21} | {'TipoffUTC':<20} | {'KnownAtUTC':<20} | {'Site':<7} | "
            f"{'Matchup':<18} | {'AwayProb':<8} | {'HomeProb':<8} | {'Pick':<6} | Mode"
        ),
        "-" * 136,
    ]
    for g in preds[:max_rows]:
        site = "NEUTRAL" if g["neutral_site"] else "HOME"
        sep = "vs" if g["neutral_site"] else "@"
        matchup = f"{g['away_team_abbr']}{sep}{g['home_team_abbr']}"
        lines.append(
            f"{g['game_id']:<21} | {g['tipoff_utc']:<20} | {g['known_at_utc']:<20} | "
            f"{site:<7} | {matchup:<18} | {g['predicted_away_win_prob']:<8.4f} | "
            f"{g['predicted_home_win_prob']:<8.4f} | {g['predicted_winner_abbr']:<6} | "
            f"{g['calibration_mode']}"
        )
    if len(preds) > max_rows:
        lines.append(f"... ({len(preds) - max_rows} more predicted games in predictions.json)")
    if skips:
        lines.append(
            f"Explicit Skips ({len(skips)} total): "
            + ", ".join(
                f"{s['game_id']}[{s['away_team_abbr']}@{s['home_team_abbr']}]={s['skip_reason']}"
                for s in skips[:8]
            )
        )
    return "\n".join(lines)
