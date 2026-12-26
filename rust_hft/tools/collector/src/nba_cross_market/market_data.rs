//! Read-only async multi-venue market data acquisition across Polymarket Protocol V2,
//! Kalshi CFTC (`KXNBAGAME`), and ESPN NBA Scoreboard / Injury feeds.

use std::collections::HashMap;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use chrono::DateTime;
use futures::stream::{self, StreamExt};
use reqwest::{redirect, Client, Url};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::spec::{
    build_kalshi_nba_event_ticker, normalize_espn_team_abbr, polymarket_v2_taker_fee_per_share,
};

const ALLOWED_PUBLIC_HOSTS: &[&str] = &[
    "gamma-api.polymarket.com",
    "clob.polymarket.com",
    "api.elections.kalshi.com",
    "site.api.espn.com",
];

/// Single price/size rung on an outcome order book (`price` in `(0, 1)` USD per share).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BookLevel {
    pub price: f64,
    pub size_shares: f64,
}

/// Share-weighted VWAP and Polymarket V2 fee across an executable ask-depth slice.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AskSliceExecution {
    pub total_shares: f64,
    pub vwap_ask: f64,
    pub fee_per_share: f64,
}

/// Normalized binary outcome CLOB order book with bids sorted descending and asks ascending.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct OutcomeOrderBook {
    pub token_id: String,
    pub bids: Vec<BookLevel>,
    pub asks: Vec<BookLevel>,
}

impl OutcomeOrderBook {
    pub const MAX_NORMALIZED_LEVELS: usize = 512;

    pub fn from_unsorted_levels(
        token_id: impl Into<String>,
        mut bids: Vec<BookLevel>,
        mut asks: Vec<BookLevel>,
    ) -> Self {
        bids.retain(|lvl| {
            lvl.price.is_finite()
                && lvl.size_shares.is_finite()
                && lvl.price > 0.0
                && lvl.price < 1.0
                && lvl.size_shares > 0.0
        });
        asks.retain(|lvl| {
            lvl.price.is_finite()
                && lvl.size_shares.is_finite()
                && lvl.price > 0.0
                && lvl.price < 1.0
                && lvl.size_shares > 0.0
        });
        bids.sort_by(|a, b| b.price.total_cmp(&a.price));
        asks.sort_by(|a, b| a.price.total_cmp(&b.price));

        let coalesce = |levels: Vec<BookLevel>| -> Vec<BookLevel> {
            let mut merged: Vec<BookLevel> = Vec::with_capacity(levels.len());
            for lvl in levels {
                if let Some(last) = merged.last_mut() {
                    if (last.price - lvl.price).abs() < 1e-12 {
                        last.size_shares += lvl.size_shares;
                        continue;
                    }
                }
                merged.push(lvl);
                if merged.len() >= Self::MAX_NORMALIZED_LEVELS {
                    break;
                }
            }
            merged
        };

        Self {
            token_id: token_id.into(),
            bids: coalesce(bids),
            asks: coalesce(asks),
        }
    }

    pub fn best_bid(&self) -> Option<f64> {
        self.bids.first().map(|lvl| lvl.price)
    }

    pub fn best_ask(&self) -> Option<f64> {
        self.asks.first().map(|lvl| lvl.price)
    }

    pub fn has_valid_two_sided_book(&self) -> bool {
        match (self.best_bid(), self.best_ask()) {
            (Some(bid), Some(ask)) => ask > bid,
            _ => false,
        }
    }

    pub fn mid_price(&self) -> Option<f64> {
        match (self.best_bid(), self.best_ask()) {
            (Some(bid), Some(ask)) if ask > bid => Some(0.5 * (bid + ask)),
            _ => None,
        }
    }

    pub fn total_ask_usd(&self) -> f64 {
        self.asks
            .iter()
            .map(|lvl| lvl.price * lvl.size_shares)
            .sum()
    }

    pub fn top_n_bid_usd(&self, n: usize) -> f64 {
        self.bids
            .iter()
            .take(n)
            .map(|lvl| lvl.price * lvl.size_shares)
            .sum()
    }

    pub fn top_n_ask_usd(&self, n: usize) -> f64 {
        self.asks
            .iter()
            .take(n)
            .map(|lvl| lvl.price * lvl.size_shares)
            .sum()
    }

    /// Computes executable ask VWAP (`USD / share`) and exact share-weighted Polymarket V2
    /// taker fee (`USD / share`) across each consumed ask level for `target_usd` notional.
    /// Returns `None` when cumulative visible ask depth cannot cover `target_usd`.
    pub fn ask_execution_for_usd(
        &self,
        target_usd: f64,
        fee_rate: f64,
        fee_exponent: f64,
    ) -> Option<AskSliceExecution> {
        if !target_usd.is_finite() || target_usd <= 0.0 {
            let ask = self.best_ask()?;
            let fee = polymarket_v2_taker_fee_per_share(ask, fee_rate, fee_exponent);
            return Some(AskSliceExecution {
                total_shares: 0.0,
                vwap_ask: ask,
                fee_per_share: fee,
            });
        }
        let mut remaining_usd = target_usd;
        let mut total_shares = 0.0;
        let mut spent_usd = 0.0;
        let mut total_fee_usd = 0.0;
        for lvl in &self.asks {
            let rung_usd = lvl.price * lvl.size_shares;
            if rung_usd <= 0.0 {
                continue;
            }
            let take_usd = remaining_usd.min(rung_usd);
            let rung_shares = take_usd / lvl.price;
            let rung_fee_per_share =
                polymarket_v2_taker_fee_per_share(lvl.price, fee_rate, fee_exponent);
            total_shares += rung_shares;
            spent_usd += take_usd;
            total_fee_usd += rung_shares * rung_fee_per_share;
            remaining_usd -= take_usd;
            if remaining_usd <= 1e-6 {
                break;
            }
        }
        if remaining_usd > 1e-4 || total_shares <= 0.0 {
            None
        } else {
            Some(AskSliceExecution {
                total_shares,
                vwap_ask: spent_usd / total_shares,
                fee_per_share: total_fee_usd / total_shares,
            })
        }
    }

    /// Computes executable ask VWAP (`USD / share`) required to buy `target_usd` notional.
    /// Returns `None` when cumulative visible ask depth cannot cover `target_usd`.
    pub fn ask_vwap_for_usd(&self, target_usd: f64) -> Option<f64> {
        self.ask_execution_for_usd(target_usd, 0.0, 1.0)
            .map(|exec| exec.vwap_ask)
    }
}

