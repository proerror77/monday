"""Strict-PIT NBA Player-Level Rolling Impact & Official Hourly Injury PDF Study.

Challenges Kalshi pre-game closing Brier by combining:
  1. Day-batch strictly PIT rolling player impact (Empirical-Bayes Hollinger Game Score
     + Plus-Minus per 36m & minutes share from ESPN Summary boxscores, strictly prior days)
  2. Official NBA 30-minute Injury Report PDFs (`ak-static.cms.nba.com/referee/injury/`),
     parsed with pure Python stdlib (FlateDecode zlib + PDF BT/ET table cells) and
     strictly filtered to reports whose parsed publication timestamp satisfies
     `published_utc_s <= tipoff_utc_s - 180` (zero lookahead / zero boxscore-DNP leakage)
  3. Multi-horizon Kalshi pre-game top-of-book quotes (`T-4h`, `T-1h`, `T-3m` close)
     with expanding-window walk-forward L2 logistic regression & real-ask Taker PnL.

Strictly read-only/Shadow (`SHADOW_ONLY_ZERO_REAL_MONEY`).
"""

from __future__ import annotations

import concurrent.futures
import datetime as dt
import http.client
import json
import math
import re
import ssl
import threading
import time
import unicodedata
import urllib.error
import urllib.parse
import zlib
from collections import Counter, defaultdict, deque
from pathlib import Path
from typing import Any
from zoneinfo import ZoneInfo

from .alpha_study import (
    _evaluate_trade_list,
    _fit_l2_logistic_residual,
    _logit,
    _sigmoid,
)
from .historical import _iter_dates, _parse_iso_to_utc_s
from .kalshi_study import (
    KALSHI_TAKER_FEE_RATE,
    POLYMARKET_V2_TAKER_FEE_RATE,
    _parse_kalshi_candle_quotes,
)
from .prediction_dip_study import (
    _score_forecast_series,
    compute_strict_pit_season_features,
)
from .settlement import _parse_iso_to_utc_ms, fetch_json_https
from .spec import (
    build_kalshi_nba_event_ticker,
    is_valid_prob,
    normalize_espn_team_abbr,
    sha256_jcs_value,
)

PLAYER_INJURY_ROW_SCHEMA = "monday.nba_player_injury_row.v1"
PLAYER_INJURY_REPORT_SCHEMA = "monday.nba_player_injury_report.v1"
PLAYER_INJURY_FIDELITY = "ESPN_PIT_PLAYER_BOXSCORE_X_NBA_OFFICIAL_30M_INJURY_PDF_X_KALSHI_1M"

ET_TZ = ZoneInfo("America/New_York")
NBA_INJURY_PDF_BASE = "https://ak-static.cms.nba.com/referee/injury"

# Pre-registered zero-fit status absence weights (no tuning on OOS outcomes)
STATUS_ABSENCE_WEIGHT: dict[str, float] = {
    "out": 1.00,
    "doubtful": 0.80,
    "questionable": 0.40,
    "probable": 0.15,
    "available": 0.00,
}

# Replacement-level Empirical-Bayes shrinkage priors (pre-registered)
REPL_GMSC_PER36 = 8.5
PRIOR_GMSC_MINS = 120.0
PRIOR_PM_MINS = 240.0
MIN_SHRINK_GAMES = 2.0

_SUFFIX_TOKENS = frozenset({"jr", "sr", "ii", "iii", "iv", "v"})

_NBA_FULL_TEAM_TO_ABBR: dict[str, str] = {
    "atlanta hawks": "ATL",
    "boston celtics": "BOS",
    "brooklyn nets": "BKN",
    "charlotte hornets": "CHA",
    "chicago bulls": "CHI",
    "cleveland cavaliers": "CLE",
    "dallas mavericks": "DAL",
    "denver nuggets": "DEN",
    "detroit pistons": "DET",
    "golden state warriors": "GSW",
    "houston rockets": "HOU",
    "indiana pacers": "IND",
    "la clippers": "LAC",
    "los angeles clippers": "LAC",
    "los angeles lakers": "LAL",
    "memphis grizzlies": "MEM",
    "miami heat": "MIA",
    "milwaukee bucks": "MIL",
    "minnesota timberwolves": "MIN",
    "new orleans pelicans": "NOP",
    "new york knicks": "NYK",
    "oklahoma city thunder": "OKC",
    "orlando magic": "ORL",
    "philadelphia 76ers": "PHI",
    "phoenix suns": "PHX",
    "portland trail blazers": "POR",
    "sacramento kings": "SAC",
    "san antonio spurs": "SAS",
    "toronto raptors": "TOR",
    "utah jazz": "UTA",
    "washington wizards": "WAS",
}


def normalize_player_name(raw: str) -> str:
    """Normalize player name across ESPN (`First Last`) and NBA PDF (`Last, First`)."""
    s = str(raw or "").strip()
    if not s:
        return ""
    if "," in s:
        parts = [p.strip() for p in s.split(",", 1)]
        if len(parts) == 2 and parts[0] and parts[1]:
            s = f"{parts[1]} {parts[0]}"
    # Strip diacritics (Dončić -> Doncic, Jokić -> Jokic, Schröder -> Schroder)
    s = unicodedata.normalize("NFKD", s).encode("ascii", "ignore").decode("ascii")
    s = s.lower()
    # Replace punctuation/hyphens with space, keep letters and digits
    s = re.sub(r"[^a-z0-9\s]", " ", s)
    tokens = [t for t in s.split() if t and t not in _SUFFIX_TOKENS]
    # Collapse single-letter initial sequences like "p j washington" -> "pj washington"
    merged: list[str] = []
    i = 0
    while i < len(tokens):
        if len(tokens[i]) == 1 and i + 1 < len(tokens) and len(tokens[i + 1]) == 1:
            buf = tokens[i]
            while i + 1 < len(tokens) and len(tokens[i + 1]) == 1:
                i += 1
                buf += tokens[i]
            merged.append(buf)
        else:
            merged.append(tokens[i])
        i += 1
    return " ".join(merged)


def _unescape_pdf_str(s: str) -> str:
    out: list[str] = []
    i = 0
    n = len(s)
    while i < n:
        ch = s[i]
        if ch == "\\" and i + 1 < n:
            nxt = s[i + 1]
            if nxt in "()\\":
                out.append(nxt)
                i += 2
            elif nxt == "n":
                out.append("\n")
                i += 2
            elif nxt == "r":
                out.append("\r")
                i += 2
            elif nxt == "t":
                out.append("\t")
                i += 2
            elif nxt in "01234567":
                m = re.match(r"[0-7]{1,3}", s[i + 1 : i + 4])
                if m:
                    out.append(chr(int(m.group(0), 8)))
                    i += 1 + len(m.group(0))
                else:
                    out.append(nxt)
                    i += 2
            else:
                out.append(nxt)
                i += 2
        else:
            out.append(ch)
            i += 1
    return "".join(out)


def _parse_nba_report_header_utc_s(header_text: str) -> int | None:
    """Parse `Injury Report: MM/DD/YY HH:MM AM/PM` (ET) into UTC epoch seconds."""
    m = re.search(
        r"Injury\s+Report:\s*(\d{2})/(\d{2})/(\d{2,4})\s+(\d{1,2}):(\d{2})\s*(AM|PM)",
        header_text,
        re.IGNORECASE,
    )
    if not m:
        return None
    month = int(m.group(1))
    day = int(m.group(2))
    year = int(m.group(3))
    if year < 100:
        year += 2000
    hour = int(m.group(4))
    minute = int(m.group(5))
    ampm = m.group(6).upper()
    if ampm == "PM" and hour != 12:
        hour += 12
    elif ampm == "AM" and hour == 12:
        hour = 0
    local_dt = dt.datetime(year, month, day, hour, minute, tzinfo=ET_TZ)
    return int(local_dt.timestamp())


def _normalize_matchup_pair(raw_matchup: str) -> tuple[str, str] | None:
    m = re.match(r"^\s*([A-Za-z]{2,4})@([A-Za-z]{2,4})\s*$", raw_matchup)
    if not m:
        return None
    away = normalize_espn_team_abbr(m.group(1))
    home = normalize_espn_team_abbr(m.group(2))
    if not away or not home:
        return None
    return away, home


