//! Binance Prediction REST order-book market data adapter.
//!
//! Signed REST books identify outcome tokens. The WebSocket book identifies a market,
//! so this adapter queries each configured token separately.

mod quotes;
pub use quotes::PredictionMarketReader;

use std::collections::{HashMap, HashSet};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc,
};
use std::time::Duration;

use async_trait::async_trait;
use binance_sdk::{
    config::{ConfigurationRestApi, HttpAgent},
    errors::ConnectorError,
    models::RestApiResponse,
    w3w_prediction::{
        rest_api::{QueryOrderBookParams, RestApi},
        W3WPredictionRestApi,
    },
};
use hft_core::{HftError, HftResult, Price, Quantity, Symbol, VenueId};
use ports::{BookLevel, BoxStream, ConnectionHealth, MarketEvent, MarketSnapshot, MarketStream};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio::time::{interval, MissedTickBehavior};

const EVENT_QUEUE_CAPACITY: usize = 1_024;
const DEFAULT_POLL_INTERVAL_MS: u64 = 1_000;

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct PredictionOutcomeConfig {
    pub token_id: String,
    pub market_id: i64,
    #[serde(default = "default_vendor")]
    pub vendor: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct BinancePredictionMarketDataConfig {
    #[serde(default)]
    pub api_key: String,
    #[serde(default)]
    pub api_secret: String,
    #[serde(default = "default_rest_base_url")]
    pub rest_base_url: String,
    #[serde(default = "default_poll_interval_ms")]
    pub poll_interval_ms: u64,
    pub outcomes: Vec<PredictionOutcomeConfig>,
}

#[derive(Default)]
struct ConnectionState {
    connected: AtomicBool,
    last_heartbeat: AtomicU64,
}

pub struct BinancePredictionMarketStream {
    config: BinancePredictionMarketDataConfig,
    state: Arc<ConnectionState>,
}

impl BinancePredictionMarketStream {
    pub fn new(config: BinancePredictionMarketDataConfig) -> HftResult<Self> {
        if config.api_key.trim().is_empty() || config.api_secret.trim().is_empty() {
            return Err(HftError::Authentication(
                "Binance Prediction market data requires API credentials".to_string(),
            ));
        }
        if config.outcomes.is_empty() {
            return Err(HftError::Config(
                "Binance Prediction market data requires at least one configured outcome"
                    .to_string(),
            ));
        }
        if config.poll_interval_ms == 0 {
            return Err(HftError::Config(
                "Binance Prediction poll_interval_ms must be positive".to_string(),
            ));
        }
        if config.outcomes.iter().any(|outcome| {
            outcome.token_id.trim().is_empty()
                || outcome.market_id <= 0
                || outcome.vendor.trim().is_empty()
        }) {
            return Err(HftError::Config(
                "Binance Prediction outcomes require token_id, positive market_id, and vendor"
                    .to_string(),
            ));
        }
        let unique_token_ids: HashSet<_> = config
            .outcomes
            .iter()
            .map(|outcome| outcome.token_id.as_str())
            .collect();
        if unique_token_ids.len() != config.outcomes.len() {
            return Err(HftError::Config(
                "Binance Prediction outcome token_id values must be unique".to_string(),
            ));
        }
        Ok(Self {
            config,
            state: Arc::new(ConnectionState::default()),
        })
    }
}

fn rest_api(key: String, secret: String, base_url: String, timeout_ms: u64) -> HftResult<RestApi> {
    let config = ConfigurationRestApi::builder()
        .api_key(key)
        .api_secret(secret)
        .base_path(base_url)
        .timeout(timeout_ms)
        .keep_alive(true)
        .agent(HttpAgent(Arc::new(|client| {
            client.redirect(reqwest::redirect::Policy::none())
        })))
        .retries(1)
        .build()
        .map_err(|_| HftError::Config("Cannot configure Binance Prediction REST".into()))?;
    Ok(W3WPredictionRestApi::from_config(config))
}

// SDK diagnostics may contain the signed URL or the raw response. Retain only safe metadata.
fn request_error(operation: &str, error: anyhow::Error) -> HftError {
    use ConnectorError::*;
    let rejected = |code: &Option<i64>| {
        let prefix = format!("Binance Prediction {operation} rejected request");
        match code {
            Some(-2015) => {
                format!("{prefix} (code -2015): check API key, IP restrictions and permissions")
            }
            Some(n) => format!("{prefix} (code {n})"),
            None => prefix,
        }
    };
    match error.downcast_ref::<ConnectorError>() {
        Some(
            UnauthorizedError { code, .. }
            | ForbiddenError { code, .. }
            | BadRequestError {
                code: code @ Some(-2015),
                ..
            },
        ) => HftError::Authentication(rejected(code)),
        Some(TooManyRequestsError { code, .. } | RateLimitBanError { code, .. }) => {
            HftError::RateLimit(rejected(code))
        }
        Some(
            BadRequestError { code, .. }
            | NotFoundError { code, .. }
            | ConnectorClientError {
                code: code @ Some(_),
                ..
            },
        ) => HftError::Exchange(rejected(code)),
        Some(ServerError { .. }) => {
            HftError::Exchange(format!("Binance Prediction {operation} server error"))
        }
        _ => HftError::Network(format!("Binance Prediction {operation} request failed")),
    }
}

async fn response<T: Send + 'static>(
    operation: &str,
    result: anyhow::Result<RestApiResponse<T>>,
) -> HftResult<T> {
    let response = result.map_err(|error| request_error(operation, error))?;
    if !(200..300).contains(&response.status) {
        return Err(HftError::Exchange(format!(
            "Binance Prediction {operation} HTTP {}",
            response.status
        )));
    }
    response
        .data()
        .await
        .map_err(|_| HftError::Parse(format!("Invalid Binance Prediction {operation} response")))
}