/// Polymarket daily NBA game moneyline event + sorted Protocol V2 CLOB books.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PolymarketNbaGame {
    pub date_iso: String,
    pub away_team: String,
    pub home_team: String,
    pub slug: String,
    pub title: String,
    pub description: String,
    pub volume_24h_usd: Option<f64>,
    pub start_time_utc_ms: Option<i64>,
    #[serde(default)]
    pub poly_venue_settled: bool,
    #[serde(default = "default_accepting_orders")]
    pub poly_accepting_orders: bool,
    pub away_token_id: String,
    pub home_token_id: String,
    pub away_book: OutcomeOrderBook,
    pub home_book: OutcomeOrderBook,
}

fn default_accepting_orders() -> bool {
    true
}

/// Kalshi `KXNBAGAME` anchor midpoints and per-outcome settlement rule texts for one NBA matchup.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KalshiNbaGame {
    pub event_ticker: String,
    pub away_team: String,
    pub home_team: String,
    pub away_mid: Option<f64>,
    pub home_mid: Option<f64>,
    pub away_rules_text: Option<String>,
    pub home_rules_text: Option<String>,
}

/// Live ESPN period, clock, score, and status detail parsed from the scoreboard event.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct EspnLiveGameStatus {
    pub period: Option<u32>,
    pub clock_secs: Option<f64>,
    pub display_clock: Option<String>,
    pub status_name: String,
    pub status_detail: String,
    pub away_score: Option<i32>,
    pub home_score: Option<i32>,
}

/// ESPN game state, vig-free sportsbook consensus probabilities, BPI projections, and Out counts.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EspnGameAnchor {
    pub away_team: String,
    pub home_team: String,
    pub state: String,
    pub tipoff_utc_ms: Option<i64>,
    pub away_sportsbook_prob: Option<f64>,
    pub home_sportsbook_prob: Option<f64>,
    pub away_bpi_prob: Option<f64>,
    pub home_bpi_prob: Option<f64>,
    #[serde(default)]
    pub live_status: Option<EspnLiveGameStatus>,
}

#[derive(Debug, Clone, Default)]
pub struct EspnNbaContext {
    pub games_by_pair: HashMap<(String, String), EspnGameAnchor>,
    pub out_counts_by_team: HashMap<String, u32>,
    pub injuries_feed_healthy: bool,
}

impl EspnNbaContext {
    /// Returns verified Out count for `team` only when the league-wide ESPN injury feed parsed
    /// cleanly AND `team` has an explicit verified injury array entry (never fabricating `0` for
    /// missing teams).
    pub fn verified_out_count(&self, team: &str) -> Option<u32> {
        if !self.injuries_feed_healthy {
            return None;
        }
        self.out_counts_by_team.get(team).copied()
    }
}

/// Converts an American moneyline (`-150`, `+130`) to raw implied probability in `(0, 1)`.
pub fn american_moneyline_to_raw_prob(moneyline: f64) -> Option<f64> {
    if !moneyline.is_finite() || moneyline.abs() < 100.0 {
        return None;
    }
    if moneyline < 0.0 {
        let abs_ml = -moneyline;
        Some(abs_ml / (abs_ml + 100.0))
    } else {
        Some(100.0 / (moneyline + 100.0))
    }
}

/// Removes sportsbook overround (vig) proportionally from away/home American moneylines.
pub fn devig_two_way_moneylines(away_ml: f64, home_ml: f64) -> Option<(f64, f64)> {
    let p_away_raw = american_moneyline_to_raw_prob(away_ml)?;
    let p_home_raw = american_moneyline_to_raw_prob(home_ml)?;
    let sum = p_away_raw + p_home_raw;
    if sum <= 0.5 || sum >= 1.35 {
        return None;
    }
    Some((p_away_raw / sum, p_home_raw / sum))
}

fn validate_allowed_https_url(raw_url: &str) -> Result<Url> {
    let parsed = Url::parse(raw_url).with_context(|| format!("Invalid URL: {raw_url}"))?;
    if parsed.scheme() != "https" {
        bail!("Refusing non-HTTPS market data URL: {raw_url}");
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("URL missing host: {raw_url}"))?;
    if !ALLOWED_PUBLIC_HOSTS.contains(&host) {
        bail!("Refusing non-allowlisted market data host '{host}'");
    }
    Ok(parsed)
}

/// Maps NBA team names/nicknames (`Lakers`, `Los Angeles Lakers`, `Hornets`, `Kings`, `76ers`, etc.)
/// to canonical 3-letter codes using exact alias and word-boundary matching.
pub fn nba_team_code_from_label(label: &str) -> Option<&'static str> {
    let normalized = label
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                ' '
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if normalized.is_empty() {
        return None;
    }

    struct TeamAliasRow {
        code: &'static str,
        exact_only: &'static [&'static str],
        word_suffixes: &'static [&'static str],
    }

    let table: &[TeamAliasRow] = &[
        TeamAliasRow {
            code: "ATL",
            exact_only: &["atl", "atlanta"],
            word_suffixes: &["hawks"],
        },
        TeamAliasRow {
            code: "BOS",
            exact_only: &["bos", "boston"],
            word_suffixes: &["celtics"],
        },
        TeamAliasRow {
            code: "BKN",
            exact_only: &["bkn", "brk", "brooklyn"],
            word_suffixes: &["nets"],
        },
        TeamAliasRow {
            code: "CHA",
            exact_only: &["cha", "charlotte"],
            word_suffixes: &["hornets"],
        },
        TeamAliasRow {
            code: "CHI",
            exact_only: &["chi", "chicago"],
            word_suffixes: &["bulls"],
        },
        TeamAliasRow {
            code: "CLE",
            exact_only: &["cle", "cleveland"],
            word_suffixes: &["cavaliers", "cavs"],
        },
        TeamAliasRow {
            code: "DAL",
            exact_only: &["dal", "dallas"],
            word_suffixes: &["mavericks", "mavs"],
        },
        TeamAliasRow {
            code: "DEN",
            exact_only: &["den", "denver"],
            word_suffixes: &["nuggets"],
        },
        TeamAliasRow {
            code: "DET",
            exact_only: &["det", "detroit"],
            word_suffixes: &["pistons"],
        },
        TeamAliasRow {
            code: "GSW",
            exact_only: &["gsw", "gs", "golden state"],
            word_suffixes: &["warriors"],
        },
        TeamAliasRow {
            code: "HOU",
            exact_only: &["hou", "houston"],
            word_suffixes: &["rockets"],
        },
        TeamAliasRow {
            code: "IND",
            exact_only: &["ind", "indiana"],
            word_suffixes: &["pacers"],
        },
        TeamAliasRow {
            code: "LAC",
            exact_only: &["lac", "la clippers", "los angeles clippers"],
            word_suffixes: &["clippers"],
        },
        TeamAliasRow {
            code: "LAL",
            exact_only: &["lal", "la lakers", "los angeles lakers"],
            word_suffixes: &["lakers"],
        },
        TeamAliasRow {
            code: "MEM",
            exact_only: &["mem", "memphis"],
            word_suffixes: &["grizzlies"],
        },
        TeamAliasRow {
            code: "MIA",
            exact_only: &["mia", "miami"],
            word_suffixes: &["heat"],
        },
        TeamAliasRow {
            code: "MIL",
            exact_only: &["mil", "milwaukee"],
            word_suffixes: &["bucks"],
        },
        TeamAliasRow {
            code: "MIN",
            exact_only: &["min", "minnesota"],
            word_suffixes: &["timberwolves", "wolves"],
        },
        TeamAliasRow {
            code: "NOP",
            exact_only: &["nop", "no", "new orleans"],
            word_suffixes: &["pelicans"],
        },
        TeamAliasRow {
            code: "NYK",
            exact_only: &["nyk", "ny", "new york"],
            word_suffixes: &["knicks"],
        },
        TeamAliasRow {
            code: "OKC",
            exact_only: &["okc", "oklahoma city"],
            word_suffixes: &["thunder"],
        },
        TeamAliasRow {
            code: "ORL",
            exact_only: &["orl", "orlando"],
            word_suffixes: &["magic"],
        },
        TeamAliasRow {
            code: "PHI",
            exact_only: &["phi", "philadelphia"],
            word_suffixes: &["76ers", "sixers"],
        },
        TeamAliasRow {
            code: "PHX",
            exact_only: &["phx", "phoenix"],
            word_suffixes: &["suns"],
        },
        TeamAliasRow {
            code: "POR",
            exact_only: &["por", "portland"],
            word_suffixes: &["trail blazers", "blazers"],
        },
        TeamAliasRow {
            code: "SAC",
            exact_only: &["sac", "sacramento"],
            word_suffixes: &["kings"],
        },
        TeamAliasRow {
            code: "SAS",
            exact_only: &["sas", "sa", "san antonio"],
            word_suffixes: &["spurs"],
        },
        TeamAliasRow {
            code: "TOR",
            exact_only: &["tor", "toronto"],
            word_suffixes: &["raptors"],
        },
        TeamAliasRow {
            code: "UTA",
            exact_only: &["uta", "utah"],
            word_suffixes: &["jazz"],
        },
        TeamAliasRow {
            code: "WAS",
            exact_only: &["was", "wsh", "washington"],
            word_suffixes: &["wizards"],
        },
    ];

    for row in table {
        if row.exact_only.contains(&normalized.as_str()) {
            return Some(row.code);
        }
        if row.word_suffixes.iter().any(|suffix| {
            normalized == *suffix
                || (normalized.len() > suffix.len()
                    && normalized.ends_with(suffix)
                    && normalized.as_bytes()[normalized.len() - suffix.len() - 1] == b' ')
        }) {
            return Some(row.code);
        }
    }
    None
}

