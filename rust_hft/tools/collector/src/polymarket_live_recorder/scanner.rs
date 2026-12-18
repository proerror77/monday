//! Gamma keyset crypto-expiry market discovery and Polymarket CLOB WebSocket bridge.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration as StdDuration;

use adapter_polymarket_data::{
    MarketEvent, MarketSnapshot, MarketStream, PolymarketBook, PolymarketMarketStream, Symbol,
};
use chrono::{DateTime, Duration, Utc};
use futures::StreamExt;
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

use super::reference_prices::{
    market_symbol_to_chainlink_symbol, reference_price_at, ReferencePriceRegistry,
    ReferencePriceSource,
};
use super::types::{is_valid_u256_decimal, normalize_token_id, BookLevel, MarketUpdate};

const MARKETS_KEYSET_ENDPOINT: &str = "https://gamma-api.polymarket.com/markets/keyset";
const SCAN_INTERVAL_SECS: u64 = 30;
const DEFAULT_DISCOVERY_LOOKAHEAD_MINUTES: i64 = 20;
const CRYPTO_DISCOVERY_PAGE_LIMIT: usize = 100;
const CRYPTO_DISCOVERY_MAX_MARKETS: usize = 1_200;
const QUOTE_FEED_GRACE_SECS: i64 = 90;
const HTTP_TIMEOUT_SECS: u64 = 20;

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct GammaEvent {
    #[serde(rename = "startTime", default)]
    pub(crate) start_time: Option<DateTime<Utc>>,
    #[serde(rename = "startDate", default)]
    pub(crate) start_date: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct GammaMarket {
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) question: Option<String>,
    #[serde(rename = "endDate", default)]
    pub(crate) end_date: Option<DateTime<Utc>>,
    #[serde(rename = "startDate", default)]
    pub(crate) start_date: Option<DateTime<Utc>>,
    #[serde(rename = "eventStartTime", default)]
    pub(crate) event_start_time: Option<DateTime<Utc>>,
    #[serde(rename = "groupItemThreshold", default)]
    pub(crate) group_item_threshold: Option<String>,
    #[serde(default)]
    pub(crate) version: Option<String>,
    #[serde(default)]
    pub(crate) outcomes: Option<Value>,
    #[serde(rename = "clobTokenIds", default)]
    pub(crate) clob_token_ids: Option<Value>,
    #[serde(rename = "positionIds", default)]
    pub(crate) position_ids: Option<Value>,
    #[serde(default)]
    pub(crate) events: Option<Vec<GammaEvent>>,
}

