//! Canonical Binance direct feed bridge into `MarketUpdate`.

use std::collections::HashMap;
use std::sync::Arc;

use adapter_binance_data::{
    BinanceBook, BinanceMarketKind, BinanceTradeStreams, MarketEvent, MarketSnapshot, MarketStream,
    Symbol, Trade,
};
use chrono::{DateTime, Utc};
use futures::StreamExt;
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;
use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use tracing::{error, warn};

use super::reference_prices::{
    market_symbol_to_binance_symbol, upsert_reference_price, ReferenceAssetClass,
    ReferencePriceKey, ReferencePriceRegistry, ReferencePriceSnapshot, ReferencePriceSource,
};
use super::types::{l2_updates_from_depth_totals, MarketUpdate};

type CollectorResult<T> = Result<T, String>;

fn utc_from_micros(micros: u64) -> CollectorResult<DateTime<Utc>> {
    i64::try_from(micros)
        .ok()
        .and_then(DateTime::from_timestamp_micros)
        .ok_or_else(|| format!("Binance timestamp is out of range: {micros}"))
}

fn event_timestamps(event: &MarketEvent) -> (Option<u64>, Option<u64>, Option<u64>) {
    let timestamps = event.timestamps();
    (
        timestamps
            .and_then(|value| value.exchange_event)
            .map(|value| value.as_micros()),
        timestamps
            .and_then(|value| value.exchange_trade)
            .map(|value| value.as_micros()),
        timestamps
            .and_then(|value| value.local_receive)
            .map(|value| value.as_micros()),
    )
}

fn trade_times(trade: &Trade) -> CollectorResult<(DateTime<Utc>, DateTime<Utc>, DateTime<Utc>)> {
    let event = MarketEvent::Trade(trade.clone());
    let (exchange_event, exchange_trade, local_receive) = event_timestamps(&event);
    let exchange_event = exchange_event
        .ok_or_else(|| "Binance trade omitted exchange event timestamp".to_string())?;
    let exchange_trade = exchange_trade
        .ok_or_else(|| "Binance trade omitted exchange trade timestamp".to_string())?;
    let local_receive =
        local_receive.ok_or_else(|| "Binance trade omitted local receive timestamp".to_string())?;
    let trade_time = utc_from_micros(exchange_trade)?;
    let event_time = utc_from_micros(exchange_event)?;
    let received_at = utc_from_micros(local_receive)?;
    Ok((trade_time, event_time, received_at))
}

struct LobMetrics {
    spread_bps: Decimal,
    obi_5: Decimal,
    bid_volume_5: Decimal,
    ask_volume_5: Decimal,
}

fn lob_metrics(snapshot: &MarketSnapshot) -> Option<LobMetrics> {
    let best_bid = snapshot.bids.first()?.price.0;
    let best_ask = snapshot.asks.first()?.price.0;
    if best_bid <= Decimal::ZERO || best_ask <= best_bid {
        return None;
    }
    let mid_price = (best_bid + best_ask) / Decimal::from(2);
    let volume = |levels: &[adapter_binance_data::BookLevel], depth: usize| {
        levels
            .iter()
            .take(depth)
            .map(|level| level.quantity.0)
            .sum::<Decimal>()
    };
    let bid_volume_5 = volume(&snapshot.bids, 5);
    let ask_volume_5 = volume(&snapshot.asks, 5);
    let total = bid_volume_5 + ask_volume_5;
    let obi_5 = if total.is_zero() {
        Decimal::ZERO
    } else {
        (bid_volume_5 - ask_volume_5) / total
    };
    Some(LobMetrics {
        spread_bps: (best_ask - best_bid) / mid_price * Decimal::from(10_000),
        obi_5,
        bid_volume_5,
        ask_volume_5,
    })
}

#[expect(
    clippy::disallowed_methods,
    reason = "live Polymarket recorder stamps Binance unavailable spot tick with wall clock"
)]
fn unavailable_spot_ticks(tx: &broadcast::Sender<MarketUpdate>, symbols: &[String]) -> bool {
    let ts = Utc::now();
    symbols.iter().all(|symbol| {
        tx.send(MarketUpdate::SpotPrice {
            symbol: Arc::from(symbol.as_str()),
            price: Decimal::ZERO,
            ts,
        })
        .is_ok()
    })
}

pub(crate) fn market_updates_from_canonical_trade(
    trade: &Trade,
) -> Option<(MarketUpdate, DateTime<Utc>)> {
    let (trade_time, _event_time, received_at) = trade_times(trade).ok()?;
    let update = if let Some(metadata) = trade.aggregate.as_ref() {
        MarketUpdate::AggTrade {
            symbol: Arc::from(trade.symbol.as_str()),
            agg_trade_id: metadata.aggregate_trade_id,
            price: trade.price.0,
            quantity: trade.quantity.0,
            is_buyer_maker: metadata.is_buyer_maker,
            ts: trade_time,
        }
    } else {
        MarketUpdate::SpotPrice {
            symbol: Arc::from(trade.symbol.as_str()),
            price: trade.price.0,
            ts: trade_time,
        }
    };
    Some((update, received_at))
}