/// Read-only HTTPS client with host allowlist, disabled redirects, and per-cycle/per-date
/// strict-PIT NBA Q4 & Play-by-Play subgraph cache.
#[derive(Clone)]
pub struct NbaMarketDataClient {
    http: Client,
    latest_subgraphs: std::sync::Arc<
        tokio::sync::Mutex<HashMap<(String, String), super::inplay_ontology::InPlayPlayerSubgraph>>,
    >,
    pit_priors_by_date: std::sync::Arc<
        tokio::sync::Mutex<
            HashMap<String, HashMap<String, super::inplay_ontology::TeamPitQ4Prior>>,
        >,
    >,
}

impl NbaMarketDataClient {
    pub fn new() -> Result<Self> {
        let http = Client::builder()
            .redirect(redirect::Policy::none())
            .timeout(Duration::from_secs(15))
            .user_agent("monday-hft-collector/0.2.0 (readonly-nba-shadow)")
            .build()
            .context("failed to build rustls HTTP client")?;
        Ok(Self {
            http,
            latest_subgraphs: std::sync::Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            pit_priors_by_date: std::sync::Arc::new(tokio::sync::Mutex::new(HashMap::new())),
        })
    }

    /// Returns the Q1-Q3 Play-by-Play player subgraphs captured during the most recent
    /// `fetch_espn_nba_context` call plus strictly prior-day (`< date_iso`) Team PIT Q4 priors
    /// (cached per calendar date ONLY when all 21 prior-day scoreboards succeed and validate;
    /// returns `None` without caching on any partial historical fetch failure so `END_Q3` stays frozen).
    pub async fn resolve_inplay_ontology_context(
        &self,
        date_iso: &str,
    ) -> (
        HashMap<(String, String), super::inplay_ontology::InPlayPlayerSubgraph>,
        Option<HashMap<String, super::inplay_ontology::TeamPitQ4Prior>>,
    ) {
        let subgraphs = self.latest_subgraphs.lock().await.clone();
        if let Some(cached) = self.pit_priors_by_date.lock().await.get(date_iso).cloned() {
            return (subgraphs, Some(cached));
        }
        let verified_priors = match chrono::NaiveDate::parse_from_str(date_iso, "%Y-%m-%d") {
            Ok(target) => {
                let prior_days: Vec<String> = (1..=21)
                    .filter_map(|d| target.checked_sub_days(chrono::Days::new(d)))
                    .map(|dt| dt.format("%Y-%m-%d").to_string())
                    .collect();
                if prior_days.len() != 21 {
                    None
                } else {
                    let results: Vec<Option<(String, Value)>> = stream::iter(prior_days)
                        .map(|d_iso| async move {
                            let compact = d_iso.replace('-', "");
                            let url = format!(
                                "https://site.api.espn.com/apis/site/v2/sports/basketball/nba/scoreboard?dates={compact}"
                            );
                            match self.get_json(&url).await {
                                Ok(v) if v.get("events").and_then(Value::as_array).is_some() => {
                                    Some((d_iso, v))
                                }
                                _ => None,
                            }
                        })
                        .buffer_unordered(6)
                        .collect()
                        .await;
                    if results.len() == 21 && results.iter().all(Option::is_some) {
                        let fetched: Vec<(String, Value)> = results.into_iter().flatten().collect();
                        if super::inplay_ontology::all_prior_regular_season_games_finalized(
                            date_iso, &fetched,
                        ) {
                            Some(
                                super::inplay_ontology::compute_pit_q4_priors_from_scoreboards(
                                    date_iso, &fetched,
                                ),
                            )
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                }
            }
            Err(_) => None,
        };
        if let Some(ref priors) = verified_priors {
            let mut guard = self.pit_priors_by_date.lock().await;
            if guard.len() > 8 {
                guard.clear();
            }
            guard.insert(date_iso.to_owned(), priors.clone());
        }
        (subgraphs, verified_priors)
    }

    async fn get_json(&self, raw_url: &str) -> Result<Value> {
        let url = validate_allowed_https_url(raw_url)?;
        let resp = self
            .http
            .get(url)
            .send()
            .await
            .with_context(|| format!("GET failed: {raw_url}"))?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            bail!(
                "GET {raw_url} returned HTTP {status}: {}",
                body.chars().take(240).collect::<String>()
            );
        }
        resp.json::<Value>()
            .await
            .with_context(|| format!("Invalid JSON from {raw_url}"))
    }

    async fn post_json(&self, raw_url: &str, payload: &Value) -> Result<Value> {
        let url = validate_allowed_https_url(raw_url)?;
        let resp = self
            .http
            .post(url)
            .json(payload)
            .send()
            .await
            .with_context(|| format!("POST failed: {raw_url}"))?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            bail!(
                "POST {raw_url} returned HTTP {status}: {}",
                body.chars().take(240).collect::<String>()
            );
        }
        resp.json::<Value>()
            .await
            .with_context(|| format!("Invalid JSON from POST {raw_url}"))
    }

