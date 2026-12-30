//! Bounded signed GETs for the quotes-only configuration workflow.

use super::{default_rest_base_url, read_book, response, rest_api, PredictionOutcomeConfig};
use binance_sdk::w3w_prediction::rest_api::{
    GetMarketDetailParams, ListPredictionMarketsParams, RestApi,
};
use hft_core::{HftError, HftResult};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;

const PAGE_SIZE: i32 = 20;
const MAX_OUTCOMES: usize = 16;

pub struct PredictionMarketReader {
    api: RestApi,
}

impl PredictionMarketReader {
    /// Only the official endpoint is available to the command-line reader.
    pub fn production(key: String, secret: String) -> HftResult<Self> {
        if key.trim().is_empty() || secret.trim().is_empty() {
            return Err(HftError::Authentication(
                "Set BINANCE_PREDICTION_API_KEY and BINANCE_PREDICTION_API_SECRET".into(),
            ));
        }
        Ok(Self {
            api: rest_api(key, secret, default_rest_base_url(), 5000)?,
        })
    }

    /// Return one discovery page without querying individual books.
    pub async fn list(&self, offset: i32) -> HftResult<Value> {
        if offset < 0 {
            return Err(HftError::Config("offset must be nonnegative".into()));
        }
        let params = ListPredictionMarketsParams::builder()
            .offset(offset)
            .limit(PAGE_SIZE)
            .build()
            .map_err(|_| HftError::Config("Invalid market list parameters".into()))?;
        let page = response(
            "market/list",
            self.api.list_prediction_markets(params).await,
        )
        .await?;
        let rows = page
            .market_topics
            .ok_or_else(|| HftError::Parse("Missing marketTopics".into()))?;
        if rows.len() > PAGE_SIZE as usize || page.offset.is_some_and(|value| value != offset) {
            return Err(HftError::Parse("Unexpected prediction market page".into()));
        }
        // /list may contain only placeholder objects in markets. Require /detail for tokens.
        let mut ids = HashSet::new();
        let mut topics = Vec::with_capacity(rows.len());
        for row in rows {
            let id = row
                .market_topic_id
                .filter(|id| *id > 0 && ids.insert(*id))
                .ok_or_else(|| {
                    HftError::Parse("Missing, invalid or duplicate marketTopicId".into())
                })?;
            topics.push(json!({"marketTopicId": id, "title": row.title,
                "question": row.question, "vendor": row.vendor, "status": row.status}));
        }
        Ok(json!({"marketTopics": topics, "offset": offset, "hasMore": page.has_more}))
    }

    async fn topic(&self, topic_id: i64) -> HftResult<Topic> {
        if topic_id <= 0 {
            return Err(HftError::Config("Topic ID must be positive".into()));
        }
        let params = GetMarketDetailParams::builder(topic_id)
            .build()
            .map_err(|_| HftError::Config("Invalid market detail parameters".into()))?;
        let detail = response("market/detail", self.api.get_market_detail(params).await).await?;
        let topic = Topic::parse(detail)?;
        if topic.market_topic_id != topic_id {
            return Err(HftError::Parse("Mismatched marketTopicId".into()));
        }
        Ok(topic)
    }

    /// List markets and their outcome token IDs, without requesting books.
    pub async fn detail(&self, topic_id: i64) -> HftResult<Value> {
        Ok(json!(self.topic(topic_id).await?))
    }

    /// Re-read the requested topic and only fetch tokens belonging to the selected market.
    pub async fn books(&self, topic_id: i64, market_id: i64) -> HftResult<Value> {
        if market_id <= 0 {
            return Err(HftError::Config("Market ID must be positive".into()));
        }
        let topic = self.topic(topic_id).await?;
        let market = topic
            .markets
            .iter()
            .find(|m| m.market_id == market_id)
            .ok_or_else(|| HftError::Parse("Requested marketId absent from topic".into()))?;
        if market.outcomes.len() > MAX_OUTCOMES {
            return Err(HftError::Parse(
                "Too many outcomes in the selected market (maximum 16)".into(),
            ));
        }

        let mut books = Vec::new();
        let mut symbols = Vec::new();
        let mut outcomes = Vec::new();
        for outcome in &market.outcomes {
            let config = PredictionOutcomeConfig {
                market_id,
                vendor: topic.vendor.to_ascii_lowercase(),
                token_id: outcome.token_id.clone(),
            };
            let book = read_book(&self.api, &config, Some(&outcome.name), 1).await?;
            books.push(json!({
                "name": outcome.name, "tokenId": outcome.token_id, "timestamp_us": book.timestamp,
                "bids": book.bids, "asks": book.asks,
            }));
            symbols.push(format!("{}@BINANCE_PREDICTION", config.token_id));
            outcomes.push(config);
        }
        Ok(json!({
            "marketTopicId": topic_id, "topicTitle": topic.title, "topicQuestion": topic.question,
            "market": market, "books": books,
            "symbol_catalog": symbols, "data_config": {"outcomes": outcomes},
        }))
    }
}

// Expose only market metadata. The SDK marks even identity fields as optional.
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Topic {
    market_topic_id: i64,
    vendor: String,
    title: Option<String>,
    question: Option<String>,
    markets: Vec<Market>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Market {
    market_id: i64,
    title: Option<String>,
    question: Option<String>,
    trading_status: String,
    outcomes: Vec<Outcome>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Outcome {
    name: String,
    token_id: String,
}

impl Topic {
    fn parse(raw: impl Serialize) -> HftResult<Self> {
        let topic: Self = serde_json::to_value(raw)
            .and_then(serde_json::from_value)
            .map_err(|_| {
                HftError::Parse("Incomplete prediction topic, market or outcome".into())
            })?;
        if topic.market_topic_id <= 0
            || !topic.vendor.eq_ignore_ascii_case("predict_fun")
            || topic.markets.is_empty()
        {
            return Err(HftError::Parse("Invalid prediction topic".into()));
        }
        let mut markets = HashSet::new();
        let mut tokens = HashSet::new();
        for market in &topic.markets {
            if market.market_id <= 0
                || !markets.insert(market.market_id)
                || market.trading_status.trim().is_empty()
                || market.outcomes.is_empty()
            {
                return Err(HftError::Parse(
                    "Invalid or duplicate prediction market".into(),
                ));
            }
            for outcome in &market.outcomes {
                if outcome.name.trim().is_empty()
                    || outcome.token_id.is_empty()
                    || !outcome.token_id.bytes().all(|c| c.is_ascii_digit())
                    || !tokens.insert(&outcome.token_id)
                {
                    return Err(HftError::Parse(
                        "Invalid or duplicate prediction outcome token".into(),
                    ));
                }
            }
        }
        Ok(topic)
    }
}

#[cfg(test)]
mod tests;