#[derive(Debug, Deserialize)]
struct GammaMarketPage {
    markets: Vec<GammaMarket>,
    next_cursor: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct DiscoveredCryptoMarket {
    pub(crate) compatibility_event_id: String,
    pub(crate) symbol: String,
    pub(crate) up_token: String,
    pub(crate) down_token: String,
    pub(crate) end_time: DateTime<Utc>,
    pub(crate) market_window_secs: u64,
    pub(crate) price_to_beat: Option<Decimal>,
}

struct TrackedEvent {
    end_time: DateTime<Utc>,
}

fn decode_string_list(value: Option<&Value>) -> Option<Vec<String>> {
    match value? {
        Value::Array(items) => items
            .iter()
            .map(|item| item.as_str().map(str::to_owned))
            .collect(),
        Value::String(raw) => serde_json::from_str::<Vec<String>>(raw).ok(),
        _ => None,
    }
}

fn market_token_ids(market: &GammaMarket) -> Option<Vec<String>> {
    let raw = if market
        .version
        .as_deref()
        .is_some_and(|version| version.eq_ignore_ascii_case("v2"))
    {
        market.position_ids.as_ref()
    } else {
        market.clob_token_ids.as_ref()
    };
    decode_string_list(raw)
}

fn semantic_up_down_tokens(market: &GammaMarket, token_ids: &[String]) -> Option<(String, String)> {
    if token_ids.len() != 2 {
        return None;
    }
    let normalized = [
        normalize_token_id(&token_ids[0]),
        normalize_token_id(&token_ids[1]),
    ];
    if let Some(outcomes) = decode_string_list(market.outcomes.as_ref()) {
        if outcomes.len() == normalized.len() {
            let mut up_token = None;
            let mut down_token = None;
            for (outcome, token_id) in outcomes.iter().zip(normalized.iter()) {
                let outcome = outcome.to_ascii_lowercase();
                if outcome.contains("up") || outcome.contains("yes") {
                    up_token = Some(token_id.clone());
                } else if outcome.contains("down") || outcome.contains("no") {
                    down_token = Some(token_id.clone());
                }
            }
            if let (Some(up), Some(down)) = (up_token, down_token) {
                return Some((up, down));
            }
        }
    }
    Some((normalized[0].clone(), normalized[1].clone()))
}

fn crypto_market_start_time(
    market: &GammaMarket,
    event: Option<&GammaEvent>,
) -> Option<DateTime<Utc>> {
    market
        .event_start_time
        .or_else(|| event.and_then(|value| value.start_time))
        .or(market.start_date)
        .or_else(|| event.and_then(|value| value.start_date))
}

fn infer_market_window_secs(
    start_time: Option<DateTime<Utc>>,
    end_time: DateTime<Utc>,
    question: &str,
) -> Option<u64> {
    if let Some(start_time) = start_time {
        let window_secs = (end_time - start_time).num_seconds();
        if matches!(window_secs, 300 | 900) {
            return Some(window_secs as u64);
        }
        if window_secs > 0 {
            return None;
        }
    }
    let normalized = question.to_ascii_lowercase();
    if normalized.contains("15 minute")
        || normalized.contains("15 minutes")
        || normalized.contains("fifteen minute")
        || normalized.contains("fifteen minutes")
    {
        Some(900)
    } else if normalized.contains("5 minute")
        || normalized.contains("5 minutes")
        || normalized.contains("five minute")
        || normalized.contains("five minutes")
    {
        Some(300)
    } else {
        None
    }
}

fn usable_metadata_threshold(raw: Option<&str>) -> Option<Decimal> {
    raw.and_then(|value| value.parse::<Decimal>().ok())
        .filter(|threshold| *threshold > Decimal::ONE)
}

pub(crate) fn infer_crypto_strategy_symbol(question: &str) -> Option<&'static str> {
    let upper = question.to_ascii_uppercase();
    if upper.contains("BITCOIN") || upper.contains("BTC") {
        Some("BTCUSDT")
    } else if upper.contains("ETHEREUM") || upper.contains("ETH") {
        Some("ETHUSDT")
    } else if upper.contains("SOLANA") || upper.contains("SOL ") {
        Some("SOLUSDT")
    } else if upper.contains("XRP") {
        Some("XRPUSDT")
    } else if upper.contains("DOGECOIN") || upper.contains("DOGE") {
        Some("DOGEUSDT")
    } else if upper.contains("HYPE") {
        Some("HYPEUSDT")
    } else if upper.contains("BNB") || upper.contains("BINANCE COIN") {
        Some("BNBUSDT")
    } else {
        None
    }
}

pub(crate) async fn discover_crypto_markets(
    markets: &[GammaMarket],
    configured_symbols: &[String],
    reference_prices: &ReferencePriceRegistry,
    now: DateTime<Utc>,
) -> Vec<DiscoveredCryptoMarket> {
    let mut discovered = Vec::new();
    for market in markets {
        if let Some(item) =
            normalize_crypto_market(market, configured_symbols, reference_prices, now).await
        {
            discovered.push(item);
        }
    }
    discovered
}