    /// Fetches all three public NBA venues concurrently (`Polymarket`, `Kalshi`, `ESPN`).
    pub async fn fetch_all_for_date(
        &self,
        date_iso: &str,
    ) -> Result<(
        Vec<PolymarketNbaGame>,
        HashMap<(String, String), KalshiNbaGame>,
        EspnNbaContext,
    )> {
        let (poly_games, kalshi_games, espn_ctx) = tokio::try_join!(
            self.fetch_polymarket_nba_games(date_iso),
            self.fetch_kalshi_nba_games(date_iso),
            self.fetch_espn_nba_context(date_iso),
        )?;
        Ok((poly_games, kalshi_games, espn_ctx))
    }

    pub async fn fetch_polymarket_nba_games(
        &self,
        date_iso: &str,
    ) -> Result<Vec<PolymarketNbaGame>> {
        struct DiscoveredPolyEvent {
            away_team: String,
            home_team: String,
            slug: String,
            title: String,
            extracted: ExtractedPolymarketMoneyline,
        }

        let suffix = format!("-{date_iso}");
        let mut discovered = Vec::new();
        let max_pages = 20usize;
        for page in 0..max_pages {
            let offset = page * 50;
            let url = format!(
                "https://gamma-api.polymarket.com/events?tag_slug=nba&closed=false&limit=50&offset={offset}"
            );
            let val = self.get_json(&url).await?;
            let Some(arr) = val.as_array() else {
                break;
            };
            if arr.is_empty() {
                break;
            }
            for ev in arr {
                let Some(slug) = ev.get("slug").and_then(Value::as_str) else {
                    continue;
                };
                if !slug.starts_with("nba-") || !slug.ends_with(&suffix) {
                    continue;
                }
                let core = &slug[4..slug.len() - suffix.len()];
                let parts: Vec<&str> = core.split('-').collect();
                if parts.len() != 2 {
                    continue;
                }
                let away_team = normalize_espn_team_abbr(parts[0]);
                let home_team = normalize_espn_team_abbr(parts[1]);
                if let Some(extracted) =
                    extract_polymarket_moneyline_tokens(ev, slug, &away_team, &home_team)
                {
                    let title = ev
                        .get("title")
                        .and_then(Value::as_str)
                        .unwrap_or(slug)
                        .to_owned();
                    discovered.push(DiscoveredPolyEvent {
                        away_team,
                        home_team,
                        slug: slug.to_owned(),
                        title,
                        extracted,
                    });
                }
            }
            if arr.len() < 50 {
                break;
            }
            if page + 1 == max_pages {
                bail!(
                    "Polymarket NBA open event pagination exceeded {max_pages} pages (1000 events)"
                );
            }
        }

        if discovered.is_empty() {
            return Ok(Vec::new());
        }

        let mut token_ids = Vec::with_capacity(discovered.len() * 2);
        for item in &discovered {
            token_ids.push(json!({ "token_id": item.extracted.away_token_id }));
            token_ids.push(json!({ "token_id": item.extracted.home_token_id }));
        }

        let mut books_by_token: HashMap<String, OutcomeOrderBook> = HashMap::new();
        for chunk in token_ids.chunks(40) {
            let payload = Value::Array(chunk.to_vec());
            let resp = self
                .post_json("https://clob.polymarket.com/books", &payload)
                .await?;
            if let Some(book_arr) = resp.as_array() {
                for b in book_arr {
                    if let Some(parsed) = parse_polymarket_book(b) {
                        books_by_token.insert(parsed.token_id.clone(), parsed);
                    }
                }
            }
        }

        let mut out = Vec::with_capacity(discovered.len());
        for item in discovered {
            let away_token_id = item.extracted.away_token_id;
            let home_token_id = item.extracted.home_token_id;
            let away_book =
                books_by_token
                    .remove(&away_token_id)
                    .unwrap_or_else(|| OutcomeOrderBook {
                        token_id: away_token_id.clone(),
                        bids: Vec::new(),
                        asks: Vec::new(),
                    });
            let home_book =
                books_by_token
                    .remove(&home_token_id)
                    .unwrap_or_else(|| OutcomeOrderBook {
                        token_id: home_token_id.clone(),
                        bids: Vec::new(),
                        asks: Vec::new(),
                    });
            out.push(PolymarketNbaGame {
                date_iso: date_iso.to_owned(),
                away_team: item.away_team,
                home_team: item.home_team,
                slug: item.slug,
                title: item.title,
                description: item.extracted.description,
                volume_24h_usd: item.extracted.volume_24h_usd,
                start_time_utc_ms: item.extracted.start_time_utc_ms,
                poly_venue_settled: item.extracted.poly_venue_settled,
                poly_accepting_orders: item.extracted.poly_accepting_orders,
                away_token_id,
                home_token_id,
                away_book,
                home_book,
            });
        }
        out.sort_by(|a, b| a.slug.cmp(&b.slug));
        Ok(out)
    }