async fn read_book(
    api: &RestApi,
    outcome: &PredictionOutcomeConfig,
    expected_name: Option<&str>,
    sequence: u64,
) -> HftResult<MarketSnapshot> {
    let params = QueryOrderBookParams::builder(
        outcome.vendor.clone(),
        outcome.market_id,
        outcome.token_id.clone(),
    )
    .build()
    .map_err(|_| HftError::Config("Invalid Binance Prediction book parameters".into()))?;
    let book = response("order-book", api.query_order_book(params).await).await?;
    if book.token_id.as_deref() != Some(outcome.token_id.as_str()) {
        return Err(HftError::Parse(
            "Binance Prediction book tokenId missing or mismatched".into(),
        ));
    }
    if let (Some(name), Some(returned)) = (expected_name, book.outcome.as_deref()) {
        if !returned.eq_ignore_ascii_case(name) {
            return Err(HftError::Parse(
                "Binance Prediction book outcome mismatched".into(),
            ));
        }
    }
    let bids = parse_levels(
        book.bids
            .unwrap_or_default()
            .into_iter()
            .map(|row| (row.price, row.size)),
        "bid",
    )?;
    let asks = parse_levels(
        book.asks
            .unwrap_or_default()
            .into_iter()
            .map(|row| (row.price, row.size)),
        "ask",
    )?;
    snapshot_from_levels(
        Symbol::new(&outcome.token_id),
        sequence,
        book.timestamp,
        bids,
        asks,
    )
}

fn default_vendor() -> String {
    "predict_fun".to_string()
}
fn default_rest_base_url() -> String {
    "https://api.binance.com".to_string()
}
const fn default_poll_interval_ms() -> u64 {
    DEFAULT_POLL_INTERVAL_MS
}

fn timestamp_micros(timestamp_ms: Option<i64>) -> HftResult<u64> {
    let timestamp = timestamp_ms.ok_or_else(|| {
        HftError::Parse("Binance Prediction order-book timestamp is missing".to_string())
    })?;
    u64::try_from(timestamp)
        .ok()
        .filter(|value| *value > 0)
        .and_then(|value| value.checked_mul(1_000))
        .ok_or_else(|| HftError::Parse("Binance Prediction timestamp is invalid".to_string()))
}

fn parse_levels(
    rows: impl IntoIterator<Item = (Option<String>, Option<String>)>,
    side: &str,
) -> HftResult<Vec<BookLevel>> {
    rows.into_iter()
        .map(|(price, size)| {
            level(
                price.as_deref().ok_or_else(|| {
                    HftError::Parse(format!("Binance Prediction {side} is missing price"))
                })?,
                size.as_deref().ok_or_else(|| {
                    HftError::Parse(format!("Binance Prediction {side} is missing size"))
                })?,
            )
        })
        .collect()
}

fn level(price: &str, size: &str) -> HftResult<BookLevel> {
    let price = Decimal::from_str_exact(price)
        .map_err(|_| HftError::Parse("Binance Prediction order-book price is invalid".into()))?;
    let size = Decimal::from_str_exact(size)
        .map_err(|_| HftError::Parse("Binance Prediction order-book size is invalid".into()))?;
    if price <= Decimal::ZERO || price >= Decimal::ONE || size <= Decimal::ZERO {
        return Err(HftError::Parse(
            "Binance Prediction order-book level is out of range".to_string(),
        ));
    }
    Ok(BookLevel {
        price: Price(price),
        quantity: Quantity(size),
    })
}

fn snapshot_from_levels(
    symbol: Symbol,
    sequence: u64,
    timestamp_ms: Option<i64>,
    mut bids: Vec<BookLevel>,
    mut asks: Vec<BookLevel>,
) -> HftResult<MarketSnapshot> {
    if bids.is_empty() || asks.is_empty() {
        return Err(HftError::Parse(
            "Binance Prediction order book is missing a bid or ask side".to_string(),
        ));
    }
    bids.sort_by_key(|level| std::cmp::Reverse(level.price));
    asks.sort_by_key(|level| level.price);
    Ok(MarketSnapshot {
        symbol,
        timestamp: timestamp_micros(timestamp_ms)?,
        bids,
        asks,
        sequence,
        source_venue: Some(VenueId::BINANCE_PREDICTION),
        timestamps: Default::default(),

        provider_identity: None,
        is_synthetic: false,
    })
}