async fn normalize_crypto_market(
    market: &GammaMarket,
    configured_symbols: &[String],
    reference_prices: &ReferencePriceRegistry,
    now: DateTime<Utc>,
) -> Option<DiscoveredCryptoMarket> {
    let question = market.question.as_deref().unwrap_or("");
    let event = market.events.as_ref().and_then(|events| events.first());
    let market_start_time = crypto_market_start_time(market, event);
    if market_start_time.is_some_and(|start_time| start_time > now) {
        return None;
    }

    let strategy_symbol = infer_crypto_strategy_symbol(question)?;
    if !configured_symbols
        .iter()
        .any(|configured| configured.eq_ignore_ascii_case(strategy_symbol))
    {
        return None;
    }

    let token_ids = market_token_ids(market)?;
    if token_ids.len() != 2 {
        return None;
    }

    let end_time = market.end_date?;
    if end_time <= now {
        return None;
    }
    let market_window_secs = infer_market_window_secs(market_start_time, end_time, question)?;
    if !matches!(market_window_secs, 300 | 900) {
        return None;
    }
    let (up_token, down_token) = semantic_up_down_tokens(market, &token_ids)?;
    let reference_symbol = market_symbol_to_chainlink_symbol(strategy_symbol);

    let price_to_beat = match market_start_time {
        Some(start_time) => reference_price_at(
            reference_prices,
            ReferencePriceSource::Chainlink,
            &reference_symbol,
            start_time,
        )
        .await
        .map(|snapshot| snapshot.value),
        None => None,
    }
    .or_else(|| usable_metadata_threshold(market.group_item_threshold.as_deref()));

    price_to_beat?;

    Some(DiscoveredCryptoMarket {
        compatibility_event_id: market.id.clone(),
        symbol: strategy_symbol.to_owned(),
        up_token,
        down_token,
        end_time,
        market_window_secs,
        price_to_beat,
    })
}

async fn fetch_gamma_markets(
    http: &reqwest::Client,
    now: DateTime<Utc>,
    lookahead_minutes: i64,
    max_items: usize,
) -> Result<Vec<GammaMarket>, reqwest::Error> {
    let page_limit = CRYPTO_DISCOVERY_PAGE_LIMIT.min(max_items.max(1));
    let end_date_min = (now - Duration::minutes(1)).to_rfc3339();
    let end_date_max = (now + Duration::minutes(lookahead_minutes)).to_rfc3339();
    let limit_str = page_limit.to_string();
    let mut cursor: Option<String> = None;
    let mut markets = Vec::with_capacity(max_items);

    while markets.len() < max_items {
        let mut call = http.get(MARKETS_KEYSET_ENDPOINT).query(&[
            ("end_date_min", end_date_min.as_str()),
            ("end_date_max", end_date_max.as_str()),
            ("closed", "false"),
            ("limit", limit_str.as_str()),
        ]);
        if let Some(after_cursor) = cursor.as_deref() {
            call = call.query(&[("after_cursor", after_cursor)]);
        }
        let page: GammaMarketPage = call.send().await?.error_for_status()?.json().await?;
        let page_len = page.markets.len();
        markets.extend(page.markets.into_iter().take(max_items - markets.len()));
        cursor = page.next_cursor.filter(|next| !next.is_empty());
        if page_len < page_limit || cursor.is_none() {
            break;
        }
    }

    Ok(markets)
}

fn pm_tradeable_price(price: Decimal) -> bool {
    price > Decimal::new(2, 2) && price < Decimal::new(98, 2)
}

pub(crate) fn market_update_from_canonical_snapshot(
    snapshot: &MarketSnapshot,
) -> Result<MarketUpdate, String> {
    let bid_levels = snapshot
        .bids
        .iter()
        .map(|level| BookLevel {
            price: level.price.0,
            size: level.quantity.0,
        })
        .collect::<Vec<_>>();
    let ask_levels = snapshot
        .asks
        .iter()
        .map(|level| BookLevel {
            price: level.price.0,
            size: level.quantity.0,
        })
        .collect::<Vec<_>>();
    let bid = bid_levels
        .iter()
        .find(|level| pm_tradeable_price(level.price))
        .map(|level| level.price);
    let ask = ask_levels
        .iter()
        .find(|level| pm_tradeable_price(level.price))
        .map(|level| level.price);
    let bid_size = bid_levels
        .iter()
        .find(|level| Some(level.price) == bid)
        .map(|level| level.size);
    let ask_size = ask_levels
        .iter()
        .find(|level| Some(level.price) == ask)
        .map(|level| level.size);
    let timestamp = i64::try_from(snapshot.timestamp)
        .ok()
        .and_then(DateTime::from_timestamp_micros)
        .ok_or_else(|| "Polymarket canonical timestamp is out of range".to_owned())?;

    Ok(MarketUpdate::Quote {
        token_id: Arc::from(snapshot.symbol.as_str()),
        bid,
        ask,
        bid_size,
        ask_size,
        bid_levels,
        ask_levels,
        ts: timestamp,
    })
}