    pub async fn fetch_kalshi_nba_games(
        &self,
        date_iso: &str,
    ) -> Result<HashMap<(String, String), KalshiNbaGame>> {
        let dummy_prefix = build_kalshi_nba_event_ticker(date_iso, "", "")?;
        let url = "https://api.elections.kalshi.com/trade-api/v2/events?series_ticker=KXNBAGAME&status=open&with_nested_markets=true&limit=100";
        let val = self.get_json(url).await?;
        let Some(events) = val.get("events").and_then(Value::as_array) else {
            return Ok(HashMap::new());
        };

        struct PendingKalshiMarket {
            pair: (String, String),
            event_ticker: String,
            team: String,
            market_ticker: String,
            fallback_mid: Option<f64>,
            rules_text: Option<String>,
        }

        let mut pending = Vec::new();
        for ev in events {
            let Some(ev_ticker) = ev.get("event_ticker").and_then(Value::as_str) else {
                continue;
            };
            if !ev_ticker.starts_with(&dummy_prefix) {
                continue;
            }
            let teams_tail = &ev_ticker[dummy_prefix.len()..];
            if teams_tail.len() != 6 {
                continue;
            }
            let away_team = normalize_espn_team_abbr(&teams_tail[0..3]);
            let home_team = normalize_espn_team_abbr(&teams_tail[3..6]);
            let Some(mkts) = ev.get("markets").and_then(Value::as_array) else {
                continue;
            };
            for m in mkts {
                let Some(mkt_ticker) = m.get("ticker").and_then(Value::as_str) else {
                    continue;
                };
                let Some(team_suffix) = mkt_ticker.rsplit('-').next() else {
                    continue;
                };
                let team = normalize_espn_team_abbr(team_suffix);
                if team != away_team && team != home_team {
                    continue;
                }
                let fallback_mid = parse_kalshi_nested_mid(m);
                let rules_text = extract_kalshi_market_rules_text(m);
                pending.push(PendingKalshiMarket {
                    pair: (away_team.clone(), home_team.clone()),
                    event_ticker: ev_ticker.to_owned(),
                    team,
                    market_ticker: mkt_ticker.to_owned(),
                    fallback_mid,
                    rules_text,
                });
            }
        }

        let mut fetched: Vec<(PendingKalshiMarket, Option<f64>)> = stream::iter(pending)
            .map(|item| async move {
                let ob_url = format!(
                    "https://api.elections.kalshi.com/trade-api/v2/markets/{}/orderbook",
                    item.market_ticker
                );
                let mid = match self.get_json(&ob_url).await {
                    Ok(ob_json) => parse_kalshi_orderbook_mid(&ob_json).or(item.fallback_mid),
                    Err(_) => item.fallback_mid,
                };
                (item, mid)
            })
            .buffer_unordered(8)
            .collect()
            .await;
        fetched.sort_by(|a, b| a.0.market_ticker.cmp(&b.0.market_ticker));

        let mut map: HashMap<(String, String), KalshiNbaGame> = HashMap::new();
        for (item, mid) in fetched {
            let entry = map
                .entry(item.pair.clone())
                .or_insert_with(|| KalshiNbaGame {
                    event_ticker: item.event_ticker.clone(),
                    away_team: item.pair.0.clone(),
                    home_team: item.pair.1.clone(),
                    away_mid: None,
                    home_mid: None,
                    away_rules_text: None,
                    home_rules_text: None,
                });
            if item.team == entry.away_team {
                entry.away_mid = mid;
                entry.away_rules_text = item.rules_text;
            } else if item.team == entry.home_team {
                entry.home_mid = mid;
                entry.home_rules_text = item.rules_text;
            }
        }
        Ok(map)
    }

    /// Fast single-GET Kalshi `KXNBAGAME` public ticker snapshot across all open NBA matchups.
    /// Returns `(date_iso, away_team, home_team) -> (event_ticker, away_mid, home_mid)` without
    /// per-market orderbook fan-out, safe for polite 2-second pre-game shock polling.
    pub async fn fetch_kalshi_nba_fast_quotes(&self) -> Result<KalshiFastQuoteMap> {
        let url = "https://api.elections.kalshi.com/trade-api/v2/events?series_ticker=KXNBAGAME&status=open&with_nested_markets=true&limit=100";
        let val = self.get_json(url).await?;
        Ok(parse_kalshi_fast_events_quotes(&val))
    }

    pub async fn fetch_espn_nba_context(&self, date_iso: &str) -> Result<EspnNbaContext> {
        let compact = date_iso.replace('-', "");
        let sb_url = format!(
            "https://site.api.espn.com/apis/site/v2/sports/basketball/nba/scoreboard?dates={compact}"
        );
        let inj_url = "https://site.api.espn.com/apis/site/v2/sports/basketball/nba/injuries";
        let (sb_val, inj_res) = tokio::join!(self.get_json(&sb_url), self.get_json(inj_url));
        let sb_val = sb_val?;

        let mut raw_events = Vec::new();
        if let Some(events) = sb_val.get("events").and_then(Value::as_array) {
            for ev in events {
                let ev_id = ev.get("id").and_then(Value::as_str).map(str::to_owned);
                if let Some(anchor) = parse_espn_scoreboard_event(ev) {
                    raw_events.push((ev_id, anchor));
                }
            }
        }

        type EnrichedEspnEvent = (
            EspnGameAnchor,
            Option<HashMap<String, u32>>,
            Option<super::inplay_ontology::InPlayPlayerSubgraph>,
        );

        let enriched: Vec<EnrichedEspnEvent> = stream::iter(raw_events)
            .map(|(ev_id_opt, mut anchor)| async move {
                let mut summary_injuries = None;
                let mut player_subgraph = None;
                if let Some(ev_id) = ev_id_opt.as_deref().filter(|id| !id.is_empty()) {
                    let sum_url = format!(
                        "https://site.api.espn.com/apis/site/v2/sports/basketball/nba/summary?event={ev_id}"
                    );
                    if let Ok(sum_val) = self.get_json(&sum_url).await {
                        enrich_espn_anchor_from_summary(&mut anchor, &sum_val);
                        summary_injuries = parse_espn_injuries_payload(&sum_val);
                        if anchor.state.eq_ignore_ascii_case("in") {
                            player_subgraph =
                                super::inplay_ontology::extract_inplay_player_subgraph(
                                    &sum_val,
                                    &anchor.away_team,
                                    &anchor.home_team,
                                );
                        }
                    }
                }
                (anchor, summary_injuries, player_subgraph)
            })
            .buffer_unordered(8)
            .collect()
            .await;

        let (mut out_counts_by_team, injuries_feed_healthy) = match inj_res {
            Ok(ref inj_val) => match parse_espn_injuries_payload(inj_val) {
                Some(counts) => (counts, true),
                None => (HashMap::new(), false),
            },
            Err(_) => (HashMap::new(), false),
        };

        let mut games_by_pair = HashMap::with_capacity(enriched.len());
        let mut subgraphs_by_pair = HashMap::new();
        for (anchor, summary_injuries, player_subgraph) in enriched {
            if injuries_feed_healthy {
                if let Some(per_game_counts) = summary_injuries {
                    for (team_code, out_cnt) in per_game_counts {
                        out_counts_by_team.entry(team_code).or_insert(out_cnt);
                    }
                }
            }
            let pair = (anchor.away_team.clone(), anchor.home_team.clone());
            if let Some(sub) = player_subgraph {
                subgraphs_by_pair.insert(pair.clone(), sub);
            }
            games_by_pair.insert(pair, anchor);
        }
        *self.latest_subgraphs.lock().await = subgraphs_by_pair;

        Ok(EspnNbaContext {
            games_by_pair,
            out_counts_by_team,
            injuries_feed_healthy,
        })
    }
}