def parse_nba_injury_pdf_bytes(pdf_bytes: bytes) -> dict[str, Any]:
    """Pure-stdlib parser for official NBA hourly/30-min Injury Report PDFs.

    Returns:
      {
        "header_text": str | None,
        "published_utc_s": int | None,
        "rows": [
           {
             "game_date": "MM/DD/YYYY",
             "matchup": "AWY@HME",
             "away_team": "AWY",
             "home_team": "HME",
             "team_abbr": "AWY" | "HME",
             "player_raw": str,
             "player_norm": str,
             "status": "Out" | "Doubtful" | "Questionable" | "Probable" | "Available" | "",
             "not_yet_submitted": bool,
             "reason": str,
           }, ...
        ]
      }
    """
    streams = re.findall(rb"stream\r?\n(.*?)\r?\nendstream", pdf_bytes, re.S)
    header_text: str | None = None
    published_utc_s: int | None = None
    rows: list[dict[str, Any]] = []

    cur_date = ""
    cur_matchup = ""
    cur_away = ""
    cur_home = ""
    cur_team_abbr = ""

    # Tokenize PDF content stream properly so `(...)` strings are atomic and cannot
    # prematurely close `BT ... ET` blocks (e.g., `(NOT YET SUBMITTED)` contains `ET`).
    lexer_pat = re.compile(
        r"(?P<tj>\((?:\\.|[^\\)])*\)\s*Tj)"
        r"|(?P<tja>\[(?:[^\[\]()]|\((?:\\.|[^\\)])*\))*\]\s*TJ)"
        r"|(?P<td>[-0-9.]+\s+[-0-9.]+\s+Td)"
        r"|(?P<bt>(?<![^\s\[\]()<>/])BT(?![^\s\[\]()<>/]))"
        r"|(?P<et>(?<![^\s\[\]()<>/])ET(?![^\s\[\]()<>/]))",
        re.S,
    )
    str_pat = re.compile(r"\((?:\\.|[^\\)])*\)")

    for raw_stream in streams:
        try:
            decoded = zlib.decompress(raw_stream).decode("latin1", errors="replace")
        except Exception:
            continue
        if "BT" not in decoded:
            continue

        cells: list[tuple[float, float, str]] = []
        in_bt = False
        x = 0.0
        y = 0.0
        first_pos: tuple[float, float] | None = None
        parts: list[str] = []

        for m in lexer_pat.finditer(decoded):
            kind = m.lastgroup
            if kind == "bt":
                in_bt = True
                x = 0.0
                y = 0.0
                first_pos = None
                parts = []
            elif kind == "et":
                if in_bt and first_pos is not None:
                    text = " ".join(p.strip() for p in parts if p.strip()).strip()
                    if text:
                        cells.append((first_pos[0], first_pos[1], text))
                in_bt = False
            elif not in_bt:
                continue
            elif kind == "td":
                nums = m.group("td").split()
                x += float(nums[0])
                y += float(nums[1])
                if first_pos is None:
                    first_pos = (x, y)
            elif kind == "tj":
                tok = m.group("tj")
                parts.append(_unescape_pdf_str(tok[1 : tok.rfind(")")]))
            elif kind == "tja":
                arr_strs = str_pat.findall(m.group("tja"))
                parts.append("".join(_unescape_pdf_str(a[1:-1]) for a in arr_strs))

        for _, y, text in cells:
            if y < 95.0 and "Injury Report:" in text and header_text is None:
                header_text = text
                published_utc_s = _parse_nba_report_header_utc_s(text)

        table_cells = [(x, y, t) for x, y, t in cells if 118.0 <= y <= 538.0]
        table_cells.sort(key=lambda c: (round(c[1] / 2.5), c[0]))
        lines: list[list[Any]] = []
        for x, y, t in table_cells:
            if not lines or abs(y - lines[-1][0]) > 3.0:
                lines.append([y, [(x, t)]])
            else:
                lines[-1][1].append((x, t))

        for _, cols in lines:
            cols.sort(key=lambda c: c[0])
            row_map = {
                "date": "",
                "time": "",
                "matchup": "",
                "team": "",
                "player": "",
                "status": "",
                "reason": "",
            }
            for x, t in cols:
                if x < 115.0:
                    row_map["date"] = (row_map["date"] + " " + t).strip()
                elif x < 195.0:
                    row_map["time"] = (row_map["time"] + " " + t).strip()
                elif x < 260.0:
                    row_map["matchup"] = (row_map["matchup"] + " " + t).strip()
                elif x < 420.0:
                    row_map["team"] = (row_map["team"] + " " + t).strip()
                elif x < 581.0:
                    row_map["player"] = (row_map["player"] + " " + t).strip()
                elif x < 662.0:
                    row_map["status"] = (row_map["status"] + " " + t).strip()
                else:
                    row_map["reason"] = (row_map["reason"] + " " + t).strip()

            if row_map["date"] == "Game Date" or row_map["player"] == "Player Name":
                continue
            if row_map["date"]:
                cur_date = row_map["date"]
            if row_map["matchup"]:
                pair = _normalize_matchup_pair(row_map["matchup"])
                if pair is not None:
                    cur_away, cur_home = pair
                    cur_matchup = f"{cur_away}@{cur_home}"
            if row_map["team"]:
                mapped = _NBA_FULL_TEAM_TO_ABBR.get(row_map["team"].lower())
                if mapped:
                    cur_team_abbr = mapped
                else:
                    norm_t = normalize_espn_team_abbr(row_map["team"])
                    cur_team_abbr = norm_t or cur_team_abbr

            reason_l = row_map["reason"].lower()
            status_l = row_map["status"].lower()
            not_yet = "not yet submitted" in reason_l or "not yet submitted" in status_l

            if not_yet and cur_team_abbr and cur_away and cur_home:
                rows.append(
                    {
                        "game_date": cur_date,
                        "matchup": cur_matchup,
                        "away_team": cur_away,
                        "home_team": cur_home,
                        "team_abbr": cur_team_abbr,
                        "player_raw": "",
                        "player_norm": "",
                        "status": "",
                        "not_yet_submitted": True,
                        "reason": row_map["reason"] or row_map["status"],
                    }
                )
            elif row_map["player"] and row_map["status"] and cur_team_abbr and cur_away and cur_home:
                rows.append(
                    {
                        "game_date": cur_date,
                        "matchup": cur_matchup,
                        "away_team": cur_away,
                        "home_team": cur_home,
                        "team_abbr": cur_team_abbr,
                        "player_raw": row_map["player"],
                        "player_norm": normalize_player_name(row_map["player"]),
                        "status": row_map["status"],
                        "not_yet_submitted": False,
                        "reason": row_map["reason"],
                    }
                )

    return {
        "header_text": header_text,
        "published_utc_s": published_utc_s,
        "rows": rows,
    }


_PDF_RATE_LOCK = threading.Lock()
_PDF_LAST_REQ_MONO = 0.0
_PDF_MIN_INTERVAL_S = 0.22  # Polite ~4.5 req/s cap to respect Akamai CDN limits
_PDF_TLS_LOCAL = threading.local()


def _get_thread_tls_context() -> ssl.SSLContext:
    ctx = getattr(_PDF_TLS_LOCAL, "ctx", None)
    if ctx is None:
        ctx = ssl.create_default_context()
        _PDF_TLS_LOCAL.ctx = ctx
    return ctx


def _fetch_pdf_bytes_https(url: str, timeout: int = 15) -> bytes | None:
    parsed = urllib.parse.urlparse(url)
    if parsed.scheme != "https" or parsed.hostname != "ak-static.cms.nba.com":
        raise ValueError(f"Refusing non-allowlisted or non-HTTPS PDF URL: {url}")
    if parsed.username or parsed.password:
        raise ValueError("Refusing PDF URL with embedded credentials")
    path = parsed.path or "/"
    if parsed.query:
        path = f"{path}?{parsed.query}"
    global _PDF_LAST_REQ_MONO
    for attempt in range(3):
        with _PDF_RATE_LOCK:
            now = time.monotonic()
            wait_s = _PDF_MIN_INTERVAL_S - (now - _PDF_LAST_REQ_MONO)
            if wait_s > 0.0:
                time.sleep(wait_s)
            _PDF_LAST_REQ_MONO = time.monotonic()
        conn = http.client.HTTPSConnection(
            "ak-static.cms.nba.com",
            port=parsed.port or 443,
            timeout=timeout,
            context=_get_thread_tls_context(),
        )
        try:
            conn.request(
                "GET",
                path,
                headers={
                    "Host": "ak-static.cms.nba.com",
                    "User-Agent": "Mozilla/5.0",
                    "Accept": "application/pdf,*/*",
                    "Connection": "close",
                },
            )
            resp = conn.getresponse()
            body = resp.read()
            if resp.status == 200:
                return body
            if resp.status in (429, 500, 502, 503, 504) and attempt < 2:
                time.sleep(0.5 * (2**attempt))
                continue
            return None
        except Exception:
            if attempt < 2:
                time.sleep(0.5 * (2**attempt))
                continue
            return None
        finally:
            conn.close()
    return None


def _format_nba_pdf_slot(et_dt: dt.datetime) -> tuple[str, str]:
    date_iso = et_dt.strftime("%Y-%m-%d")
    hour12 = et_dt.hour % 12
    if hour12 == 0:
        hour12 = 12
    ampm = "AM" if et_dt.hour < 12 else "PM"
    slot = f"{hour12:02d}_{et_dt.minute:02d}{ampm}"
    return date_iso, slot