fn canonical_quote_event(
    event: &MarketEvent,
    books_by_token: &mut HashMap<String, PolymarketBook>,
) -> Result<Option<MarketUpdate>, String> {
    let token_id = match event {
        MarketEvent::Snapshot(snapshot) => snapshot.symbol.as_str().to_owned(),
        MarketEvent::Update(update) => update.symbol.as_str().to_owned(),
        MarketEvent::Disconnect { symbol, .. } => {
            if let Some(symbol) = symbol {
                books_by_token.remove(symbol.as_str());
            } else {
                books_by_token.clear();
            }
            return Ok(None);
        }
        _ => return Ok(None),
    };
    let book = books_by_token.entry(token_id).or_default();
    let snapshot = book.apply(event).map_err(|error| error.to_string())?;
    snapshot
        .as_ref()
        .map(market_update_from_canonical_snapshot)
        .transpose()
}

#[expect(
    clippy::disallowed_methods,
    reason = "live Polymarket scanner stamps quote collection failure with wall clock"
)]
fn send_quote_collection_failure_and_empty(
    tx: &broadcast::Sender<MarketUpdate>,
    token_ids: &[String],
    request_started_at: DateTime<Utc>,
    error_kind: &str,
) -> bool {
    for token in token_ids {
        let token_id: Arc<str> = Arc::from(token.as_str());
        let now = Utc::now();
        if tx
            .send(MarketUpdate::QuoteCollectionFailure {
                token_id: Arc::clone(&token_id),
                request_started_at,
                http_status: None,
                error_kind: Arc::from(error_kind),
                ts: now,
            })
            .is_err()
            || tx
                .send(MarketUpdate::Quote {
                    token_id,
                    bid: None,
                    ask: None,
                    bid_size: None,
                    ask_size: None,
                    bid_levels: Vec::new(),
                    ask_levels: Vec::new(),
                    ts: now,
                })
                .is_err()
        {
            return false;
        }
    }
    true
}

fn publish_failure_once(
    tx: &broadcast::Sender<MarketUpdate>,
    token_ids: &[String],
    request_started_at: DateTime<Utc>,
    error_kind: &str,
    failed_closed: &mut bool,
) -> bool {
    if *failed_closed {
        return true;
    }
    if !send_quote_collection_failure_and_empty(tx, token_ids, request_started_at, error_kind) {
        return false;
    }
    *failed_closed = true;
    true
}

fn connection_started_at(event: &MarketEvent) -> Option<DateTime<Utc>> {
    let MarketEvent::Disconnect {
        connection_started_at: Some(timestamp),
        ..
    } = event
    else {
        return None;
    };
    i64::try_from(*timestamp)
        .ok()
        .and_then(DateTime::from_timestamp_micros)
}