/// Parses an ESPN NBA `/injuries` or `summary` payload fail-closed.
/// Returns `None` when the top-level `"injuries"` array is missing or empty, or when any
/// team block lacks a recognizable NBA team identity, lacks an explicit `"injuries"` array,
/// duplicates a team, or contains an injury entry without an explicit string `"status"`.
pub fn parse_espn_injuries_payload(inj_val: &Value) -> Option<HashMap<String, u32>> {
    let teams = inj_val.get("injuries")?.as_array()?;
    if teams.is_empty() {
        return None;
    }
    let mut out_counts_by_team = HashMap::with_capacity(teams.len());
    for t in teams {
        let code = t
            .pointer("/team/abbreviation")
            .and_then(Value::as_str)
            .map(normalize_espn_team_abbr)
            .or_else(|| {
                t.get("displayName")
                    .and_then(Value::as_str)
                    .and_then(nba_team_code_from_label)
                    .map(str::to_owned)
            })?;
        let list = t.get("injuries")?.as_array()?;
        let mut out_cnt = 0u32;
        for row in list {
            let status = row.get("status")?.as_str()?.trim();
            if status.is_empty() {
                return None;
            }
            if status.eq_ignore_ascii_case("out") {
                out_cnt += 1;
            }
        }
        if out_counts_by_team.insert(code, out_cnt).is_some() {
            return None;
        }
    }
    Some(out_counts_by_team)
}

fn parse_json_string_array(val: Option<&Value>) -> Vec<String> {
    let Some(v) = val else {
        return Vec::new();
    };
    if let Some(arr) = v.as_array() {
        return arr
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
    }
    if let Some(s) = v.as_str() {
        if let Ok(parsed) = serde_json::from_str::<Vec<String>>(s) {
            return parsed;
        }
    }
    Vec::new()
}

fn parse_f64_flexible(val: Option<&Value>) -> Option<f64> {
    let v = val?;
    v.as_f64()
        .or_else(|| v.as_str().and_then(|s| s.parse::<f64>().ok()))
        .filter(|x| x.is_finite())
}

fn parse_iso_timestamp_ms(val: Option<&Value>) -> Option<i64> {
    let s = val?.as_str()?.trim();
    DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|dt| dt.timestamp_millis())
}

#[derive(Debug, Clone, PartialEq)]
pub struct ExtractedPolymarketMoneyline {
    pub away_token_id: String,
    pub home_token_id: String,
    pub description: String,
    pub volume_24h_usd: Option<f64>,
    pub start_time_utc_ms: Option<i64>,
    pub poly_venue_settled: bool,
    pub poly_accepting_orders: bool,
}

pub fn extract_polymarket_moneyline_tokens(
    ev: &Value,
    event_slug: &str,
    away_team: &str,
    home_team: &str,
) -> Option<ExtractedPolymarketMoneyline> {
    let markets = ev.get("markets")?.as_array()?;
    let target_mkt = markets
        .iter()
        .find(|m| m.get("slug").and_then(Value::as_str) == Some(event_slug))
        .or_else(|| {
            markets
                .iter()
                .find(|m| m.get("sportsMarketType").and_then(Value::as_str) == Some("moneyline"))
        })
        .or_else(|| {
            markets.iter().find(|m| {
                let q = m
                    .get("question")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                !q.contains("spread")
                    && !q.contains("o/u")
                    && !q.contains("total")
                    && !q.contains("points")
                    && parse_json_string_array(m.get("clobTokenIds")).len() == 2
            })
        })?;

    let token_ids = parse_json_string_array(target_mkt.get("clobTokenIds"));
    let outcomes = parse_json_string_array(target_mkt.get("outcomes"));
    if token_ids.len() != 2 || outcomes.len() != 2 {
        return None;
    }

    let c0 = nba_team_code_from_label(&outcomes[0]);
    let c1 = nba_team_code_from_label(&outcomes[1]);
    let (away_tok, home_tok) = if c0 == Some(away_team) && c1 == Some(home_team) {
        (token_ids[0].clone(), token_ids[1].clone())
    } else if c0 == Some(home_team) && c1 == Some(away_team) {
        (token_ids[1].clone(), token_ids[0].clone())
    } else {
        return None;
    };

    let desc = target_mkt
        .get("description")
        .and_then(Value::as_str)
        .or_else(|| ev.get("description").and_then(Value::as_str))
        .unwrap_or_default()
        .to_owned();
    // Never substitute lifetime cumulative `volume` when 24h `volume24hr` is absent.
    let vol_24h = parse_f64_flexible(target_mkt.get("volume24hr"))
        .or_else(|| {
            (markets.len() == 1)
                .then(|| parse_f64_flexible(ev.get("volume24hr")))
                .flatten()
        })
        .filter(|v| *v >= 0.0);
    let start_ms = parse_iso_timestamp_ms(target_mkt.get("gameStartTime"))
        .or_else(|| parse_iso_timestamp_ms(ev.get("startTime")))
        .or_else(|| parse_iso_timestamp_ms(ev.get("startDate")));
    let mkt_closed = target_mkt.get("closed").and_then(Value::as_bool) == Some(true)
        || ev.get("closed").and_then(Value::as_bool) == Some(true);
    let uma_resolved = target_mkt
        .get("umaResolutionStatus")
        .and_then(Value::as_str)
        .is_some_and(|s| s.eq_ignore_ascii_case("resolved"));
    let poly_venue_settled = mkt_closed && uma_resolved;
    let mkt_explicitly_open = target_mkt.get("closed").and_then(Value::as_bool) == Some(false)
        && ev.get("closed").and_then(Value::as_bool) != Some(true);
    let poly_accepting_orders = mkt_explicitly_open
        && target_mkt.get("acceptingOrders").and_then(Value::as_bool) == Some(true);

    Some(ExtractedPolymarketMoneyline {
        away_token_id: away_tok,
        home_token_id: home_tok,
        description: desc,
        volume_24h_usd: vol_24h,
        start_time_utc_ms: start_ms,
        poly_venue_settled,
        poly_accepting_orders,
    })
}

pub fn parse_polymarket_book(raw: &Value) -> Option<OutcomeOrderBook> {
    let token_id = raw
        .get("asset_id")
        .or_else(|| raw.get("token_id"))
        .and_then(Value::as_str)?
        .to_owned();
    let parse_side = |side_val: Option<&Value>| -> Vec<BookLevel> {
        let Some(arr) = side_val.and_then(Value::as_array) else {
            return Vec::new();
        };
        arr.iter()
            .filter_map(|row| {
                let price = parse_f64_flexible(row.get("price"))?;
                let size_shares = parse_f64_flexible(row.get("size"))?;
                Some(BookLevel { price, size_shares })
            })
            .collect()
    };
    let bids = parse_side(raw.get("bids"));
    let asks = parse_side(raw.get("asks"));
    Some(OutcomeOrderBook::from_unsorted_levels(token_id, bids, asks))
}