class NbaInjuryReportCache:
    """Thread-safe single-flight cache of parsed official NBA 30-min Injury Report PDFs."""

    def __init__(self, fetch_pdf_fn: Any = _fetch_pdf_bytes_https) -> None:
        self._fetch_pdf_fn = fetch_pdf_fn
        self._lock = threading.Lock()
        self._slot_locks: dict[tuple[str, str], threading.Lock] = {}
        self._cache: dict[tuple[str, str], dict[str, Any] | None] = {}

    def get_slot(self, date_iso: str, slot: str) -> dict[str, Any] | None:
        key = (date_iso, slot)
        with self._lock:
            if key in self._cache:
                return self._cache[key]
            slot_lock = self._slot_locks.get(key)
            if slot_lock is None:
                slot_lock = threading.Lock()
                self._slot_locks[key] = slot_lock
        with slot_lock:
            with self._lock:
                if key in self._cache:
                    return self._cache[key]
            url = f"{NBA_INJURY_PDF_BASE}/Injury-Report_{date_iso}_{slot}.pdf"
            raw = self._fetch_pdf_fn(url)
            parsed = parse_nba_injury_pdf_bytes(raw) if raw else None
            if parsed is not None and parsed.get("published_utc_s") is None:
                parsed = None
            with self._lock:
                self._cache[key] = parsed
            return parsed

    def find_latest_strict_pit_report(
        self,
        *,
        tipoff_utc_s: int,
        away_team: str,
        home_team: str,
        min_lead_secs: int = 900,
        max_lookback_hours: int = 10,
    ) -> dict[str, Any] | None:
        """Find the latest official NBA Injury PDF published strictly <= tipoff - min_lead_secs.

        Verifies `parsed['published_utc_s'] <= tipoff_utc_s - max(180, min_lead_secs)` so
        zero post-tipoff leakage is possible.
        """
        hard_cutoff = tipoff_utc_s - max(180, int(min_lead_secs))
        et_cutoff = dt.datetime.fromtimestamp(hard_cutoff, tz=ET_TZ)
        # Floor to 30-minute boundary
        floored_min = 30 if et_cutoff.minute >= 30 else 0
        cursor = et_cutoff.replace(minute=floored_min, second=0, microsecond=0)

        steps = max(1, int(max_lookback_hours * 2))
        for _ in range(steps):
            date_iso, slot = _format_nba_pdf_slot(cursor)
            parsed = self.get_slot(date_iso, slot)
            if parsed is not None:
                pub_ts = int(parsed["published_utc_s"])
                if pub_ts <= hard_cutoff:
                    game_rows = [
                        r
                        for r in parsed["rows"]
                        if r["away_team"] == away_team and r["home_team"] == home_team
                    ]
                    nys_away = any(
                        r["not_yet_submitted"] and r["team_abbr"] == away_team
                        for r in game_rows
                    )
                    nys_home = any(
                        r["not_yet_submitted"] and r["team_abbr"] == home_team
                        for r in game_rows
                    )
                    # Fail closed: require target matchup to be present and BOTH teams submitted
                    if not game_rows or nys_away or nys_home:
                        return None
                    return {
                        "pdf_date_iso": date_iso,
                        "pdf_slot": slot,
                        "published_utc_s": pub_ts,
                        "lead_secs_before_tipoff": tipoff_utc_s - pub_ts,
                        "not_yet_submitted_away": False,
                        "not_yet_submitted_home": False,
                        "rows": game_rows,
                    }
            cursor -= dt.timedelta(minutes=30)
        return None


def _parse_made_att(raw: str) -> tuple[int, int]:
    parts = str(raw or "").split("-")
    if len(parts) != 2:
        return 0, 0
    try:
        return int(parts[0]), int(parts[1])
    except (TypeError, ValueError):
        return 0, 0


def _parse_minutes(raw: str) -> float:
    s = str(raw or "").strip()
    if not s or s == "--":
        return 0.0
    if ":" in s:
        p = s.split(":", 1)
        try:
            return float(p[0]) + float(p[1]) / 60.0
        except (TypeError, ValueError):
            return 0.0
    try:
        return float(s)
    except (TypeError, ValueError):
        return 0.0


def _parse_int_stat(raw: str) -> int:
    s = str(raw or "").strip().lstrip("+")
    if not s or s == "--":
        return 0
    try:
        return int(float(s))
    except (TypeError, ValueError):
        return 0


def extract_boxscore_player_stats(summary_json: dict[str, Any]) -> dict[str, list[dict[str, Any]]]:
    """Extract per-team played boxscore stats & Hollinger Game Score from ESPN Summary."""
    out: dict[str, list[dict[str, Any]]] = {}
    for team_entry in (summary_json.get("boxscore") or {}).get("players") or []:
        abbr = normalize_espn_team_abbr((team_entry.get("team") or {}).get("abbreviation", ""))
        if not abbr:
            continue
        stat_blocks = team_entry.get("statistics") or []
        if not stat_blocks:
            continue
        blk = stat_blocks[0]
        labels = [str(lb).upper() for lb in (blk.get("labels") or [])]
        idx = {lb: i for i, lb in enumerate(labels)}
        players_list: list[dict[str, Any]] = []
        for ath in blk.get("athletes") or []:
            if ath.get("didNotPlay"):
                continue
            stats = ath.get("stats") or []
            if not stats or len(stats) < len(labels):
                continue
            mins = _parse_minutes(stats[idx["MIN"]]) if "MIN" in idx else 0.0
            if mins <= 0.0:
                continue
            name_raw = str((ath.get("athlete") or {}).get("displayName") or "").strip()
            name_norm = normalize_player_name(name_raw)
            if not name_norm:
                continue
            pts = _parse_int_stat(stats[idx["PTS"]]) if "PTS" in idx else 0
            fgm, fga = _parse_made_att(stats[idx["FG"]]) if "FG" in idx else (0, 0)
            ftm, fta = _parse_made_att(stats[idx["FT"]]) if "FT" in idx else (0, 0)
            oreb = _parse_int_stat(stats[idx["OREB"]]) if "OREB" in idx else 0
            dreb = _parse_int_stat(stats[idx["DREB"]]) if "DREB" in idx else 0
            ast = _parse_int_stat(stats[idx["AST"]]) if "AST" in idx else 0
            stl = _parse_int_stat(stats[idx["STL"]]) if "STL" in idx else 0
            blk_s = _parse_int_stat(stats[idx["BLK"]]) if "BLK" in idx else 0
            pf = _parse_int_stat(stats[idx["PF"]]) if "PF" in idx else 0
            tov = _parse_int_stat(stats[idx["TO"]]) if "TO" in idx else 0
            pm = _parse_int_stat(stats[idx["+/-"]]) if "+/-" in idx else 0
            gmsc = (
                pts
                + 0.4 * fgm
                - 0.7 * fga
                - 0.4 * (fta - ftm)
                + 0.7 * oreb
                + 0.3 * dreb
                + stl
                + 0.7 * ast
                + 0.7 * blk_s
                - 0.4 * pf
                - tov
            )
            players_list.append(
                {
                    "player_norm": name_norm,
                    "player_raw": name_raw,
                    "starter": bool(ath.get("starter")),
                    "minutes": round(mins, 2),
                    "gmsc": round(gmsc, 4),
                    "plus_minus": pm,
                }
            )
        out[abbr] = players_list
    return out


def _compute_player_pit_impact(rec: dict[str, Any]) -> tuple[float, float]:
    """Return `(expected_min, value_over_replacement_per_game)` strictly from prior stats."""
    gp = int(rec["gp"])
    if gp <= 0:
        return 0.0, 0.0
    total_min = float(rec["total_min"])
    total_gmsc = float(rec["total_gmsc"])
    total_pm = float(rec["total_pm"])
    avg_min = (total_min / gp) * (gp / (gp + MIN_SHRINK_GAMES))
    eb_gmsc36 = (total_gmsc + (PRIOR_GMSC_MINS / 36.0) * REPL_GMSC_PER36) / (
        (total_min + PRIOR_GMSC_MINS) / 36.0
    )
    eb_pm36 = total_pm / ((total_min + PRIOR_PM_MINS) / 36.0)
    gmsc_vor = max(0.0, eb_gmsc36 - REPL_GMSC_PER36) * (avg_min / 36.0)
    pm_vor = eb_pm36 * (avg_min / 36.0)
    return avg_min, max(0.0, gmsc_vor + 0.35 * pm_vor)