#[async_trait]
impl MarketStream for BinancePredictionMarketStream {
    async fn subscribe(&self, symbols: Vec<Symbol>) -> HftResult<BoxStream<MarketEvent>> {
        if symbols.is_empty() {
            return Err(HftError::Config(
                "Binance Prediction requires at least one configured outcome token".to_string(),
            ));
        }
        let outcomes: HashMap<_, _> = self
            .config
            .outcomes
            .iter()
            .map(|outcome| (outcome.token_id.as_str(), outcome.clone()))
            .collect();
        let selected: Vec<_> = symbols
            .into_iter()
            .map(|symbol| {
                let token_id = symbol.as_str();
                outcomes.get(token_id).cloned().ok_or_else(|| {
                    HftError::Config(format!(
                        "Binance Prediction token {token_id} is missing from data_config.outcomes"
                    ))
                })
            })
            .collect::<HftResult<_>>()?;
        let api = rest_api(
            self.config.api_key.clone(),
            self.config.api_secret.clone(),
            self.config.rest_base_url.clone(),
            self.config.poll_interval_ms.max(1_000),
        )?;
        let state = Arc::clone(&self.state);
        let poll_interval = Duration::from_millis(self.config.poll_interval_ms);
        let (tx, mut rx) = mpsc::channel(EVENT_QUEUE_CAPACITY);
        tokio::spawn(async move {
            let mut sequence = 0_u64;
            let mut ticker = interval(poll_interval);
            ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
            loop {
                ticker.tick().await;
                for outcome in &selected {
                    match read_book(&api, outcome, None, sequence.saturating_add(1)).await {
                        Ok(snapshot) => {
                            sequence = snapshot.sequence;
                            state.connected.store(true, Ordering::SeqCst);
                            state
                                .last_heartbeat
                                .store(hft_core::now_micros(), Ordering::SeqCst);
                            if tx.send(Ok(MarketEvent::Snapshot(snapshot))).await.is_err() {
                                return;
                            }
                        }
                        Err(error) => {
                            state.connected.store(false, Ordering::SeqCst);
                            if tx.send(Err(error)).await.is_err() {
                                return;
                            }
                        }
                    }
                }
            }
        });
        Ok(Box::pin(futures::stream::poll_fn(move |cx| {
            rx.poll_recv(cx)
        })))
    }

    async fn health(&self) -> ConnectionHealth {
        ConnectionHealth {
            connected: self.state.connected.load(Ordering::SeqCst),
            latency_ms: None,
            last_heartbeat: self.state.last_heartbeat.load(Ordering::SeqCst),
        }
    }
    async fn connect(&mut self) -> HftResult<()> {
        Ok(())
    }
    async fn disconnect(&mut self) -> HftResult<()> {
        self.state.connected.store(false, Ordering::SeqCst);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_prediction_order_book_into_a_snapshot() {
        let snapshot = snapshot_from_levels(
            Symbol::new("token-yes"),
            1,
            Some(1_750_000_000_000),
            vec![level("0.42", "10").unwrap()],
            vec![level("0.55", "8").unwrap()],
        )
        .unwrap();
        assert_eq!(snapshot.symbol.as_str(), "token-yes");
        assert_eq!(snapshot.source_venue, Some(VenueId::BINANCE_PREDICTION));
        assert_eq!(snapshot.bids[0].price.to_string(), "0.42");
        assert_eq!(snapshot.asks[0].price.to_string(), "0.55");
    }

    #[test]
    fn rejects_one_sided_order_books() {
        assert!(snapshot_from_levels(
            Symbol::new("token-yes"),
            1,
            Some(1_750_000_000_000),
            vec![level("0.42", "10").unwrap()],
            vec![],
        )
        .is_err());
    }

    #[test]
    fn rejects_empty_or_uncredentialed_config() {
        let config = BinancePredictionMarketDataConfig {
            api_key: String::new(),
            api_secret: String::new(),
            rest_base_url: default_rest_base_url(),
            poll_interval_ms: 1_000,
            outcomes: vec![],
        };
        assert!(BinancePredictionMarketStream::new(config).is_err());
    }

    #[test]
    fn rejects_duplicate_outcome_token_ids() {
        let config = BinancePredictionMarketDataConfig {
            api_key: "test-key".to_string(),
            api_secret: "test-secret".to_string(),
            rest_base_url: default_rest_base_url(),
            poll_interval_ms: 1_000,
            outcomes: vec![
                PredictionOutcomeConfig {
                    token_id: "token-yes".to_string(),
                    market_id: 1,
                    vendor: default_vendor(),
                },
                PredictionOutcomeConfig {
                    token_id: "token-yes".to_string(),
                    market_id: 2,
                    vendor: default_vendor(),
                },
            ],
        };
        assert!(BinancePredictionMarketStream::new(config).is_err());
    }

    #[test]
    fn rejects_missing_exchange_timestamp() {
        assert!(snapshot_from_levels(
            Symbol::new("token-yes"),
            1,
            None,
            vec![level("0.42", "10").unwrap()],
            vec![level("0.55", "8").unwrap()],
        )
        .is_err());
    }
}