pub fn extract_kalshi_market_rules_text(mkt: &Value) -> Option<String> {
    let primary = mkt
        .get("rules_primary")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let secondary = mkt
        .get("rules_secondary")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match secondary {
        Some(sec) => Some(format!("{primary}\n{sec}")),
        None => Some(primary.to_owned()),
    }
}

fn parse_kalshi_nested_mid(mkt: &Value) -> Option<f64> {
    let bid = parse_f64_flexible(mkt.get("yes_bid_dollars"))
        .or_else(|| parse_f64_flexible(mkt.get("yes_bid")).map(|c| c / 100.0));
    let ask = parse_f64_flexible(mkt.get("yes_ask_dollars"))
        .or_else(|| parse_f64_flexible(mkt.get("yes_ask")).map(|c| c / 100.0));
    match (bid, ask) {
        (Some(b), Some(a)) if b > 0.0 && a < 1.0 && a >= b => Some(0.5 * (b + a)),
        _ => None,
    }
}

pub fn parse_kalshi_orderbook_mid(ob_json: &Value) -> Option<f64> {
    let fp = ob_json
        .get("orderbook_fp")
        .or_else(|| ob_json.get("orderbook"))?;
    let max_level_price = |arr_opt: Option<&Value>, scale: f64| -> Option<f64> {
        let arr = arr_opt?.as_array()?;
        arr.iter()
            .filter_map(|pair| {
                let row = pair.as_array()?;
                if row.len() < 2 {
                    return None;
                }
                let p = parse_f64_flexible(row.first())? * scale;
                let sz = parse_f64_flexible(row.get(1))?;
                if p > 0.0 && p < 1.0 && sz > 0.0 {
                    Some(p)
                } else {
                    None
                }
            })
            .max_by(|a, b| a.total_cmp(b))
    };

    let yes_bid = max_level_price(fp.get("yes_dollars"), 1.0)
        .or_else(|| max_level_price(fp.get("yes"), 0.01));
    let no_bid =
        max_level_price(fp.get("no_dollars"), 1.0).or_else(|| max_level_price(fp.get("no"), 0.01));
    let yes_ask = no_bid.map(|nb| 1.0 - nb);

    match (yes_bid, yes_ask) {
        (Some(b), Some(a)) if b > 0.0 && a < 1.0 && a >= b => Some(0.5 * (b + a)),
        _ => None,
    }
}

pub fn parse_espn_scoreboard_event(ev: &Value) -> Option<EspnGameAnchor> {
    let comp = ev.get("competitions")?.as_array()?.first()?;
    let competitors = comp.get("competitors")?.as_array()?;
    let mut away_team = None;
    let mut home_team = None;
    let mut away_score = None;
    let mut home_score = None;
    for c in competitors {
        let side = c.get("homeAway").and_then(Value::as_str)?;
        let abbr = c
            .pointer("/team/abbreviation")
            .and_then(Value::as_str)
            .map(normalize_espn_team_abbr)?;
        let parsed_score = c
            .get("score")
            .and_then(|v| {
                v.as_i64()
                    .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
            })
            .and_then(|n| i32::try_from(n).ok());
        if side == "away" {
            away_team = Some(abbr);
            away_score = parsed_score;
        } else if side == "home" {
            home_team = Some(abbr);
            home_score = parsed_score;
        }
    }
    let away_team = away_team?;
    let home_team = home_team?;
    // Never default a missing, null, or non-string state to `"pre"`: preserve empty/unknown state
    // so `classify_clock_window` fails closed into `ClockSafetyWindow::UnknownClock`.
    // Keep field-level fallback from event-level `/status/...` to `competitions[0]/status/...`
    // so an empty/null outer `status` never masks a valid competition-level status.
    let status_ptr = |subpath: &str| -> Option<&Value> {
        ev.pointer(subpath)
            .filter(|v| !v.is_null())
            .or_else(|| comp.pointer(subpath).filter(|v| !v.is_null()))
    };
    let state = status_ptr("/status/type/state")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_owned())
        .unwrap_or_default();
    let has_status_obj = [ev.get("status"), comp.get("status")]
        .into_iter()
        .flatten()
        .any(|v| v.as_object().is_some_and(|m| !m.is_empty()));
    let live_status = has_status_obj.then(|| {
        let period = status_ptr("/status/period")
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok());
        let clock_secs = parse_f64_flexible(status_ptr("/status/clock"));
        let display_clock = status_ptr("/status/displayClock")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let status_name = status_ptr("/status/type/name")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_owned())
            .unwrap_or_default();
        let status_detail = status_ptr("/status/type/shortDetail")
            .or_else(|| status_ptr("/status/type/detail"))
            .and_then(Value::as_str)
            .map(|s| s.trim().to_owned())
            .unwrap_or_default();
        EspnLiveGameStatus {
            period,
            clock_secs,
            display_clock,
            status_name,
            status_detail,
            away_score,
            home_score,
        }
    });
    let tipoff_utc_ms =
        parse_iso_timestamp_ms(comp.get("date")).or_else(|| parse_iso_timestamp_ms(ev.get("date")));

    let mut away_sportsbook_prob = None;
    let mut home_sportsbook_prob = None;
    if let Some(odds0) = comp
        .get("odds")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
    {
        let away_ml = parse_f64_flexible(odds0.pointer("/awayTeamOdds/moneyLine"));
        let home_ml = parse_f64_flexible(odds0.pointer("/homeTeamOdds/moneyLine"));
        if let (Some(aml), Some(hml)) = (away_ml, home_ml) {
            if let Some((pa, ph)) = devig_two_way_moneylines(aml, hml) {
                away_sportsbook_prob = Some(pa);
                home_sportsbook_prob = Some(ph);
            }
        }
    }

    let mut away_bpi_prob = None;
    let mut home_bpi_prob = None;
    if let Some(pred) = comp.get("predictor") {
        let p_home_pct = parse_f64_flexible(pred.pointer("/homeTeam/gameProjection"));
        let p_away_pct = parse_f64_flexible(pred.pointer("/awayTeam/gameProjection"));
        match (p_away_pct, p_home_pct) {
            (Some(pa), Some(ph)) if pa + ph > 0.0 => {
                let sum = pa + ph;
                away_bpi_prob = Some((pa / sum).clamp(0.01, 0.99));
                home_bpi_prob = Some((ph / sum).clamp(0.01, 0.99));
            }
            (None, Some(ph)) => {
                let ph_norm = (ph / 100.0).clamp(0.01, 0.99);
                home_bpi_prob = Some(ph_norm);
                away_bpi_prob = Some(1.0 - ph_norm);
            }
            (Some(pa), None) => {
                let pa_norm = (pa / 100.0).clamp(0.01, 0.99);
                away_bpi_prob = Some(pa_norm);
                home_bpi_prob = Some(1.0 - pa_norm);
            }
            _ => {}
        }
    }

    Some(EspnGameAnchor {
        away_team,
        home_team,
        state,
        tipoff_utc_ms,
        away_sportsbook_prob,
        home_sportsbook_prob,
        away_bpi_prob,
        home_bpi_prob,
        live_status,
    })
}