def _score_team_injury_snapshot(
    team_abbr: str,
    team_players: dict[str, dict[str, Any]],
    recent_team_rosters: deque[set[str]],
    injury_rows: list[dict[str, Any]],
) -> dict[str, Any]:
    """Combine strictly PIT player ratings with an official PIT injury PDF snapshot."""
    status_by_player: dict[str, float] = {}
    out_count = 0
    doubtful_count = 0
    questionable_count = 0
    for row in injury_rows:
        if row["team_abbr"] != team_abbr or row.get("not_yet_submitted"):
            continue
        pnorm = row["player_norm"]
        st_l = str(row["status"]).strip().lower()
        w = STATUS_ABSENCE_WEIGHT.get(st_l)
        if w is None or not pnorm:
            continue
        # Keep worst (highest absence probability) if player appears twice
        status_by_player[pnorm] = max(status_by_player.get(pnorm, 0.0), w)
        if st_l == "out":
            out_count += 1
        elif st_l == "doubtful":
            doubtful_count += 1
        elif st_l == "questionable":
            questionable_count += 1

    n_recent = len(recent_team_rosters)
    total_missing_impact = 0.0
    newly_missing_impact = 0.0
    returning_impact = 0.0
    matched_injured = 0
    available_candidates: list[tuple[float, float]] = []  # (expected_min_avail, impact_avail)

    for pnorm, rec in team_players.items():
        exp_min, impact = _compute_player_pit_impact(rec)
        if exp_min <= 0.0:
            continue
        abs_w = status_by_player.get(pnorm, 0.0)
        avail_w = 1.0 - abs_w
        if n_recent > 0:
            recent_played = sum(1 for rset in recent_team_rosters if pnorm in rset)
            recent_frac = recent_played / n_recent
        else:
            recent_frac = 0.5

        if abs_w > 0.0:
            matched_injured += 1
            total_missing_impact += abs_w * impact
            # Elo-blind surprise: player drove recent results but is now missing
            newly_missing_impact += abs_w * impact * recent_frac

        # Returning player surprise: meaningful prior contributor who missed recent games
        # and is now available/probable tonight
        if int(rec["gp"]) >= 3 and impact >= 1.5 and n_recent >= 2 and recent_frac <= 0.6 and abs_w <= 0.15:
            returning_impact += avail_w * impact * (1.0 - recent_frac)

        if avail_w > 0.05:
            available_candidates.append((exp_min * avail_w, impact * avail_w))

    # Top-9 available rotation strength normalized toward 240 team minutes
    available_candidates.sort(key=lambda t: t[0], reverse=True)
    top9 = available_candidates[:9]
    sum_min = sum(m for m, _ in top9)
    sum_imp = sum(imp for _, imp in top9)
    avail_roster_impact = (sum_imp * (240.0 / sum_min)) if sum_min >= 80.0 else sum_imp

    return {
        "total_missing_impact": round(total_missing_impact, 4),
        "newly_missing_impact": round(newly_missing_impact, 4),
        "returning_impact": round(returning_impact, 4),
        "available_roster_impact": round(avail_roster_impact, 4),
        "out_count": out_count,
        "doubtful_count": doubtful_count,
        "questionable_count": questionable_count,
        "matched_injured_players": matched_injured,
    }


def _fetch_espn_boxscore_for_game(
    game: dict[str, Any],
    *,
    fetch_fn: Any,
) -> tuple[str, dict[str, list[dict[str, Any]]] | None]:
    ev_id = str(game["ev_id"])
    try:
        summ = fetch_fn(
            f"https://site.api.espn.com/apis/site/v2/sports/basketball/nba/summary?event={ev_id}"
        )
        return ev_id, extract_boxscore_player_stats(summ)
    except Exception:
        return ev_id, None


_KALSHI_RATE_LOCK = threading.Lock()
_KALSHI_LAST_REQ_MONO = 0.0
_KALSHI_MIN_INTERVAL_S = 0.16  # ~6 req/s polite cap to prevent HTTP 429 drops


def _fetch_json_kalshi_polite(url: str, *, fetch_fn: Any = fetch_json_https) -> Any:
    """Rate-limit and retry transient HTTP 429/5xx on Kalshi API calls."""
    is_kalshi = "kalshi.com" in url
    if not is_kalshi or fetch_fn is not fetch_json_https:
        return fetch_fn(url)
    global _KALSHI_LAST_REQ_MONO
    for attempt in range(4):
        with _KALSHI_RATE_LOCK:
            now = time.monotonic()
            wait_s = _KALSHI_MIN_INTERVAL_S - (now - _KALSHI_LAST_REQ_MONO)
            if wait_s > 0.0:
                time.sleep(wait_s)
            _KALSHI_LAST_REQ_MONO = time.monotonic()
        try:
            return fetch_fn(url)
        except urllib.error.HTTPError as exc:
            if exc.code in (429, 500, 502, 503, 504) and attempt < 3:
                time.sleep(0.6 * (2**attempt))
                continue
            raise
        except Exception:
            if attempt < 2:
                time.sleep(0.5 * (attempt + 1))
                continue
            raise
    return fetch_fn(url)