#[expect(
    clippy::disallowed_methods,
    reason = "live Polymarket market stream checks wall-clock deadlines and subscription start"
)]
fn spawn_polymarket_market_stream_until(
    tx: Arc<broadcast::Sender<MarketUpdate>>,
    token_ids: Vec<String>,
    stop_at: Option<DateTime<Utc>>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let symbols = token_ids.iter().map(Symbol::new).collect::<Vec<_>>();

        loop {
            if stop_at.is_some_and(|deadline| Utc::now() >= deadline) {
                return;
            }
            let subscription_started_at = Utc::now();
            let adapter = PolymarketMarketStream::new();
            let mut stream = match adapter.subscribe(symbols.clone()).await {
                Ok(stream) => stream,
                Err(error) => {
                    warn!(error = %error, "Canonical Polymarket market stream subscribe failed");
                    if !send_quote_collection_failure_and_empty(
                        &tx,
                        &token_ids,
                        subscription_started_at,
                        "websocket_subscribe",
                    ) {
                        return;
                    }
                    tokio::time::sleep(StdDuration::from_millis(250)).await;
                    continue;
                }
            };
            let mut books_by_token: HashMap<String, PolymarketBook> = HashMap::new();
            let mut failed_closed = false;
            let mut active_connection_started_at = subscription_started_at;
            let stop = async {
                match stop_at {
                    Some(deadline) => {
                        tokio::time::sleep((deadline - Utc::now()).to_std().unwrap_or_default())
                            .await;
                    }
                    None => std::future::pending::<()>().await,
                }
            };
            tokio::pin!(stop);

            loop {
                tokio::select! {
                    _ = &mut stop => return,
                    event = stream.next() => match event {
                        Some(Ok(event)) => {
                            if let Some(started_at) = connection_started_at(&event) {
                                active_connection_started_at = started_at;
                            }
                            match event {
                                MarketEvent::Snapshot(_) | MarketEvent::Update(_) => {
                                    match canonical_quote_event(&event, &mut books_by_token) {
                                        Ok(Some(update)) => {
                                            if tx.send(update).is_err() {
                                                return;
                                            }
                                            if matches!(&event, MarketEvent::Snapshot(_)) {
                                                failed_closed = false;
                                            }
                                        }
                                        Ok(None) => {}
                                        Err(error) => {
                                            books_by_token.clear();
                                            warn!(error = %error, "Canonical Polymarket book projection failed");
                                            if !publish_failure_once(
                                                &tx,
                                                &token_ids,
                                                active_connection_started_at,
                                                "websocket_payload",
                                                &mut failed_closed,
                                            ) {
                                                return;
                                            }
                                        }
                                    }
                                }
                                MarketEvent::Disconnect { symbol, .. } => match symbol {
                                    Some(symbol) => {
                                        let affected = vec![symbol.as_str().to_owned()];
                                        books_by_token.remove(symbol.as_str());
                                        if !send_quote_collection_failure_and_empty(
                                            &tx,
                                            &affected,
                                            active_connection_started_at,
                                            "websocket_payload",
                                        ) {
                                            return;
                                        }
                                    }
                                    None => {
                                        books_by_token.clear();
                                        if !publish_failure_once(
                                            &tx,
                                            &token_ids,
                                            active_connection_started_at,
                                            "websocket_receive",
                                            &mut failed_closed,
                                        ) {
                                            return;
                                        }
                                    }
                                },
                                MarketEvent::Trade(_)
                                | MarketEvent::Quote(_)
                                | MarketEvent::Bar(_)
                                | MarketEvent::Liquidation(_)
                                | MarketEvent::TickerMeta(_)
                                | MarketEvent::Arbitrage(_) => {}
                            }
                        }
                        Some(Err(error)) => {
                            books_by_token.clear();
                            warn!(error = %error, "Canonical Polymarket market stream error");
                            if !publish_failure_once(
                                &tx,
                                &token_ids,
                                active_connection_started_at,
                                "websocket_receive",
                                &mut failed_closed,
                            ) {
                                return;
                            }
                        }
                        None => {
                            books_by_token.clear();
                            if !publish_failure_once(
                                &tx,
                                &token_ids,
                                active_connection_started_at,
                                "websocket_eof",
                                &mut failed_closed,
                            ) {
                                return;
                            }
                            break;
                        }
                    }
                }
            }
            tokio::time::sleep(StdDuration::from_millis(250)).await;
        }
    })
}

fn quote_feed_deadline(event_end_time: DateTime<Utc>) -> DateTime<Utc> {
    event_end_time + Duration::seconds(QUOTE_FEED_GRACE_SECS)
}

fn extend_quote_feed_stop_at(
    current: Option<DateTime<Utc>>,
    event_end_time: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    let deadline = quote_feed_deadline(event_end_time);
    Some(current.map_or(deadline, |existing| existing.max(deadline)))
}

fn expire_tracked_events(
    tx: &broadcast::Sender<MarketUpdate>,
    tracked: &mut HashMap<String, TrackedEvent>,
    now: DateTime<Utc>,
) -> bool {
    let expired: Vec<String> = tracked
        .iter()
        .filter(|(_, event)| event.end_time <= now)
        .map(|(event_id, _)| event_id.clone())
        .collect();

    for event_id in expired {
        let Some(event) = tracked.remove(&event_id) else {
            continue;
        };
        if tx
            .send(MarketUpdate::EventExpired {
                event_id: Arc::from(event_id.as_str()),
                end_time: event.end_time,
                resolved_up_won: None,
            })
            .is_err()
        {
            return false;
        }
    }
    true
}

