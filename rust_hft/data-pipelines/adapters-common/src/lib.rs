//! Common utilities for market data adapters.
//!
//! This crate intentionally keeps only reusable, exchange-agnostic helpers
//! (parsing, subscriptions, light helpers). It does not implement any
//! exchange-specific logic.

#![forbid(unsafe_code)]

pub mod converter;
pub mod errors;
pub mod kline_warmup;
pub mod subscriptions;
pub mod ws_helpers;

pub use converter::{parse_bytes, parse_json, parse_owned_value, parse_price, parse_quantity};
pub use errors::{AdapterError, AdapterResult};
pub use kline_warmup::{
    filter_dedup_kline_bar, merge_and_dedup_warmup_bars, plan_rest_kline_pagination_end_ms,
    plan_tail_catchup_bars, MINUTE_MS,
};
pub use subscriptions::{Subscription, SubscriptionBuilder, SubscriptionKind};
pub use ws_helpers::{calculate_exponential_backoff, ReconnectConfig};