def _enrich_eval_game_kalshi_and_injury(
    game: dict[str, Any],
    *,
    away_pit_players: dict[str, dict[str, Any]],
    home_pit_players: dict[str, dict[str, Any]],
    away_recent_rosters: deque[set[str]],
    home_recent_rosters: deque[set[str]],
    injury_cache: NbaInjuryReportCache,
    fetch_fn: Any,
) -> tuple[dict[str, Any] | None, dict[str, Any] | None]:
    date_iso = game["date_iso"]
    away_team = game["away_team"]
    home_team = game["home_team"]
    espn_winner = game["winner_team"]
    tipoff_ts = int(game["tipoff_utc_s"])
    poly_slug = f"nba-{away_team.lower()}-{home_team.lower()}-{date_iso}"
    event_ticker = build_kalshi_nba_event_ticker(date_iso, away_team, home_team)
    away_ticker = f"{event_ticker}-{away_team}"
    home_ticker = f"{event_ticker}-{home_team}"

    # 1. Dual-ticker Kalshi settlement verification
    try:
        ke = _fetch_json_kalshi_polite(
            f"https://api.elections.kalshi.com/trade-api/v2/events/{event_ticker}",
            fetch_fn=fetch_fn,
        )
    except Exception as exc:
        return None, {"event_ticker": event_ticker, "reason": f"kalshi_event_error:{exc}"}
    mkts = ke.get("markets") or []
    away_mkt = next((m for m in mkts if str(m.get("ticker", "")).upper() == away_ticker), None)
    home_mkt = next((m for m in mkts if str(m.get("ticker", "")).upper() == home_ticker), None)
    if not away_mkt or not home_mkt:
        return None, {"event_ticker": event_ticker, "reason": "missing_kalshi_markets"}
    if away_mkt.get("status") != "finalized" or home_mkt.get("status") != "finalized":
        return None, {"event_ticker": event_ticker, "reason": "kalshi_not_finalized"}
    away_res = str(away_mkt.get("result", "")).lower()
    home_res = str(home_mkt.get("result", "")).lower()
    if {away_res, home_res} != {"yes", "no"}:
        return None, {"event_ticker": event_ticker, "reason": "kalshi_ambiguous_result"}
    kalshi_winner = away_team if away_res == "yes" else home_team
    if kalshi_winner != espn_winner:
        return None, {"event_ticker": event_ticker, "reason": "winner_mismatch"}
    settled_utc_ms = _parse_iso_to_utc_ms(away_mkt.get("settlement_ts"))
    if settled_utc_ms is None:
        return None, {"event_ticker": event_ticker, "reason": "missing_settlement_ts"}

    # 2. Fetch Kalshi 1m candlesticks covering T-6h through T-3m
    url = (
        f"https://api.elections.kalshi.com/trade-api/v2/series/KXNBAGAME/"
        f"markets/{away_ticker}/candlesticks?"
        + urllib.parse.urlencode(
            {
                "start_ts": str(tipoff_ts - 6 * 3600),
                "end_ts": str(tipoff_ts - 180),
                "period_interval": "1",
            }
        )
    )
    try:
        kc_raw = _fetch_json_kalshi_polite(url, fetch_fn=fetch_fn)
    except Exception as exc:
        return None, {"event_ticker": event_ticker, "reason": f"kalshi_candles_error:{exc}"}
    raw_candles = (kc_raw.get("candlesticks") if isinstance(kc_raw, dict) else []) or []
    quote_pts = [q for c in raw_candles if (q := _parse_kalshi_candle_quotes(c)) is not None]
    quote_pts.sort(key=lambda q: q[0])

    # Require fresh T-3m closing quote within [tipoff - 1800, tipoff - 180]
    t3m_quotes = [q for q in quote_pts if (tipoff_ts - 1800) <= q[0] <= (tipoff_ts - 180)]
    if not t3m_quotes:
        return None, {"event_ticker": event_ticker, "reason": "missing_or_stale_t3m_quote"}
    t3m_ts, t3m_bid, t3m_ask, t3m_mid = t3m_quotes[-1]

    # Require fresh T-1h quote within [tipoff - 5400, tipoff - 3600]
    t1h_quotes = [q for q in quote_pts if (tipoff_ts - 5400) <= q[0] <= (tipoff_ts - 3600)]
    t1h_obj = (
        {
            "candle_end_ts": t1h_quotes[-1][0],
            "away_bid": t1h_quotes[-1][1],
            "away_ask": t1h_quotes[-1][2],
            "away_mid": t1h_quotes[-1][3],
        }
        if t1h_quotes
        else None
    )
    t4h_quotes = [q for q in quote_pts if (tipoff_ts - 16200) <= q[0] <= (tipoff_ts - 14400)]
    t4h_obj = (
        {
            "candle_end_ts": t4h_quotes[-1][0],
            "away_bid": t4h_quotes[-1][1],
            "away_ask": t4h_quotes[-1][2],
            "away_mid": t4h_quotes[-1][3],
        }
        if t4h_quotes
        else None
    )

    # 3. Fetch strictly PIT official NBA Injury Report PDFs:
    #    - pretip_pdf <= tipoff - 900s AND <= kalshi_t3m.candle_end_ts (zero lookahead!)
    #    - t1h_pdf <= tipoff - 3900s AND <= kalshi_t1h.candle_end_ts
    #    - early_pdf <= tipoff - 14400s (for late-injury shock delta)
    pretip_pdf = injury_cache.find_latest_strict_pit_report(
        tipoff_utc_s=tipoff_ts,
        away_team=away_team,
        home_team=home_team,
        min_lead_secs=max(900, tipoff_ts - t3m_ts),
    )
    if pretip_pdf is None or int(pretip_pdf["published_utc_s"]) > t3m_ts:
        return None, {"event_ticker": event_ticker, "reason": "missing_or_noncausal_pit_injury_pdf"}

    t1h_pdf = (
        injury_cache.find_latest_strict_pit_report(
            tipoff_utc_s=tipoff_ts,
            away_team=away_team,
            home_team=home_team,
            min_lead_secs=max(3900, tipoff_ts - int(t1h_obj["candle_end_ts"])),
        )
        if t1h_obj is not None
        else None
    )
    if t1h_pdf is not None and t1h_obj is not None and int(t1h_pdf["published_utc_s"]) > int(t1h_obj["candle_end_ts"]):
        t1h_pdf = None
    early_pdf = injury_cache.find_latest_strict_pit_report(
        tipoff_utc_s=tipoff_ts,
        away_team=away_team,
        home_team=home_team,
        min_lead_secs=14400,
    )

    away_inj_pre = _score_team_injury_snapshot(
        away_team, away_pit_players, away_recent_rosters, pretip_pdf["rows"]
    )
    home_inj_pre = _score_team_injury_snapshot(
        home_team, home_pit_players, home_recent_rosters, pretip_pdf["rows"]
    )

    if early_pdf is not None:
        away_inj_early = _score_team_injury_snapshot(
            away_team, away_pit_players, away_recent_rosters, early_pdf["rows"]
        )
        home_inj_early = _score_team_injury_snapshot(
            home_team, home_pit_players, home_recent_rosters, early_pdf["rows"]
        )
        away_late_shock = round(
            away_inj_pre["total_missing_impact"] - away_inj_early["total_missing_impact"], 4
        )
        home_late_shock = round(
            home_inj_pre["total_missing_impact"] - home_inj_early["total_missing_impact"], 4
        )
    else:
        away_inj_early = None
        home_inj_early = None
        away_late_shock = 0.0
        home_late_shock = 0.0

    # Strictly-PIT T-1h feature snapshot (uses ONLY t1h_pdf <= tipoff - 3900s!)
    team_feats = dict(game["features"])
    t1h_features: dict[str, Any] | None = None
    if t1h_pdf is not None:
        away_inj_1h = _score_team_injury_snapshot(
            away_team, away_pit_players, away_recent_rosters, t1h_pdf["rows"]
        )
        home_inj_1h = _score_team_injury_snapshot(
            home_team, home_pit_players, home_recent_rosters, t1h_pdf["rows"]
        )
        a_1h_shock = (
            round(away_inj_1h["total_missing_impact"] - away_inj_early["total_missing_impact"], 4)
            if away_inj_early is not None
            else 0.0
        )
        h_1h_shock = (
            round(home_inj_1h["total_missing_impact"] - home_inj_early["total_missing_impact"], 4)
            if home_inj_early is not None
            else 0.0
        )
        t1h_features = {
            **team_feats,
            "available_roster_impact_diff": round(
                away_inj_1h["available_roster_impact"] - home_inj_1h["available_roster_impact"], 4
            ),
            "net_missing_impact_diff": round(
                home_inj_1h["total_missing_impact"] - away_inj_1h["total_missing_impact"], 4
            ),
            "net_newly_missing_diff": round(
                home_inj_1h["newly_missing_impact"] - away_inj_1h["newly_missing_impact"], 4
            ),
            "net_returning_diff": round(
                away_inj_1h["returning_impact"] - home_inj_1h["returning_impact"], 4
            ),
            "net_late_injury_shock_diff": round(h_1h_shock - a_1h_shock, 4),
        }

    # Combine team features with player-level injury/lineup features (all positive => favors AWAY)
    player_feats = {
        "away_missing_impact": away_inj_pre["total_missing_impact"],
        "home_missing_impact": home_inj_pre["total_missing_impact"],
        "net_missing_impact_diff": round(
            home_inj_pre["total_missing_impact"] - away_inj_pre["total_missing_impact"], 4
        ),
        "away_newly_missing_impact": away_inj_pre["newly_missing_impact"],
        "home_newly_missing_impact": home_inj_pre["newly_missing_impact"],
        "net_newly_missing_diff": round(
            home_inj_pre["newly_missing_impact"] - away_inj_pre["newly_missing_impact"], 4
        ),
        "away_returning_impact": away_inj_pre["returning_impact"],
        "home_returning_impact": home_inj_pre["returning_impact"],
        "net_returning_diff": round(
            away_inj_pre["returning_impact"] - home_inj_pre["returning_impact"], 4
        ),
        "away_available_roster_impact": away_inj_pre["available_roster_impact"],
        "home_available_roster_impact": home_inj_pre["available_roster_impact"],
        "available_roster_impact_diff": round(
            away_inj_pre["available_roster_impact"] - home_inj_pre["available_roster_impact"], 4
        ),
        "away_late_injury_shock": away_late_shock,
        "home_late_injury_shock": home_late_shock,
        "net_late_injury_shock_diff": round(home_late_shock - away_late_shock, 4),
        "away_out_count": away_inj_pre["out_count"],
        "home_out_count": home_inj_pre["out_count"],
        "away_matched_injured": away_inj_pre["matched_injured_players"],
        "home_matched_injured": home_inj_pre["matched_injured_players"],
    }

    return (
        {
            "schema_version": PLAYER_INJURY_ROW_SCHEMA,
            "data_fidelity": PLAYER_INJURY_FIDELITY,
            "date_iso": date_iso,
            "poly_slug": poly_slug,
            "kalshi_event_ticker": event_ticker,
            "away_team": away_team,
            "home_team": home_team,
            "winner_team": espn_winner,
            "final_away_score": int(game["final_away_score"]),
            "final_home_score": int(game["final_home_score"]),
            "tipoff_utc_s": tipoff_ts,
            "settled_utc_ms": settled_utc_ms,
            "kalshi_t3m": {
                "candle_end_ts": t3m_ts,
                "away_bid": t3m_bid,
                "away_ask": t3m_ask,
                "away_mid": t3m_mid,
            },
            "kalshi_t1h": t1h_obj,
            "kalshi_t4h": t4h_obj,
            "injury_pdf_pretip": {
                "pdf_date_iso": pretip_pdf["pdf_date_iso"],
                "pdf_slot": pretip_pdf["pdf_slot"],
                "published_utc_s": pretip_pdf["published_utc_s"],
                "lead_secs_before_tipoff": pretip_pdf["lead_secs_before_tipoff"],
                "not_yet_submitted_away": pretip_pdf["not_yet_submitted_away"],
                "not_yet_submitted_home": pretip_pdf["not_yet_submitted_home"],
                "listed_rows": len(pretip_pdf["rows"]),
            },
            "injury_pdf_t1h": (
                {
                    "pdf_date_iso": t1h_pdf["pdf_date_iso"],
                    "pdf_slot": t1h_pdf["pdf_slot"],
                    "published_utc_s": t1h_pdf["published_utc_s"],
                    "lead_secs_before_tipoff": t1h_pdf["lead_secs_before_tipoff"],
                }
                if t1h_pdf is not None
                else None
            ),
            "injury_pdf_early": (
                {
                    "pdf_date_iso": early_pdf["pdf_date_iso"],
                    "pdf_slot": early_pdf["pdf_slot"],
                    "published_utc_s": early_pdf["published_utc_s"],
                    "lead_secs_before_tipoff": early_pdf["lead_secs_before_tipoff"],
                }
                if early_pdf is not None
                else None
            ),
            "features": {**team_feats, **player_feats},
            "features_t1h": t1h_features,
        },
        None,
    )