/// Spawn periodic Gamma discovery and Polymarket CLOB quote stream subscriptions.
#[expect(
    clippy::disallowed_methods,
    reason = "live Polymarket scanner polls wall clock for discovery and event expiry"
)]
pub fn spawn_market_scanner(
    tx: Arc<broadcast::Sender<MarketUpdate>>,
    reference_prices: ReferencePriceRegistry,
    symbols: Vec<String>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let http = reqwest::Client::builder()
            .timeout(StdDuration::from_secs(HTTP_TIMEOUT_SECS))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        let mut tracked: HashMap<String, TrackedEvent> = HashMap::new();
        let mut subscribed_tokens: HashSet<String> = HashSet::new();
        let mut quote_handles: Vec<JoinHandle<()>> = Vec::new();

        loop {
            let now = Utc::now();
            if !expire_tracked_events(&tx, &mut tracked, now) {
                break;
            }

            match fetch_gamma_markets(
                &http,
                now,
                DEFAULT_DISCOVERY_LOOKAHEAD_MINUTES,
                CRYPTO_DISCOVERY_MAX_MARKETS,
            )
            .await
            {
                Ok(markets) => {
                    let mut new_tokens = Vec::new();
                    let mut quote_stop_at = None;
                    let discovered =
                        discover_crypto_markets(&markets, &symbols, &reference_prices, now).await;

                    if discovered.is_empty() {
                        debug!("No active crypto markets in discovery window");
                    }

                    for market in discovered {
                        if tracked.contains_key(&market.compatibility_event_id) {
                            continue;
                        }
                        if !is_valid_u256_decimal(&market.up_token) {
                            warn!(
                                market_id = %market.compatibility_event_id,
                                token_id = %market.up_token,
                                "Skipping discovered market with invalid up token id"
                            );
                            continue;
                        }
                        if !is_valid_u256_decimal(&market.down_token) {
                            warn!(
                                market_id = %market.compatibility_event_id,
                                token_id = %market.down_token,
                                "Skipping discovered market with invalid down token id"
                            );
                            continue;
                        }
                        if subscribed_tokens.insert(market.up_token.clone()) {
                            new_tokens.push(market.up_token.clone());
                            quote_stop_at =
                                extend_quote_feed_stop_at(quote_stop_at, market.end_time);
                        }
                        if subscribed_tokens.insert(market.down_token.clone()) {
                            new_tokens.push(market.down_token.clone());
                            quote_stop_at =
                                extend_quote_feed_stop_at(quote_stop_at, market.end_time);
                        }
                        tracked.insert(
                            market.compatibility_event_id.clone(),
                            TrackedEvent {
                                end_time: market.end_time,
                            },
                        );
                        if tx
                            .send(MarketUpdate::EventDiscovered {
                                event_id: Arc::from(market.compatibility_event_id.as_str()),
                                symbol: Arc::from(market.symbol.as_str()),
                                up_token: Arc::from(market.up_token.as_str()),
                                down_token: Arc::from(market.down_token.as_str()),
                                end_time: market.end_time,
                                window_secs: market.market_window_secs,
                                price_to_beat: market.price_to_beat,
                                resolved_up_won: None,
                            })
                            .is_err()
                        {
                            for handle in quote_handles {
                                handle.abort();
                            }
                            return;
                        }
                    }

                    if !new_tokens.is_empty() {
                        info!(
                            new_tokens = new_tokens.len(),
                            total_tracked = tracked.len(),
                            "Discovered new markets; subscribing to Polymarket CLOB quotes",
                        );
                        quote_handles.push(spawn_polymarket_market_stream_until(
                            Arc::clone(&tx),
                            new_tokens,
                            quote_stop_at,
                        ));
                    } else {
                        debug!(tracked = tracked.len(), "Scanner poll: no new markets");
                    }
                }
                Err(error) => {
                    warn!(error = %error, "Gamma markets keyset query failed; will retry");
                }
            }

            quote_handles.retain(|handle| !handle.is_finished());
            tokio::time::sleep(StdDuration::from_secs(SCAN_INTERVAL_SECS)).await;
        }

        for handle in quote_handles {
            handle.abort();
        }
    })
}
