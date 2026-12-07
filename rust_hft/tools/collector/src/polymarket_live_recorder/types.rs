//! Wire types for the canonical live Polymarket market-tape recorder.
//!
//! Serialized JSONL payloads match `polymarket_upload.rs` and
//! `polymarket-tape-contract` byte-for-byte.

use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

/// One price/size level in a Polymarket CLOB orderbook snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct BookLevel {
    pub price: Decimal,
    pub size: Decimal,
}

/// Canonical market update written into the Polymarket market tape.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MarketUpdate {
    /// CEX spot price tick.
    SpotPrice {
        symbol: Arc<str>,
        price: Decimal,
        ts: DateTime<Utc>,
    },

    /// CEX aggregated trade tick with aggressor-side metadata.
    AggTrade {
        symbol: Arc<str>,
        agg_trade_id: u64,
        price: Decimal,
        quantity: Decimal,
        is_buyer_maker: bool,
        ts: DateTime<Utc>,
    },

    /// Polymarket token quote update.
    Quote {
        token_id: Arc<str>,
        bid: Option<Decimal>,
        ask: Option<Decimal>,
        bid_size: Option<Decimal>,
        ask_size: Option<Decimal>,
        #[serde(default)]
        bid_levels: Vec<BookLevel>,
        #[serde(default)]
        ask_levels: Vec<BookLevel>,
        ts: DateTime<Utc>,
    },

    /// A Polymarket quote collection attempt that did not produce a book.
    QuoteCollectionFailure {
        token_id: Arc<str>,
        request_started_at: DateTime<Utc>,
        http_status: Option<u16>,
        error_kind: Arc<str>,
        ts: DateTime<Utc>,
    },

    /// CEX L2 orderbook summary.
    L2 {
        symbol: Arc<str>,
        obi: f64,
        spread_bps: u32,
        ts: DateTime<Utc>,
    },

    /// CEX L2 orderbook summary with near-mid depth totals.
    L2Depth {
        symbol: Arc<str>,
        obi: f64,
        spread_bps: u32,
        bid_depth_near: f64,
        ask_depth_near: f64,
        ts: DateTime<Utc>,
    },

    /// New binary-option event window discovered.
    EventDiscovered {
        event_id: Arc<str>,
        symbol: Arc<str>,
        up_token: Arc<str>,
        down_token: Arc<str>,
        end_time: DateTime<Utc>,
        window_secs: u64,
        price_to_beat: Option<Decimal>,
        resolved_up_won: Option<bool>,
    },

    /// Event window expired.
    EventExpired {
        event_id: Arc<str>,
        end_time: DateTime<Utc>,
        resolved_up_won: Option<bool>,
    },

    /// Reference-price tick from Chainlink, Pyth, or another canonical source.
    ReferencePrice {
        symbol: Arc<str>,
        source: Arc<str>,
        asset_class: Arc<str>,
        price: Decimal,
        full_accuracy_value: Option<Arc<str>>,
        is_carried_forward: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        received_at: Option<DateTime<Utc>>,
        ts: DateTime<Utc>,
    },

    /// CEX kline close.
    Kline {
        symbol: Arc<str>,
        interval: Arc<str>,
        open: Decimal,
        close: Decimal,
        volume: Decimal,
        ts: DateTime<Utc>,
    },
}

/// Async stream of market updates consumed by the tape recorder.
#[async_trait]
pub trait Feed: Send {
    async fn next(&mut self) -> Option<MarketUpdate>;
}

#[async_trait]
impl Feed for Box<dyn Feed> {
    async fn next(&mut self) -> Option<MarketUpdate> {
        (**self).next().await
    }
}

/// Project top-5 L2 book totals into both `L2` and `L2Depth` updates.
#[must_use]
pub fn l2_updates_from_depth_totals(
    symbol: &str,
    obi: f64,
    spread_bps: u32,
    bid_depth_near: Decimal,
    ask_depth_near: Decimal,
    ts: DateTime<Utc>,
) -> Vec<MarketUpdate> {
    let symbol: Arc<str> = Arc::from(symbol);
    vec![
        MarketUpdate::L2 {
            symbol: Arc::clone(&symbol),
            obi,
            spread_bps,
            ts,
        },
        MarketUpdate::L2Depth {
            symbol,
            obi,
            spread_bps,
            bid_depth_near: bid_depth_near.to_f64().unwrap_or(0.0),
            ask_depth_near: ask_depth_near.to_f64().unwrap_or(0.0),
            ts,
        },
    ]
}

/// Normalize a raw token ID by stripping quotes and converting 0x-hex to decimal.
#[must_use]
pub fn normalize_token_id(raw: &str) -> String {
    let value = raw.trim().trim_matches('"');
    if let Some(hex) = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
    {
        return hex_to_decimal_string(hex).unwrap_or_else(|| value.to_string());
    }
    value.to_string()
}

/// Validate that `token_id` is a valid unsigned 256-bit decimal integer.
#[must_use]
pub fn is_valid_u256_decimal(token_id: &str) -> bool {
    if token_id.is_empty() || !token_id.bytes().all(|byte| byte.is_ascii_digit()) {
        return false;
    }
    let trimmed = token_id.trim_start_matches('0');
    let digits = if trimmed.is_empty() { "0" } else { trimmed };
    const U256_MAX_DECIMAL: &str =
        "115792089237316195423570985008687907853269984665640564039457584007913129639935";
    match digits.len().cmp(&U256_MAX_DECIMAL.len()) {
        std::cmp::Ordering::Less => true,
        std::cmp::Ordering::Equal => digits <= U256_MAX_DECIMAL,
        std::cmp::Ordering::Greater => false,
    }
}

fn hex_to_decimal_string(hex: &str) -> Option<String> {
    if hex.is_empty() {
        return None;
    }

    let mut digits = vec![0_u8];

    for ch in hex.chars() {
        let value = ch.to_digit(16)?;
        let mut carry = value;

        for digit in &mut digits {
            let next = u32::from(*digit) * 16 + carry;
            *digit = (next % 10) as u8;
            carry = next / 10;
        }

        while carry > 0 {
            digits.push((carry % 10) as u8);
            carry /= 10;
        }
    }

    while digits.len() > 1 && digits.last() == Some(&0) {
        digits.pop();
    }

    Some(
        digits
            .iter()
            .rev()
            .map(|digit| char::from(b'0' + *digit))
            .collect(),
    )
}