pub(crate) fn market_updates_from_canonical_book(
    snapshot: &MarketSnapshot,
) -> Option<Vec<MarketUpdate>> {
    snapshot.timestamps.local_receive?;
    let timestamp = utc_from_micros(snapshot.timestamp).ok()?;
    let Some(metrics) = lob_metrics(snapshot) else {
        return Some(Vec::new());
    };
    Some(l2_updates_from_depth_totals(
        snapshot.symbol.as_str(),
        metrics.obi_5.to_f64().unwrap_or_default(),
        metrics.spread_bps.round_dp(0).to_u32().unwrap_or(u32::MAX),
        metrics.bid_volume_5,
        metrics.ask_volume_5,
        timestamp,
    ))
}

/// Spawn the canonical Binance Spot tick and depth collector feeding `tx`.
pub fn spawn_binance_tick_feed(
    tx: Arc<broadcast::Sender<MarketUpdate>>,
    reference_prices: ReferencePriceRegistry,
    symbols: Vec<String>,
    depth_levels: usize,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let symbols = symbols
            .into_iter()
            .map(|symbol| symbol.trim().to_ascii_uppercase())
            .filter(|symbol| !symbol.is_empty())
            .collect::<Vec<_>>();
        if symbols.is_empty() {
            warn!("Canonical Binance direct feed has no configured symbols");
            return;
        }
        let adapter = match BinanceMarketKind::Spot
            .stream()
            .with_depth_levels(depth_levels)
        {
            Ok(adapter) => adapter.with_trade_streams(BinanceTradeStreams::Both),
            Err(error) => {
                error!(%error, depth_levels, "Canonical Binance direct feed depth configuration rejected");
                let _ = unavailable_spot_ticks(&tx, &symbols);
                return;
            }
        };
        let mut stream = match adapter
            .subscribe_tracked(symbols.iter().map(Symbol::new).collect())
            .await
        {
            Ok(stream) => stream,
            Err(error) => {
                error!(%error, "Canonical Binance direct feed subscription failed");
                let _ = unavailable_spot_ticks(&tx, &symbols);
                return;
            }
        };
        let mut books = HashMap::<String, BinanceBook>::new();
        while let Some(result) = stream.next().await {
            match result {
                Ok(tracked) => match &tracked.event {
                    MarketEvent::Trade(trade) => {
                        let Some((update, received_at)) =
                            market_updates_from_canonical_trade(trade)
                        else {
                            warn!(
                                symbol = %trade.symbol,
                                "Canonical Binance trade omitted a proven exchange/local clock"
                            );
                            continue;
                        };
                        if let MarketUpdate::SpotPrice { symbol, price, ts } = &update {
                            upsert_reference_price(
                                &reference_prices,
                                ReferencePriceSnapshot {
                                    key: ReferencePriceKey {
                                        source: ReferencePriceSource::Binance,
                                        symbol: market_symbol_to_binance_symbol(symbol),
                                    },
                                    asset_class: ReferenceAssetClass::Crypto,
                                    value: *price,
                                    full_accuracy_value: None,
                                    source_timestamp: *ts,
                                    received_at,
                                    is_carried_forward: false,
                                },
                            )
                            .await;
                        }
                        if tx.send(update).is_err() {
                            return;
                        }
                    }
                    MarketEvent::Snapshot(_) | MarketEvent::Update(_) => {
                        let symbol = match &tracked.event {
                            MarketEvent::Snapshot(snapshot) => &snapshot.symbol,
                            MarketEvent::Update(update) => &update.symbol,
                            _ => continue,
                        };
                        let book = books.entry(symbol.as_str().to_string()).or_default();
                        match book.apply(&tracked.event) {
                            Ok(Some(snapshot)) => {
                                let Some(updates) = market_updates_from_canonical_book(&snapshot)
                                else {
                                    books.clear();
                                    warn!(
                                        symbol = %symbol,
                                        "Canonical Binance book omitted a proven local/source clock"
                                    );
                                    if !unavailable_spot_ticks(&tx, &symbols) {
                                        return;
                                    }
                                    continue;
                                };
                                for update in updates {
                                    if tx.send(update).is_err() {
                                        return;
                                    }
                                }
                            }
                            Ok(None) => {}
                            Err(error) => {
                                books.clear();
                                warn!(%error, "Canonical Binance book projection rejected event");
                            }
                        }
                    }
                    MarketEvent::Disconnect { .. } => {
                        books.clear();
                        if !unavailable_spot_ticks(&tx, &symbols) {
                            return;
                        }
                    }
                    _ => {}
                },
                Err(error) => {
                    books.clear();
                    warn!(%error, "Canonical Binance direct feed rejected frame");
                    if !unavailable_spot_ticks(&tx, &symbols) {
                        return;
                    }
                }
            }
        }
    })
}