def fetch_player_injury_study_dataset(
    season_start_date: str,
    eval_start_date: str,
    end_date: str,
    out_path: Path,
    *,
    max_workers: int = 8,
    fetch_fn: Any = fetch_json_https,
    fetch_pdf_fn: Any = _fetch_pdf_bytes_https,
) -> dict[str, Any]:
    """Fetch full regular-season ESPN boxscores + official 30m NBA Injury PDFs + Kalshi quotes."""
    # 1. Index all regular-season completed games
    season_games: list[dict[str, Any]] = []
    for date_iso in _iter_dates(season_start_date, end_date):
        compact = date_iso.replace("-", "")
        sb = fetch_fn(
            f"https://site.api.espn.com/apis/site/v2/sports/basketball/nba/scoreboard?dates={compact}"
        )
        for ev in sb.get("events") or []:
            season_type = (ev.get("season") or {}).get("type")
            if season_type not in (2, 3):
                continue
            comps = ev.get("competitions") or []
            if not comps:
                continue
            comp = comps[0]
            if not ((comp.get("status") or {}).get("type") or {}).get("completed"):
                continue
            away_c = next((c for c in comp.get("competitors", []) if c.get("homeAway") == "away"), None)
            home_c = next((c for c in comp.get("competitors", []) if c.get("homeAway") == "home"), None)
            if not away_c or not home_c:
                continue
            away_team = normalize_espn_team_abbr((away_c.get("team") or {}).get("abbreviation", ""))
            home_team = normalize_espn_team_abbr((home_c.get("team") or {}).get("abbreviation", ""))
            if not away_team or not home_team:
                continue
            tipoff_ts = _parse_iso_to_utc_s(ev.get("date"))
            if tipoff_ts is None:
                continue
            try:
                a_sc = int(away_c.get("score"))
                h_sc = int(home_c.get("score"))
            except (TypeError, ValueError):
                continue
            if a_sc == h_sc:
                continue
            ev_id = str(ev.get("id") or "").strip()
            if not ev_id:
                continue
            season_games.append(
                {
                    "date_iso": date_iso,
                    "ev_id": ev_id,
                    "away_team": away_team,
                    "home_team": home_team,
                    "winner_team": away_team if a_sc > h_sc else home_team,
                    "final_away_score": a_sc,
                    "final_home_score": h_sc,
                    "tipoff_utc_s": tipoff_ts,
                }
            )

    # 2. Compute strictly-PIT team Elo/margin/rest features
    pit_games = compute_strict_pit_season_features(season_games)

    # 3. Fetch ESPN Summary boxscores in parallel for all regular-season games
    boxscores_by_ev: dict[str, dict[str, list[dict[str, Any]]]] = {}
    with concurrent.futures.ThreadPoolExecutor(max_workers=max(1, int(max_workers))) as pool:
        futs = [pool.submit(_fetch_espn_boxscore_for_game, g, fetch_fn=fetch_fn) for g in pit_games]
        for fut in concurrent.futures.as_completed(futs):
            ev_id, bmap = fut.result()
            if bmap:
                boxscores_by_ev[ev_id] = bmap

    # 4. Walk calendar dates strictly in day-batch order so player stats NEVER leak same-day games
    by_date: dict[str, list[dict[str, Any]]] = defaultdict(list)
    for g in pit_games:
        by_date[g["date_iso"]].append(g)

    team_player_stats: dict[str, dict[str, dict[str, Any]]] = defaultdict(dict)
    recent_team_rosters: dict[str, deque[set[str]]] = defaultdict(lambda: deque(maxlen=5))

    eval_tasks: list[tuple[dict[str, Any], dict[str, dict[str, Any]], dict[str, dict[str, Any]], deque[set[str]], deque[set[str]]]] = []
    for d in sorted(by_date):
        day_games = sorted(by_date[d], key=lambda g: (int(g["tipoff_utc_s"]), str(g["ev_id"])))
        # Snapshot strictly PIT prior player stats BEFORE applying today's boxscores
        if eval_start_date <= d <= end_date:
            for g in day_games:
                away = g["away_team"]
                home = g["home_team"]
                away_snap = {k: dict(v) for k, v in team_player_stats[away].items()}
                home_snap = {k: dict(v) for k, v in team_player_stats[home].items()}
                away_rec = deque(set(s) for s in recent_team_rosters[away])
                home_rec = deque(set(s) for s in recent_team_rosters[home])
                eval_tasks.append((g, away_snap, home_snap, away_rec, home_rec))

        # Apply today's completed boxscores AFTER snapshotting today's eval games
        for g in day_games:
            bmap = boxscores_by_ev.get(str(g["ev_id"]))
            if not bmap:
                continue
            for team_abbr in (g["away_team"], g["home_team"]):
                plist = bmap.get(team_abbr) or []
                played_10m: set[str] = set()
                for p in plist:
                    pnorm = p["player_norm"]
                    rec = team_player_stats[team_abbr].get(pnorm)
                    if rec is None:
                        rec = {"gp": 0, "total_min": 0.0, "total_gmsc": 0.0, "total_pm": 0.0}
                        team_player_stats[team_abbr][pnorm] = rec
                    rec["gp"] += 1
                    rec["total_min"] += float(p["minutes"])
                    rec["total_gmsc"] += float(p["gmsc"])
                    rec["total_pm"] += float(p["plus_minus"])
                    if float(p["minutes"]) >= 10.0:
                        played_10m.add(pnorm)
                if played_10m:
                    recent_team_rosters[team_abbr].append(played_10m)

    # 5. Enrich eval window games with Kalshi 1m pre-game quotes + official NBA 30m Injury PDFs
    injury_cache = NbaInjuryReportCache(fetch_pdf_fn=fetch_pdf_fn)
    rows: list[dict[str, Any]] = []
    skipped: list[dict[str, Any]] = []
    with concurrent.futures.ThreadPoolExecutor(max_workers=max(1, int(max_workers))) as pool:
        futs = [
            pool.submit(
                _enrich_eval_game_kalshi_and_injury,
                g,
                away_pit_players=a_snap,
                home_pit_players=h_snap,
                away_recent_rosters=a_rec,
                home_recent_rosters=h_rec,
                injury_cache=injury_cache,
                fetch_fn=fetch_fn,
            )
            for (g, a_snap, h_snap, a_rec, h_rec) in eval_tasks
        ]
        for fut in concurrent.futures.as_completed(futs):
            row, err = fut.result()
            if err is not None:
                skipped.append(err)
            elif row is not None:
                rows.append(row)

    rows.sort(key=lambda r: (int(r["tipoff_utc_s"]), r["date_iso"], r["poly_slug"]))
    out_path.parent.mkdir(parents=True, exist_ok=True)
    with out_path.open("w", encoding="utf-8") as fh:
        for r in rows:
            fh.write(json.dumps(r, sort_keys=True, separators=(",", ":")) + "\n")

    raw_bytes = out_path.read_bytes()
    dataset_sha256 = sha256_jcs_value({"raw_len": len(raw_bytes), "content": raw_bytes.decode("utf-8")})
    return {
        "schema_version": "monday.nba_player_injury_fetch_manifest.v1",
        "data_fidelity": PLAYER_INJURY_FIDELITY,
        "season_start_date": season_start_date,
        "eval_date_range": [eval_start_date, end_date],
        "regular_season_games_indexed": len(pit_games),
        "boxscores_fetched": len(boxscores_by_ev),
        "eval_candidates": len(eval_tasks),
        "games_written": len(rows),
        "games_skipped": len(skipped),
        "skip_reasons": dict(Counter(str(s.get("reason", "unknown")).split(":")[0] for s in skipped)),
        "dataset_path": str(out_path),
        "dataset_sha256": dataset_sha256,
    }


def _evaluate_pregame_taker_arm(
    rows_with_preds: list[tuple[dict[str, Any], float]],
    *,
    quote_key: str,
    min_edge_bps: float,
    fee_rate: float,
    fixed_stake_usd: float = 100.0,
) -> dict[str, Any]:
    """Evaluate real-ask pre-game Taker trades when `model_prob - real_ask >= min_edge`."""
    min_edge = min_edge_bps / 10_000.0
    trades: list[dict[str, Any]] = []
    for r, pred_away in rows_with_preds:
        q = r.get(quote_key)
        if not isinstance(q, dict):
            continue
        away_ask = float(q["away_ask"])
        home_ask = round(1.0 - float(q["away_bid"]), 6)
        pred_home = 1.0 - pred_away
        edge_away = pred_away - away_ask
        edge_home = pred_home - home_ask
        if edge_away >= min_edge and edge_away >= edge_home and is_valid_prob(away_ask):
            trades.append(
                {
                    "poly_slug": r["poly_slug"],
                    "settled_utc_ms": r["settled_utc_ms"],
                    "entry_ask": away_ask,
                    "fair_prob": pred_away,
                    "won": r["winner_team"] == r["away_team"],
                    "fixed_stake_usd": fixed_stake_usd,
                }
            )
        elif edge_home >= min_edge and is_valid_prob(home_ask):
            trades.append(
                {
                    "poly_slug": r["poly_slug"],
                    "settled_utc_ms": r["settled_utc_ms"],
                    "entry_ask": home_ask,
                    "fair_prob": pred_home,
                    "won": r["winner_team"] == r["home_team"],
                    "fixed_stake_usd": fixed_stake_usd,
                }
            )
    return _evaluate_trade_list(trades, fee_rate=fee_rate)


def _standardize_fit(
    train_pool: list[dict[str, Any]],
    feat_keys: list[str],
    *,
    feature_field: str = "features",
) -> tuple[dict[str, float], dict[str, float]]:
    means: dict[str, float] = {}
    stds: dict[str, float] = {}
    for k in feat_keys:
        vals = [float(r[feature_field][k]) for r in train_pool]
        mu = sum(vals) / len(vals)
        var = sum((v - mu) ** 2 for v in vals) / len(vals)
        means[k] = mu
        stds[k] = math.sqrt(var) if var > 1e-12 else 1.0
    return means, stds


def _vectorize(
    r: dict[str, Any],
    feat_keys: list[str],
    means: dict[str, float],
    stds: dict[str, float],
    *,
    feature_field: str = "features",
) -> list[float]:
    return [1.0] + [(float(r[feature_field][k]) - means[k]) / stds[k] for k in feat_keys]