pub fn enrich_espn_anchor_from_summary(anchor: &mut EspnGameAnchor, summary_json: &Value) {
    // If summary PBP already contains period >= 4 plays while the slightly earlier scoreboard read
    // still showed END_Q3 intermission, advance `live_status` to Q4 active play fail-closed so both
    // `EventCheckpoint` and L2 tape phase immediately freeze/cancel dead-ball quotes.
    let summary_has_q4_plays = summary_json
        .get("plays")
        .and_then(Value::as_array)
        .is_some_and(|plays| {
            plays.iter().any(|p| {
                p.pointer("/period/number")
                    .and_then(Value::as_u64)
                    .is_some_and(|n| n >= 4)
            })
        });
    if summary_has_q4_plays {
        if let Some(ref mut ls) = anchor.live_status {
            if ls.period.unwrap_or(0) <= 3 {
                ls.period = Some(4);
                ls.clock_secs = Some(720.0);
                ls.display_clock = Some("12:00".to_owned());
                ls.status_name = "STATUS_IN_PROGRESS".to_owned();
                ls.status_detail = "In Progress (Q4 PBP)".to_owned();
            }
        }
    }

    if anchor.away_sportsbook_prob.is_none() || anchor.home_sportsbook_prob.is_none() {
        if let Some(picks) = summary_json.get("pickcenter").and_then(Value::as_array) {
            for pick in picks {
                let away_ml = parse_f64_flexible(pick.pointer("/awayTeamOdds/moneyLine"));
                let home_ml = parse_f64_flexible(pick.pointer("/homeTeamOdds/moneyLine"));
                if let (Some(aml), Some(hml)) = (away_ml, home_ml) {
                    if let Some((pa, ph)) = devig_two_way_moneylines(aml, hml) {
                        anchor.away_sportsbook_prob = Some(pa);
                        anchor.home_sportsbook_prob = Some(ph);
                        break;
                    }
                }
            }
        }
    }

    if anchor.away_bpi_prob.is_none() || anchor.home_bpi_prob.is_none() {
        if let Some(pred) = summary_json.get("predictor") {
            let p_home_pct = parse_f64_flexible(pred.pointer("/homeTeam/gameProjection"));
            let p_away_pct = parse_f64_flexible(pred.pointer("/awayTeam/gameProjection"));
            match (p_away_pct, p_home_pct) {
                (Some(pa), Some(ph)) if pa + ph > 0.0 => {
                    let sum = pa + ph;
                    anchor.away_bpi_prob = Some((pa / sum).clamp(0.01, 0.99));
                    anchor.home_bpi_prob = Some((ph / sum).clamp(0.01, 0.99));
                }
                (None, Some(ph)) => {
                    let ph_norm = (ph / 100.0).clamp(0.01, 0.99);
                    anchor.home_bpi_prob = Some(ph_norm);
                    anchor.away_bpi_prob = Some(1.0 - ph_norm);
                }
                (Some(pa), None) => {
                    let pa_norm = (pa / 100.0).clamp(0.01, 0.99);
                    anchor.away_bpi_prob = Some(pa_norm);
                    anchor.home_bpi_prob = Some(1.0 - pa_norm);
                }
                _ => {}
            }
        }
    }
}

fn kalshi_month_number(mmm: &str) -> Option<&'static str> {
    match mmm.to_ascii_uppercase().as_str() {
        "JAN" => Some("01"),
        "FEB" => Some("02"),
        "MAR" => Some("03"),
        "APR" => Some("04"),
        "MAY" => Some("05"),
        "JUN" => Some("06"),
        "JUL" => Some("07"),
        "AUG" => Some("08"),
        "SEP" => Some("09"),
        "OCT" => Some("10"),
        "NOV" => Some("11"),
        "DEC" => Some("12"),
        _ => None,
    }
}

/// Parses a Kalshi `KXNBAGAME-YYMMMDD<AWAY><HOME>` event ticker into `(YYYY-MM-DD, AWAY, HOME)`.
pub fn parse_kalshi_nba_event_ticker(event_ticker: &str) -> Option<(String, String, String)> {
    let tail = event_ticker.strip_prefix("KXNBAGAME-")?;
    if tail.len() != 13 {
        return None;
    }
    let yy = &tail[0..2];
    let mmm = &tail[2..5];
    let dd = &tail[5..7];
    if !yy.bytes().all(|b| b.is_ascii_digit()) || !dd.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mm = kalshi_month_number(mmm)?;
    let away = normalize_espn_team_abbr(&tail[7..10]);
    let home = normalize_espn_team_abbr(&tail[10..13]);
    Some((format!("20{yy}-{mm}-{dd}"), away, home))
}

/// Map of `(date_iso, away_team, home_team)` to `(kalshi_event_ticker, away_mid, home_mid)`.
pub type KalshiFastQuoteMap =
    HashMap<(String, String, String), (String, Option<f64>, Option<f64>)>;

/// Parses Kalshi `/events?series_ticker=KXNBAGAME&with_nested_markets=true` into
/// `(date_iso, away_team, home_team) -> (event_ticker, away_mid, home_mid)`.
pub fn parse_kalshi_fast_events_quotes(val: &Value) -> KalshiFastQuoteMap {
    let mut out = HashMap::new();
    let Some(events) = val.get("events").and_then(Value::as_array) else {
        return out;
    };
    for ev in events {
        let Some(ev_ticker) = ev.get("event_ticker").and_then(Value::as_str) else {
            continue;
        };
        let Some((date_iso, away_team, home_team)) = parse_kalshi_nba_event_ticker(ev_ticker)
        else {
            continue;
        };
        let Some(mkts) = ev.get("markets").and_then(Value::as_array) else {
            continue;
        };
        let mut away_mid = None;
        let mut home_mid = None;
        for m in mkts {
            let Some(mkt_ticker) = m.get("ticker").and_then(Value::as_str) else {
                continue;
            };
            let Some(suffix) = mkt_ticker.rsplit('-').next() else {
                continue;
            };
            let team = normalize_espn_team_abbr(suffix);
            let mid = parse_kalshi_nested_mid(m);
            if team == away_team {
                away_mid = mid;
            } else if team == home_team {
                home_mid = mid;
            }
        }
        if away_mid.is_some() || home_mid.is_some() {
            out.insert(
                (date_iso, away_team, home_team),
                (ev_ticker.to_owned(), away_mid, home_mid),
            );
        }
    }
    out
}