def run_player_injury_brier_study(
    dataset_path: Path,
    *,
    min_train_games: int = 80,
    l2_lambda: float = 15.0,
) -> dict[str, Any]:
    """Run expanding-window strict-PIT Player Impact + Official Injury PDF Brier challenge."""
    raw_bytes = dataset_path.read_bytes()
    dataset_sha256 = sha256_jcs_value({"raw_len": len(raw_bytes), "content": raw_bytes.decode("utf-8")})
    rows: list[dict[str, Any]] = []
    pit_violations = 0
    incomplete_injury_rows_skipped = 0

    for line in raw_bytes.decode("utf-8").splitlines():
        s = line.strip()
        if not s:
            continue
        r = json.loads(s)
        if r.get("schema_version") != PLAYER_INJURY_ROW_SCHEMA:
            raise ValueError(f"Unsupported schema_version: {r.get('schema_version')}")
        tip = int(r["tipoff_utc_s"])
        t3m = r.get("kalshi_t3m") or {}
        pdf_pre = r.get("injury_pdf_pretip") or {}
        t3m_ts = int(t3m.get("candle_end_ts", tip))
        pdf_pre_ts = int(pdf_pre.get("published_utc_s", tip))
        # Enforce freshness [tip - 1800, tip - 180] and strict causality (pdf_pre_ts <= t3m_ts <= tip - 180)
        if t3m_ts > tip - 180 or t3m_ts < tip - 1800:
            pit_violations += 1
            continue
        if pdf_pre_ts > tip - 180 or pdf_pre_ts > t3m_ts:
            pit_violations += 1
            continue
        # Fail closed on missing matchup or unsubmitted injury reports
        if (
            bool(pdf_pre.get("not_yet_submitted_away"))
            or bool(pdf_pre.get("not_yet_submitted_home"))
            or int(pdf_pre.get("listed_rows", 0)) <= 0
        ):
            incomplete_injury_rows_skipped += 1
            continue
        t1h = r.get("kalshi_t1h")
        if isinstance(t1h, dict):
            t1h_ts = int(t1h.get("candle_end_ts", tip))
            if t1h_ts > tip - 3600 or t1h_ts < tip - 5400:
                pit_violations += 1
                continue
        pdf_1h = r.get("injury_pdf_t1h")
        if isinstance(pdf_1h, dict) and int(pdf_1h.get("published_utc_s", tip)) > tip - 3600:
            pit_violations += 1
            continue
        t4h = r.get("kalshi_t4h")
        if isinstance(t4h, dict) and int(t4h.get("candle_end_ts", tip)) > tip - 14400:
            pit_violations += 1
            continue
        rows.append(r)

    if not rows:
        raise ValueError(f"No valid rows in {dataset_path}")

    rows.sort(key=lambda r: (int(r["tipoff_utc_s"]), r["date_iso"], r["poly_slug"]))
    dates = sorted({r["date_iso"] for r in rows})
    by_date: dict[str, list[dict[str, Any]]] = defaultdict(list)
    for r in rows:
        by_date[r["date_iso"]].append(r)

    team_keys = ["elo_diff", "season_margin_diff", "last10_margin_diff", "rest_days_diff", "b2b_diff"]
    player_injury_keys = [
        "elo_diff",
        "season_margin_diff",
        "last10_margin_diff",
        "rest_days_diff",
        "b2b_diff",
        "available_roster_impact_diff",
        "net_missing_impact_diff",
        "net_newly_missing_diff",
        "net_returning_diff",
    ]
    residual_keys = [
        "available_roster_impact_diff",
        "net_newly_missing_diff",
        "net_returning_diff",
        "net_late_injury_shock_diff",
        "b2b_diff",
    ]

    oos_rows: list[dict[str, Any]] = []
    oos_y: list[float] = []
    oos_mkt_t3m: list[float] = []
    oos_team_only: list[float] = []
    oos_player_inj: list[float] = []
    oos_mkt_t3m_res: list[float] = []

    oos_t1h_rows: list[dict[str, Any]] = []
    oos_t1h_y: list[float] = []
    oos_t1h_mkt: list[float] = []
    oos_t1h_res: list[float] = []
    oos_t1h_indep: list[float] = []

    convergence_failures = 0
    prior_settled: list[dict[str, Any]] = []

    for d in dates:
        day_rows = by_date[d]
        # Strict per-horizon decision cutoffs so training labels settled AFTER decision time never leak
        first_day_t3m_decision_ms = min(int(r["tipoff_utc_s"]) - 180 for r in day_rows) * 1000
        first_day_t1h_decision_ms = min(int(r["tipoff_utc_s"]) - 3600 for r in day_rows) * 1000
        train_pool = [r for r in prior_settled if int(r["settled_utc_ms"]) <= first_day_t3m_decision_ms]

        if len(train_pool) >= min_train_games:
            y_tr = [1.0 if r["winner_team"] == r["away_team"] else 0.0 for r in train_pool]
            zero_off = [0.0] * len(train_pool)
            mkt_t3m_off = [_logit(float(r["kalshi_t3m"]["away_mid"])) for r in train_pool]

            m_tm, s_tm = _standardize_fit(train_pool, team_keys)
            x_tm = [_vectorize(r, team_keys, m_tm, s_tm) for r in train_pool]
            w_tm, ok_tm = _fit_l2_logistic_residual(x_tm, zero_off, y_tr, l2_lambda=l2_lambda)

            m_pi, s_pi = _standardize_fit(train_pool, player_injury_keys)
            x_pi = [_vectorize(r, player_injury_keys, m_pi, s_pi) for r in train_pool]
            w_pi, ok_pi = _fit_l2_logistic_residual(x_pi, zero_off, y_tr, l2_lambda=l2_lambda)

            m_rs, s_rs = _standardize_fit(train_pool, residual_keys)
            x_rs = [_vectorize(r, residual_keys, m_rs, s_rs) for r in train_pool]
            w_rs, ok_rs = _fit_l2_logistic_residual(x_rs, mkt_t3m_off, y_tr, l2_lambda=l2_lambda)

            # T-1h models trained strictly on games settled BEFORE the earliest T-1h decision time
            t1h_pool = [
                r
                for r in prior_settled
                if int(r["settled_utc_ms"]) <= first_day_t1h_decision_ms
                and isinstance(r.get("kalshi_t1h"), dict)
                and isinstance(r.get("features_t1h"), dict)
                and isinstance(r.get("injury_pdf_t1h"), dict)
                and int(r["injury_pdf_t1h"]["published_utc_s"])
                <= int(r["kalshi_t1h"]["candle_end_ts"])
            ]
            w_t1h: list[float] | None = None
            w_t1h_indep: list[float] | None = None
            m_t1h: dict[str, float] = {}
            s_t1h: dict[str, float] = {}
            m_t1h_pi: dict[str, float] = {}
            s_t1h_pi: dict[str, float] = {}
            if len(t1h_pool) >= min_train_games:
                y_1h = [1.0 if r["winner_team"] == r["away_team"] else 0.0 for r in t1h_pool]
                off_1h = [_logit(float(r["kalshi_t1h"]["away_mid"])) for r in t1h_pool]
                m_t1h, s_t1h = _standardize_fit(t1h_pool, residual_keys, feature_field="features_t1h")
                x_1h = [
                    _vectorize(r, residual_keys, m_t1h, s_t1h, feature_field="features_t1h")
                    for r in t1h_pool
                ]
                w_cand, ok_1h = _fit_l2_logistic_residual(x_1h, off_1h, y_1h, l2_lambda=l2_lambda)
                m_t1h_pi, s_t1h_pi = _standardize_fit(
                    t1h_pool, player_injury_keys, feature_field="features_t1h"
                )
                x_1h_pi = [
                    _vectorize(r, player_injury_keys, m_t1h_pi, s_t1h_pi, feature_field="features_t1h")
                    for r in t1h_pool
                ]
                w_cand_indep, ok_1h_pi = _fit_l2_logistic_residual(
                    x_1h_pi, [0.0] * len(t1h_pool), y_1h, l2_lambda=l2_lambda
                )
                if ok_1h and ok_1h_pi:
                    w_t1h = w_cand
                    w_t1h_indep = w_cand_indep

            if not (ok_tm and ok_pi and ok_rs):
                convergence_failures += 1
            else:
                for r in day_rows:
                    y = 1.0 if r["winner_team"] == r["away_team"] else 0.0
                    p_mkt = float(r["kalshi_t3m"]["away_mid"])
                    p_tm = _sigmoid(sum(w * x for w, x in zip(w_tm, _vectorize(r, team_keys, m_tm, s_tm))))
                    p_pi = _sigmoid(
                        sum(w * x for w, x in zip(w_pi, _vectorize(r, player_injury_keys, m_pi, s_pi)))
                    )
                    p_rs = _sigmoid(
                        _logit(p_mkt)
                        + sum(w * x for w, x in zip(w_rs, _vectorize(r, residual_keys, m_rs, s_rs)))
                    )
                    oos_rows.append(r)
                    oos_y.append(y)
                    oos_mkt_t3m.append(p_mkt)
                    oos_team_only.append(p_tm)
                    oos_player_inj.append(p_pi)
                    oos_mkt_t3m_res.append(p_rs)

                    if (
                        w_t1h is not None
                        and w_t1h_indep is not None
                        and isinstance(r.get("kalshi_t1h"), dict)
                        and isinstance(r.get("features_t1h"), dict)
                        and isinstance(r.get("injury_pdf_t1h"), dict)
                        and int(r["injury_pdf_t1h"]["published_utc_s"])
                        <= int(r["kalshi_t1h"]["candle_end_ts"])
                    ):
                        p_1h_mkt = float(r["kalshi_t1h"]["away_mid"])
                        p_1h_res = _sigmoid(
                            _logit(p_1h_mkt)
                            + sum(
                                w * x
                                for w, x in zip(
                                    w_t1h,
                                    _vectorize(r, residual_keys, m_t1h, s_t1h, feature_field="features_t1h"),
                                )
                            )
                        )
                        p_1h_indep = _sigmoid(
                            sum(
                                w * x
                                for w, x in zip(
                                    w_t1h_indep,
                                    _vectorize(
                                        r, player_injury_keys, m_t1h_pi, s_t1h_pi, feature_field="features_t1h"
                                    ),
                                )
                            )
                        )
                        oos_t1h_rows.append(r)
                        oos_t1h_y.append(y)
                        oos_t1h_mkt.append(p_1h_mkt)
                        oos_t1h_res.append(p_1h_res)
                        oos_t1h_indep.append(p_1h_indep)

        prior_settled.extend(day_rows)

    # Diagnostic final-fold weights (attribution only, not used for OOS predictions)
    diag_weights: dict[str, dict[str, float]] = {}
    if len(rows) >= min_train_games:
        y_all = [1.0 if r["winner_team"] == r["away_team"] else 0.0 for r in rows]
        m_all, s_all = _standardize_fit(rows, player_injury_keys)
        x_all = [_vectorize(r, player_injury_keys, m_all, s_all) for r in rows]
        w_all, ok_all = _fit_l2_logistic_residual(x_all, [0.0] * len(rows), y_all, l2_lambda=l2_lambda)
        if ok_all:
            diag_weights["player_lineup_injury_full_fit_diagnostic"] = {
                k: round(w, 6) for k, w in zip(["intercept"] + player_injury_keys, w_all)
            }
        m_rall, s_rall = _standardize_fit(rows, residual_keys)
        x_rall = [_vectorize(r, residual_keys, m_rall, s_rall) for r in rows]
        off_all = [_logit(float(r["kalshi_t3m"]["away_mid"])) for r in rows]
        w_rall, ok_rall = _fit_l2_logistic_residual(x_rall, off_all, y_all, l2_lambda=l2_lambda)
        if ok_rall:
            diag_weights["market_t3m_residual_full_fit_diagnostic"] = {
                k: round(w, 6) for k, w in zip(["intercept"] + residual_keys, w_rall)
            }

    brier_t3m = {
        "oos_games": len(oos_rows),
        "convergence_failures": convergence_failures,
        "kalshi_close_t3m": _score_forecast_series(oos_mkt_t3m, oos_mkt_t3m, oos_y),
        "team_only_lr_control": _score_forecast_series(oos_team_only, oos_mkt_t3m, oos_y),
        "player_lineup_injury_lr": _score_forecast_series(oos_player_inj, oos_mkt_t3m, oos_y),
        "market_t3m_plus_injury_residual_lr": _score_forecast_series(
            oos_mkt_t3m_res, oos_mkt_t3m, oos_y
        ),
    }

    # Incremental Brier skill of adding Player Injury PDF over Team-Only Control
    tm_brier = brier_t3m["team_only_lr_control"]["brier"]
    pi_brier = brier_t3m["player_lineup_injury_lr"]["brier"]
    brier_t3m["player_injury_skill_vs_team_only"] = (
        round((tm_brier - pi_brier) / tm_brier, 6)
        if (tm_brier is not None and pi_brier is not None and tm_brier > 0.0)
        else None
    )

    brier_t1h = {
        "oos_games": len(oos_t1h_rows),
        "kalshi_t1h": _score_forecast_series(oos_t1h_mkt, oos_t1h_mkt, oos_t1h_y),
        "player_lineup_injury_lr_vs_t1h": _score_forecast_series(
            oos_t1h_indep, oos_t1h_mkt, oos_t1h_y
        ),
        "market_t1h_plus_injury_residual_lr": _score_forecast_series(
            oos_t1h_res, oos_t1h_mkt, oos_t1h_y
        ),
    }

    # Pre-game real-ask Taker arms (Polymarket V2 0.05 & Kalshi 0.07)
    taker_arms = {
        "player_injury_t3m_edge300_poly_v2": _evaluate_pregame_taker_arm(
            list(zip(oos_rows, oos_player_inj)),
            quote_key="kalshi_t3m",
            min_edge_bps=300.0,
            fee_rate=POLYMARKET_V2_TAKER_FEE_RATE,
        ),
        "player_injury_t3m_edge300_kalshi": _evaluate_pregame_taker_arm(
            list(zip(oos_rows, oos_player_inj)),
            quote_key="kalshi_t3m",
            min_edge_bps=300.0,
            fee_rate=KALSHI_TAKER_FEE_RATE,
        ),
        "market_t3m_residual_edge150_poly_v2": _evaluate_pregame_taker_arm(
            list(zip(oos_rows, oos_mkt_t3m_res)),
            quote_key="kalshi_t3m",
            min_edge_bps=150.0,
            fee_rate=POLYMARKET_V2_TAKER_FEE_RATE,
        ),
        "market_t1h_residual_edge150_poly_v2": _evaluate_pregame_taker_arm(
            list(zip(oos_t1h_rows, oos_t1h_res)),
            quote_key="kalshi_t1h",
            min_edge_bps=150.0,
            fee_rate=POLYMARKET_V2_TAKER_FEE_RATE,
        ),
        "player_injury_t1h_edge300_poly_v2": _evaluate_pregame_taker_arm(
            list(zip(oos_t1h_rows, oos_t1h_indep)),
            quote_key="kalshi_t1h",
            min_edge_bps=300.0,
            fee_rate=POLYMARKET_V2_TAKER_FEE_RATE,
        ),
    }

    # Dataset coverage diagnostics
    games_with_matched_injuries = sum(
        1
        for r in rows
        if (r["features"]["away_matched_injured"] + r["features"]["home_matched_injured"]) > 0
    )
    games_with_late_shock = sum(
        1
        for r in rows
        if abs(float(r["features"]["net_late_injury_shock_diff"])) > 0.5
    )

    has_oos = len(oos_rows) > 0
    evaluation_status = "evaluated" if has_oos else "insufficient_oos_evidence"
    indep_beats_close = has_oos and (
        (brier_t3m["player_lineup_injury_lr"]["brier_skill_vs_market"] or -1.0) > 0.005
    )
    residual_beats_close = has_oos and (
        (brier_t3m["market_t3m_plus_injury_residual_lr"]["brier_skill_vs_market"] or -1.0) > 0.005
    )
    t1h_beats_market = len(oos_t1h_rows) > 0 and (
        (brier_t1h["market_t1h_plus_injury_residual_lr"]["brier_skill_vs_market"] or -1.0) > 0.005
    )
    taker_passed = has_oos and any(
        int(arm["trades"]) >= 20
        and float(arm["binomial_z_vs_eff_cost"] or 0.0) >= 1.96
        and float(arm["net_return_bps"] or 0.0) > 0.0
        for arm in taker_arms.values()
    )
    falsified_verdict: bool | None = (
        not (indep_beats_close or residual_beats_close or t1h_beats_market or taker_passed)
        if has_oos
        else None
    )

    body = {
        "schema_version": PLAYER_INJURY_REPORT_SCHEMA,
        "execution_mode": "SHADOW_ONLY_ZERO_REAL_MONEY",
        "data_fidelity": PLAYER_INJURY_FIDELITY,
        "evaluation_status": evaluation_status,
        "dataset_path": str(dataset_path),
        "dataset_sha256": dataset_sha256,
        "date_range": [dates[0], dates[-1]],
        "total_games": len(rows),
        "incomplete_injury_rows_skipped": incomplete_injury_rows_skipped,
        "oos_games": len(oos_rows),
        "oos_t1h_games": len(oos_t1h_rows),
        "pit_violations": pit_violations,
        "coverage_diagnostics": {
            "games_with_matched_pit_injuries": games_with_matched_injuries,
            "games_with_matched_pit_injuries_pct": round(games_with_matched_injuries / len(rows), 4),
            "games_with_late_injury_shock": games_with_late_shock,
            "mean_pdf_lead_mins": round(
                sum(int(r["injury_pdf_pretip"]["lead_secs_before_tipoff"]) for r in rows)
                / (60.0 * len(rows)),
                2,
            ),
        },
        "pregame_t3m_brier_challenge": brier_t3m,
        "pregame_t1h_brier_challenge": brier_t1h,
        "pregame_real_ask_taker_arms": taker_arms,
        "diagnostic_full_fit_weights": diag_weights,
        "independent_model_beats_kalshi_close_brier": indep_beats_close,
        "residual_model_beats_kalshi_close_brier": residual_beats_close,
        "t1h_residual_beats_kalshi_t1h_brier": t1h_beats_market,
        "real_ask_taker_passed_oos": taker_passed,
        "falsified": falsified_verdict,
    }
    report_sha256 = sha256_jcs_value(body)
    return {**body, "report_sha256": report_sha256}
