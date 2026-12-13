//! Zero-`unsafe` Simple Binary Encoding (SBE) decoder for Binance Spot Market Data Streams.
//!
//! Implements the official Binance `stream_1_0.xml` schema (`package="spot_stream"`,
//! `schemaId=1`, `version=0`, `byteOrder="littleEndian"`):
//! - Template `10000`: `TradesStreamEvent` (`<symbol>@trade`)
//! - Template `10001`: `BestBidAskStreamEvent` (`<symbol>@bestBidAsk`)
//! - Template `10002`: `DepthSnapshotStreamEvent` (`<symbol>@depth20`)
//! - Template `10003`: `DepthDiffStreamEvent` (`<symbol>@depth`)
//!
//! All timestamps on Binance SBE streams are already in UTC microseconds (`utcTimestampUs`).
//! All decimal fields are encoded as `(mantissa64: i64, exponent8: i8)` so decoding uses
//! integer scaling (`Decimal::from_i128_with_scale`) with zero JSON tokenization and zero
//! string parsing.

#![forbid(unsafe_code)]

use hft_core::{
    ExchangeEventTimestamp, ExchangeTradeTimestamp, HftError, HftResult, LocalReceiveTimestamp,
    MarketDataTimestamps, Price, Quantity, Side, Symbol, Timestamp, VenueId,
};
use ports::events::{BookLevel, BookUpdate, MarketEvent, MarketSnapshot, TopOfBook, Trade};
use rust_decimal::Decimal;
use tracing::warn;

/// Official Binance Spot SBE Market Data Streams endpoint (requires `X-MBX-APIKEY` Ed25519 header).
pub const WS_SPOT_SBE_BASE_URL: &str = "wss://stream-sbe.binance.com:9443/stream";

pub const SBE_STREAM_SCHEMA_ID: u16 = 1;
pub const SBE_STREAM_SCHEMA_VERSION: u16 = 0;
pub const SBE_MESSAGE_HEADER_LEN: usize = 8;

pub const TEMPLATE_TRADES_STREAM_EVENT: u16 = 10_000;
pub const TEMPLATE_BEST_BID_ASK_STREAM_EVENT: u16 = 10_001;
pub const TEMPLATE_DEPTH_SNAPSHOT_STREAM_EVENT: u16 = 10_002;
pub const TEMPLATE_DEPTH_DIFF_STREAM_EVENT: u16 = 10_003;

const TRADES_ROOT_BLOCK_MIN: usize = 18;
const TRADES_ENTRY_BLOCK_MIN: usize = 25;
const BEST_BID_ASK_ROOT_BLOCK_MIN: usize = 50;
const DEPTH_SNAPSHOT_ROOT_BLOCK_MIN: usize = 18;
const DEPTH_DIFF_ROOT_BLOCK_MIN: usize = 26;
const DEPTH_LEVEL_ENTRY_BLOCK_MIN: usize = 16;

/// Hard upper bound on repeating group entries per frame to fail closed against malformed/DoS frames.
const MAX_SBE_GROUP_ENTRIES: usize = 4_096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SbeMessageHeader {
    pub block_length: u16,
    pub template_id: u16,
    pub schema_id: u16,
    pub version: u16,
}

#[inline]
fn read_u8(bytes: &[u8], offset: usize) -> HftResult<u8> {
    bytes
        .get(offset)
        .copied()
        .ok_or_else(|| HftError::Parse(format!("Binance SBE frame truncated at offset {offset}")))
}

#[inline]
fn read_i8(bytes: &[u8], offset: usize) -> HftResult<i8> {
    Ok(read_u8(bytes, offset)? as i8)
}

#[inline]
fn read_u16_le(bytes: &[u8], offset: usize) -> HftResult<u16> {
    let slice = bytes.get(offset..offset + 2).ok_or_else(|| {
        HftError::Parse(format!("Binance SBE frame truncated at offset {offset}"))
    })?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

#[inline]
fn read_u32_le(bytes: &[u8], offset: usize) -> HftResult<u32> {
    let slice = bytes.get(offset..offset + 4).ok_or_else(|| {
        HftError::Parse(format!("Binance SBE frame truncated at offset {offset}"))
    })?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

#[inline]
fn read_i64_le(bytes: &[u8], offset: usize) -> HftResult<i64> {
    let slice = bytes.get(offset..offset + 8).ok_or_else(|| {
        HftError::Parse(format!("Binance SBE frame truncated at offset {offset}"))
    })?;
    Ok(i64::from_le_bytes([
        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
    ]))
}

#[inline]
fn non_negative_u64(value: i64, field: &str) -> HftResult<u64> {
    u64::try_from(value)
        .map_err(|_| HftError::Parse(format!("Binance SBE {field} cannot be negative: {value}")))
}

/// Converts an SBE `(mantissa64, exponent8)` pair into an exact `Decimal` with zero
/// string allocation and zero division.
#[inline]
pub fn sbe_decimal(mantissa: i64, exponent: i8) -> HftResult<Decimal> {
    if exponent <= 0 {
        let scale = u32::from(exponent.unsigned_abs());
        if scale > 28 {
            return Err(HftError::Parse(format!(
                "Binance SBE decimal exponent out of Decimal range: {exponent}"
            )));
        }
        Ok(Decimal::from_i128_with_scale(i128::from(mantissa), scale))
    } else {
        let exp = u32::from(exponent as u8);
        let factor = 10_i128.checked_pow(exp).ok_or_else(|| {
            HftError::Parse(format!(
                "Binance SBE positive exponent overflow: {exponent}"
            ))
        })?;
        let scaled = i128::from(mantissa).checked_mul(factor).ok_or_else(|| {
            HftError::Parse(format!(
                "Binance SBE mantissa overflow: {mantissa} * 10^{exponent}"
            ))
        })?;
        // `Decimal::from_i128_with_scale` panics above 96 bits; fail closed first.
        const MAX_DECIMAL_MANTISSA: u128 = (1_u128 << 96) - 1;
        if scaled.unsigned_abs() > MAX_DECIMAL_MANTISSA {
            return Err(HftError::Parse(format!(
                "Binance SBE value exceeds 96-bit Decimal: {mantissa} * 10^{exponent}"
            )));
        }
        Ok(Decimal::from_i128_with_scale(scaled, 0))
    }
}

/// Parses the 8-byte little-endian SBE `messageHeader`.
#[inline]
pub fn parse_sbe_header(bytes: &[u8]) -> HftResult<SbeMessageHeader> {
    if bytes.len() < SBE_MESSAGE_HEADER_LEN {
        return Err(HftError::Parse(format!(
            "Binance SBE frame shorter than 8-byte header ({} bytes)",
            bytes.len()
        )));
    }
    Ok(SbeMessageHeader {
        block_length: read_u16_le(bytes, 0)?,
        template_id: read_u16_le(bytes, 2)?,
        schema_id: read_u16_le(bytes, 4)?,
        version: read_u16_le(bytes, 6)?,
    })
}

#[inline]
fn read_var_string8_symbol(bytes: &[u8], offset: usize) -> HftResult<(Symbol, usize)> {
    let len = usize::from(read_u8(bytes, offset)?);
    if len == 0 {
        return Err(HftError::Parse(
            "Binance SBE trailing symbol is empty".to_string(),
        ));
    }
    let start = offset + 1;
    let end = start + len;
    let raw = bytes
        .get(start..end)
        .ok_or_else(|| HftError::Parse("Binance SBE trailing symbol truncated".to_string()))?;
    let symbol_str = std::str::from_utf8(raw)
        .map_err(|e| HftError::Parse(format!("Binance SBE symbol is not valid UTF-8: {e}")))?;
    Ok((Symbol::new(symbol_str), end))
}

fn read_depth_group16(
    bytes: &[u8],
    offset: usize,
    price_exp: i8,
    qty_exp: i8,
) -> HftResult<(Vec<BookLevel>, usize)> {
    let block_len = usize::from(read_u16_le(bytes, offset)?);
    let num_in_group = usize::from(read_u16_le(bytes, offset + 2)?);
    if block_len < DEPTH_LEVEL_ENTRY_BLOCK_MIN {
        return Err(HftError::Parse(format!(
            "Binance SBE depth group blockLength {block_len} < {DEPTH_LEVEL_ENTRY_BLOCK_MIN}"
        )));
    }
    if num_in_group > MAX_SBE_GROUP_ENTRIES {
        return Err(HftError::Parse(format!(
            "Binance SBE depth group count {num_in_group} exceeds limit {MAX_SBE_GROUP_ENTRIES}"
        )));
    }
    let group_start = offset + 4;
    let total_bytes = block_len.checked_mul(num_in_group).ok_or_else(|| {
        HftError::Parse("Binance SBE depth group byte length overflow".to_string())
    })?;
    let group_end = group_start
        .checked_add(total_bytes)
        .filter(|&end| end <= bytes.len())
        .ok_or_else(|| HftError::Parse("Binance SBE depth group truncated".to_string()))?;

    let mut levels = Vec::with_capacity(num_in_group);
    let mut cursor = group_start;
    for _ in 0..num_in_group {
        let price_m = read_i64_le(bytes, cursor)?;
        let qty_m = read_i64_le(bytes, cursor + 8)?;
        let price = Price(sbe_decimal(price_m, price_exp)?);
        let quantity = Quantity(sbe_decimal(qty_m, qty_exp)?);
        if price <= Price::zero() || quantity < Quantity::zero() {
            return Err(HftError::Parse(format!(
                "Binance SBE book level is invalid price={price} quantity={quantity}"
            )));
        }
        levels.push(BookLevel { price, quantity });
        cursor += block_len;
    }
    Ok((levels, group_end))
}

/// Decodes one binary Binance SBE market-data frame into `out`, failing closed on
/// malformed headers, unsupported schema/template IDs, truncation, or invalid prices.
pub fn decode_sbe_frame_into(
    bytes: &[u8],
    source_venue: VenueId,
    local_receive_us: Option<Timestamp>,
    out: &mut Vec<MarketEvent>,
) -> HftResult<()> {
    let header = parse_sbe_header(bytes)?;
    if header.schema_id != SBE_STREAM_SCHEMA_ID {
        return Err(HftError::Parse(format!(
            "Binance SBE unsupported schemaId {} (expected {})",
            header.schema_id, SBE_STREAM_SCHEMA_ID
        )));
    }
    let root_start = SBE_MESSAGE_HEADER_LEN;
    let block_len = usize::from(header.block_length);
    let after_root = root_start
        .checked_add(block_len)
        .filter(|&end| end <= bytes.len())
        .ok_or_else(|| {
            HftError::Parse(format!(
                "Binance SBE root blockLength {} exceeds frame length {}",
                block_len,
                bytes.len()
            ))
        })?;
    let local_receive = local_receive_us.map(LocalReceiveTimestamp::new);

    match header.template_id {
        TEMPLATE_BEST_BID_ASK_STREAM_EVENT => {
            if block_len < BEST_BID_ASK_ROOT_BLOCK_MIN {
                return Err(HftError::Parse(format!(
                    "Binance SBE BestBidAsk blockLength {block_len} < {BEST_BID_ASK_ROOT_BLOCK_MIN}"
                )));
            }
            let event_time_us = non_negative_u64(read_i64_le(bytes, root_start)?, "eventTime")?;
            let book_update_id =
                non_negative_u64(read_i64_le(bytes, root_start + 8)?, "bookUpdateId")?;
            let price_exp = read_i8(bytes, root_start + 16)?;
            let qty_exp = read_i8(bytes, root_start + 17)?;
            let bid_price = Price(sbe_decimal(
                read_i64_le(bytes, root_start + 18)?,
                price_exp,
            )?);
            let bid_qty = Quantity(sbe_decimal(read_i64_le(bytes, root_start + 26)?, qty_exp)?);
            let ask_price = Price(sbe_decimal(
                read_i64_le(bytes, root_start + 34)?,
                price_exp,
            )?);
            let ask_qty = Quantity(sbe_decimal(read_i64_le(bytes, root_start + 42)?, qty_exp)?);
            if bid_price <= Price::zero()
                || bid_qty <= Quantity::zero()
                || ask_price <= Price::zero()
                || ask_qty <= Quantity::zero()
            {
                return Err(HftError::Parse(format!(
                    "Binance SBE bestBidAsk level must be positive bid=({bid_price},{bid_qty}) ask=({ask_price},{ask_qty})"
                )));
            }
            let (symbol, _) = read_var_string8_symbol(bytes, after_root)?;
            out.push(MarketEvent::Quote(TopOfBook {
                symbol,
                timestamp: event_time_us,
                sequence: book_update_id,
                bid: BookLevel {
                    price: bid_price,
                    quantity: bid_qty,
                },
                ask: BookLevel {
                    price: ask_price,
                    quantity: ask_qty,
                },
                source_venue: Some(source_venue),
                timestamps: MarketDataTimestamps {
                    exchange_event: Some(ExchangeEventTimestamp::new(event_time_us)),
                    exchange_trade: None,
                    exchange_publish: Some(ExchangeEventTimestamp::new(event_time_us)),
                    local_receive,
                },
            }));
            Ok(())
        }

        TEMPLATE_DEPTH_SNAPSHOT_STREAM_EVENT => {
            if block_len < DEPTH_SNAPSHOT_ROOT_BLOCK_MIN {
                return Err(HftError::Parse(format!(
                    "Binance SBE DepthSnapshot blockLength {block_len} < {DEPTH_SNAPSHOT_ROOT_BLOCK_MIN}"
                )));
            }
            let event_time_us = non_negative_u64(read_i64_le(bytes, root_start)?, "eventTime")?;
            let book_update_id =
                non_negative_u64(read_i64_le(bytes, root_start + 8)?, "bookUpdateId")?;
            let price_exp = read_i8(bytes, root_start + 16)?;
            let qty_exp = read_i8(bytes, root_start + 17)?;
            let (bids, cursor) = read_depth_group16(bytes, after_root, price_exp, qty_exp)?;
            let (asks, cursor) = read_depth_group16(bytes, cursor, price_exp, qty_exp)?;
            let (symbol, _) = read_var_string8_symbol(bytes, cursor)?;
            out.push(MarketEvent::Snapshot(MarketSnapshot {
                symbol,
                timestamp: event_time_us,
                bids,
                asks,
                sequence: book_update_id,
                source_venue: Some(source_venue),
                timestamps: MarketDataTimestamps {
                    exchange_event: Some(ExchangeEventTimestamp::new(event_time_us)),
                    exchange_trade: None,
                    exchange_publish: Some(ExchangeEventTimestamp::new(event_time_us)),
                    local_receive,
                },
                provider_identity: None,
                is_synthetic: false,
            }));
            Ok(())
        }

        TEMPLATE_DEPTH_DIFF_STREAM_EVENT => {
            if block_len < DEPTH_DIFF_ROOT_BLOCK_MIN {
                return Err(HftError::Parse(format!(
                    "Binance SBE DepthDiff blockLength {block_len} < {DEPTH_DIFF_ROOT_BLOCK_MIN}"
                )));
            }
            let event_time_us = non_negative_u64(read_i64_le(bytes, root_start)?, "eventTime")?;
            let first_update_id =
                non_negative_u64(read_i64_le(bytes, root_start + 8)?, "firstBookUpdateId")?;
            let last_update_id =
                non_negative_u64(read_i64_le(bytes, root_start + 16)?, "lastBookUpdateId")?;
            if last_update_id < first_update_id {
                return Err(HftError::Parse(format!(
                    "Binance SBE DepthDiff inverted sequence range {first_update_id}..{last_update_id}"
                )));
            }
            let price_exp = read_i8(bytes, root_start + 24)?;
            let qty_exp = read_i8(bytes, root_start + 25)?;
            let (bids, cursor) = read_depth_group16(bytes, after_root, price_exp, qty_exp)?;
            let (asks, cursor) = read_depth_group16(bytes, cursor, price_exp, qty_exp)?;
            let (symbol, _) = read_var_string8_symbol(bytes, cursor)?;
            out.push(MarketEvent::Update(BookUpdate {
                symbol,
                source_venue: Some(source_venue),
                timestamp: event_time_us,
                bids,
                asks,
                first_sequence: Some(first_update_id),
                sequence: last_update_id,
                is_snapshot: false,
                timestamps: MarketDataTimestamps {
                    exchange_event: Some(ExchangeEventTimestamp::new(event_time_us)),
                    exchange_trade: None,
                    exchange_publish: Some(ExchangeEventTimestamp::new(event_time_us)),
                    local_receive,
                },
                is_synthetic: false,
            }));
            Ok(())
        }

        TEMPLATE_TRADES_STREAM_EVENT => {
            if block_len < TRADES_ROOT_BLOCK_MIN {
                return Err(HftError::Parse(format!(
                    "Binance SBE Trades blockLength {block_len} < {TRADES_ROOT_BLOCK_MIN}"
                )));
            }
            let event_time_us = non_negative_u64(read_i64_le(bytes, root_start)?, "eventTime")?;
            let transact_time_us =
                non_negative_u64(read_i64_le(bytes, root_start + 8)?, "transactTime")?;
            let price_exp = read_i8(bytes, root_start + 16)?;
            let qty_exp = read_i8(bytes, root_start + 17)?;

            let group_block_len = usize::from(read_u16_le(bytes, after_root)?);
            let num_in_group =
                usize::try_from(read_u32_le(bytes, after_root + 2)?).map_err(|_| {
                    HftError::Parse("Binance SBE trades group count overflow".to_string())
                })?;
            if group_block_len < TRADES_ENTRY_BLOCK_MIN {
                return Err(HftError::Parse(format!(
                    "Binance SBE trades group blockLength {group_block_len} < {TRADES_ENTRY_BLOCK_MIN}"
                )));
            }
            if num_in_group > MAX_SBE_GROUP_ENTRIES {
                return Err(HftError::Parse(format!(
                    "Binance SBE trades group count {num_in_group} exceeds limit {MAX_SBE_GROUP_ENTRIES}"
                )));
            }
            let group_start = after_root + 6;
            let total_bytes = group_block_len.checked_mul(num_in_group).ok_or_else(|| {
                HftError::Parse("Binance SBE trades group length overflow".into())
            })?;
            let group_end = group_start
                .checked_add(total_bytes)
                .filter(|&end| end <= bytes.len())
                .ok_or_else(|| HftError::Parse("Binance SBE trades group truncated".into()))?;
            let (symbol, _) = read_var_string8_symbol(bytes, group_end)?;

            let start_len = out.len();
            out.reserve(num_in_group);
            let mut cursor = group_start;
            for _ in 0..num_in_group {
                let decoded_entry = (|| -> HftResult<(u64, Price, Quantity, Side)> {
                    let trade_id = non_negative_u64(read_i64_le(bytes, cursor)?, "trade.id")?;
                    let price = Price(sbe_decimal(read_i64_le(bytes, cursor + 8)?, price_exp)?);
                    let quantity =
                        Quantity(sbe_decimal(read_i64_le(bytes, cursor + 16)?, qty_exp)?);
                    let side = match read_u8(bytes, cursor + 24)? {
                        0 => Side::Buy,
                        1 => Side::Sell,
                        other => {
                            return Err(HftError::Parse(format!(
                                "Binance SBE trade invalid isBuyerMaker boolEnum: {other}"
                            )))
                        }
                    };
                    Ok((trade_id, price, quantity, side))
                })();
                let (trade_id, price, quantity, side) = match decoded_entry {
                    Ok(values) => values,
                    Err(error) => {
                        out.truncate(start_len);
                        return Err(error);
                    }
                };
                cursor += group_block_len;
                if price <= Price::zero() || quantity <= Quantity::zero() {
                    warn!(
                        symbol = %symbol,
                        %price,
                        %quantity,
                        "dropping dirty Binance SBE trade print"
                    );
                    continue;
                }
                out.push(MarketEvent::Trade(Trade {
                    symbol: symbol.clone(),
                    timestamp: transact_time_us,
                    price,
                    quantity,
                    side,
                    trade_id: trade_id.to_string(),
                    source_venue: Some(source_venue),
                    timestamps: MarketDataTimestamps {
                        exchange_event: Some(ExchangeEventTimestamp::new(transact_time_us)),
                        exchange_trade: Some(ExchangeTradeTimestamp::new(transact_time_us)),
                        exchange_publish: Some(ExchangeEventTimestamp::new(event_time_us)),
                        local_receive,
                    },
                    aggregate: None,
                }));
            }
            Ok(())
        }

        unknown => Err(HftError::Parse(format!(
            "Binance SBE unsupported templateId {unknown}"
        ))),
    }
}

/// Convenience wrapper decoding one binary Binance SBE frame into a new `Vec<MarketEvent>`.
pub fn decode_sbe_frame(
    bytes: &[u8],
    source_venue: VenueId,
    local_receive_us: Option<Timestamp>,
) -> HftResult<Vec<MarketEvent>> {
    let mut out = Vec::with_capacity(1);
    decode_sbe_frame_into(bytes, source_venue, local_receive_us, &mut out)?;
    Ok(out)
}

/// Deterministic `stream_1_0.xml` SBE binary frame encoders for integration tests and benchmarks.
pub mod wire_codec {
    use super::*;

    fn push_header(buf: &mut Vec<u8>, block_length: u16, template_id: u16) {
        buf.extend_from_slice(&block_length.to_le_bytes());
        buf.extend_from_slice(&template_id.to_le_bytes());
        buf.extend_from_slice(&SBE_STREAM_SCHEMA_ID.to_le_bytes());
        buf.extend_from_slice(&SBE_STREAM_SCHEMA_VERSION.to_le_bytes());
    }

    fn push_var_string8(buf: &mut Vec<u8>, s: &str) {
        assert!(
            s.len() <= u8::MAX as usize,
            "varString8 symbol exceeds 255 bytes"
        );
        buf.push(s.len() as u8);
        buf.extend_from_slice(s.as_bytes());
    }

    pub struct BestBidAskSbeFrame<'a> {
        pub event_time_us: i64,
        pub book_update_id: i64,
        pub price_exp: i8,
        pub qty_exp: i8,
        pub bid_price_m: i64,
        pub bid_qty_m: i64,
        pub ask_price_m: i64,
        pub ask_qty_m: i64,
        pub symbol: &'a str,
    }

    pub fn encode_best_bid_ask(frame: &BestBidAskSbeFrame<'_>) -> Vec<u8> {
        let mut buf = Vec::with_capacity(SBE_MESSAGE_HEADER_LEN + 50 + 1 + frame.symbol.len());
        push_header(&mut buf, 50, TEMPLATE_BEST_BID_ASK_STREAM_EVENT);
        buf.extend_from_slice(&frame.event_time_us.to_le_bytes());
        buf.extend_from_slice(&frame.book_update_id.to_le_bytes());
        buf.push(frame.price_exp as u8);
        buf.push(frame.qty_exp as u8);
        buf.extend_from_slice(&frame.bid_price_m.to_le_bytes());
        buf.extend_from_slice(&frame.bid_qty_m.to_le_bytes());
        buf.extend_from_slice(&frame.ask_price_m.to_le_bytes());
        buf.extend_from_slice(&frame.ask_qty_m.to_le_bytes());
        push_var_string8(&mut buf, frame.symbol);
        buf
    }

    pub fn encode_depth_snapshot(
        event_time_us: i64,
        book_update_id: i64,
        price_exp: i8,
        qty_exp: i8,
        bids: &[(i64, i64)],
        asks: &[(i64, i64)],
        symbol: &str,
    ) -> Vec<u8> {
        let mut buf = Vec::with_capacity(
            SBE_MESSAGE_HEADER_LEN + 18 + 8 + (bids.len() + asks.len()) * 16 + 1 + symbol.len(),
        );
        push_header(&mut buf, 18, TEMPLATE_DEPTH_SNAPSHOT_STREAM_EVENT);
        buf.extend_from_slice(&event_time_us.to_le_bytes());
        buf.extend_from_slice(&book_update_id.to_le_bytes());
        buf.push(price_exp as u8);
        buf.push(qty_exp as u8);
        buf.extend_from_slice(&16_u16.to_le_bytes());
        buf.extend_from_slice(&(bids.len() as u16).to_le_bytes());
        for &(p, q) in bids {
            buf.extend_from_slice(&p.to_le_bytes());
            buf.extend_from_slice(&q.to_le_bytes());
        }
        buf.extend_from_slice(&16_u16.to_le_bytes());
        buf.extend_from_slice(&(asks.len() as u16).to_le_bytes());
        for &(p, q) in asks {
            buf.extend_from_slice(&p.to_le_bytes());
            buf.extend_from_slice(&q.to_le_bytes());
        }
        push_var_string8(&mut buf, symbol);
        buf
    }

    pub struct DepthDiffSbeFrame<'a> {
        pub event_time_us: i64,
        pub first_update_id: i64,
        pub last_update_id: i64,
        pub price_exp: i8,
        pub qty_exp: i8,
        pub bids: &'a [(i64, i64)],
        pub asks: &'a [(i64, i64)],
        pub symbol: &'a str,
    }

    pub fn encode_depth_diff(frame: &DepthDiffSbeFrame<'_>) -> Vec<u8> {
        let mut buf = Vec::with_capacity(
            SBE_MESSAGE_HEADER_LEN
                + 26
                + 8
                + (frame.bids.len() + frame.asks.len()) * 16
                + 1
                + frame.symbol.len(),
        );
        push_header(&mut buf, 26, TEMPLATE_DEPTH_DIFF_STREAM_EVENT);
        buf.extend_from_slice(&frame.event_time_us.to_le_bytes());
        buf.extend_from_slice(&frame.first_update_id.to_le_bytes());
        buf.extend_from_slice(&frame.last_update_id.to_le_bytes());
        buf.push(frame.price_exp as u8);
        buf.push(frame.qty_exp as u8);
        buf.extend_from_slice(&16_u16.to_le_bytes());
        buf.extend_from_slice(&(frame.bids.len() as u16).to_le_bytes());
        for &(p, q) in frame.bids {
            buf.extend_from_slice(&p.to_le_bytes());
            buf.extend_from_slice(&q.to_le_bytes());
        }
        buf.extend_from_slice(&16_u16.to_le_bytes());
        buf.extend_from_slice(&(frame.asks.len() as u16).to_le_bytes());
        for &(p, q) in frame.asks {
            buf.extend_from_slice(&p.to_le_bytes());
            buf.extend_from_slice(&q.to_le_bytes());
        }
        push_var_string8(&mut buf, frame.symbol);
        buf
    }

    pub fn encode_trades(
        event_time_us: i64,
        transact_time_us: i64,
        price_exp: i8,
        qty_exp: i8,
        trades: &[(i64, i64, i64, bool)],
        symbol: &str,
    ) -> Vec<u8> {
        let mut buf = Vec::with_capacity(
            SBE_MESSAGE_HEADER_LEN + 18 + 6 + trades.len() * 25 + 1 + symbol.len(),
        );
        push_header(&mut buf, 18, TEMPLATE_TRADES_STREAM_EVENT);
        buf.extend_from_slice(&event_time_us.to_le_bytes());
        buf.extend_from_slice(&transact_time_us.to_le_bytes());
        buf.push(price_exp as u8);
        buf.push(qty_exp as u8);
        buf.extend_from_slice(&25_u16.to_le_bytes());
        buf.extend_from_slice(&(trades.len() as u32).to_le_bytes());
        for &(id, price_m, qty_m, is_buyer_maker) in trades {
            buf.extend_from_slice(&id.to_le_bytes());
            buf.extend_from_slice(&price_m.to_le_bytes());
            buf.extend_from_slice(&qty_m.to_le_bytes());
            buf.push(u8::from(is_buyer_maker));
        }
        push_var_string8(&mut buf, symbol);
        buf
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    fn dec(s: &str) -> Decimal {
        Decimal::from_str(s).unwrap()
    }

    #[test]
    fn decodes_all_four_stream_1_0_templates_with_exact_decimal_and_microsecond_timestamps() {
        let bba = wire_codec::encode_best_bid_ask(&wire_codec::BestBidAskSbeFrame {
            event_time_us: 1_721_810_005_123_456,
            book_update_id: 400_900_217,
            price_exp: -2,
            qty_exp: -5,
            bid_price_m: 6_718_810,
            bid_qty_m: 3_121_000,
            ask_price_m: 6_718_820,
            ask_qty_m: 4_066_000,
            symbol: "BTCUSDT",
        });
        let events = decode_sbe_frame(&bba, VenueId::BINANCE, Some(1_721_810_005_123_900)).unwrap();
        assert_eq!(events.len(), 1);
        match &events[0] {
            MarketEvent::Quote(q) => {
                assert_eq!(q.symbol.as_str(), "BTCUSDT");
                assert_eq!(q.timestamp, 1_721_810_005_123_456);
                assert_eq!(q.sequence, 400_900_217);
                assert_eq!(q.bid.price.0, dec("67188.10"));
                assert_eq!(q.bid.quantity.0, dec("31.21000"));
                assert_eq!(q.ask.price.0, dec("67188.20"));
                assert_eq!(q.ask.quantity.0, dec("40.66000"));
                assert_eq!(
                    q.timestamps.local_receive,
                    Some(LocalReceiveTimestamp::new(1_721_810_005_123_900))
                );
            }
            other => panic!("expected Quote, got {other:?}"),
        }

        let snap = wire_codec::encode_depth_snapshot(
            1_721_810_005_200_000,
            500_001,
            -2,
            -3,
            &[(6_718_810, 125), (6_718_800, 250)],
            &[(6_718_820, 300), (6_718_830, 400)],
            "BTCUSDT",
        );
        let events = decode_sbe_frame(&snap, VenueId::BINANCE, None).unwrap();
        match &events[0] {
            MarketEvent::Snapshot(s) => {
                assert_eq!(s.symbol.as_str(), "BTCUSDT");
                assert_eq!(s.sequence, 500_001);
                assert_eq!(s.bids.len(), 2);
                assert_eq!(s.asks.len(), 2);
                assert_eq!(s.bids[0].price.0, dec("67188.10"));
                assert_eq!(s.bids[0].quantity.0, dec("0.125"));
                assert_eq!(s.asks[1].price.0, dec("67188.30"));
            }
            other => panic!("expected Snapshot, got {other:?}"),
        }

        let diff = wire_codec::encode_depth_diff(&wire_codec::DepthDiffSbeFrame {
            event_time_us: 1_721_810_005_300_000,
            first_update_id: 500_002,
            last_update_id: 500_004,
            price_exp: -2,
            qty_exp: -3,
            bids: &[(6_718_810, 0)],
            asks: &[(6_718_820, 555)],
            symbol: "BTCUSDT",
        });
        let events = decode_sbe_frame(&diff, VenueId::BINANCE, None).unwrap();
        match &events[0] {
            MarketEvent::Update(u) => {
                assert_eq!(u.first_sequence, Some(500_002));
                assert_eq!(u.sequence, 500_004);
                assert_eq!(u.bids[0].quantity.0, Decimal::ZERO);
                assert_eq!(u.asks[0].quantity.0, dec("0.555"));
            }
            other => panic!("expected Update, got {other:?}"),
        }

        // Batch of 3 trades including one dirty zero-qty print that must be filtered.
        let trades = wire_codec::encode_trades(
            1_721_810_005_400_100,
            1_721_810_005_400_000,
            -2,
            -4,
            &[
                (1001, 6_718_840, 213, false),
                (1002, 6_718_830, 0, true),
                (1003, 6_718_820, 500, true),
            ],
            "BTCUSDT",
        );
        let events = decode_sbe_frame(&trades, VenueId::BINANCE, None).unwrap();
        assert_eq!(events.len(), 2);
        match (&events[0], &events[1]) {
            (MarketEvent::Trade(t1), MarketEvent::Trade(t2)) => {
                assert_eq!(t1.trade_id, "1001");
                assert_eq!(t1.side, Side::Buy);
                assert_eq!(t1.price.0, dec("67188.40"));
                assert_eq!(t1.quantity.0, dec("0.0213"));
                assert_eq!(t1.timestamp, 1_721_810_005_400_000);
                assert_eq!(t2.trade_id, "1003");
                assert_eq!(t2.side, Side::Sell);
            }
            other => panic!("expected two Trades, got {other:?}"),
        }
    }

    #[test]
    fn fails_closed_on_bad_schema_unknown_template_truncation_and_positive_exponent_overflow() {
        assert!(decode_sbe_frame(&[0u8; 4], VenueId::BINANCE, None).is_err());

        let sample = wire_codec::BestBidAskSbeFrame {
            event_time_us: 1_000,
            book_update_id: 1,
            price_exp: -2,
            qty_exp: -2,
            bid_price_m: 100,
            bid_qty_m: 10,
            ask_price_m: 101,
            ask_qty_m: 10,
            symbol: "BTCUSDT",
        };
        let mut bad_schema = wire_codec::encode_best_bid_ask(&sample);
        bad_schema[4..6].copy_from_slice(&99_u16.to_le_bytes());
        assert!(decode_sbe_frame(&bad_schema, VenueId::BINANCE, None).is_err());

        let mut bad_template = wire_codec::encode_best_bid_ask(&sample);
        bad_template[2..4].copy_from_slice(&19_999_u16.to_le_bytes());
        assert!(decode_sbe_frame(&bad_template, VenueId::BINANCE, None).is_err());

        let truncated = &bad_template[..30];
        assert!(decode_sbe_frame(truncated, VenueId::BINANCE, None).is_err());

        // Forward-compatible larger root blockLength skips unknown trailing root bytes cleanly.
        let mut extended = Vec::new();
        extended.extend_from_slice(&58_u16.to_le_bytes()); // +8 future root bytes
        extended.extend_from_slice(&TEMPLATE_BEST_BID_ASK_STREAM_EVENT.to_le_bytes());
        extended.extend_from_slice(&SBE_STREAM_SCHEMA_ID.to_le_bytes());
        extended.extend_from_slice(&1_u16.to_le_bytes());
        extended.extend_from_slice(&1_700_000_000_000_000_i64.to_le_bytes());
        extended.extend_from_slice(&42_i64.to_le_bytes());
        extended.push((-1_i8) as u8);
        extended.push(1_i8 as u8); // positive exponent (+1 => * 10)
        extended.extend_from_slice(&500_000_i64.to_le_bytes());
        extended.extend_from_slice(&2_i64.to_le_bytes());
        extended.extend_from_slice(&500_010_i64.to_le_bytes());
        extended.extend_from_slice(&3_i64.to_le_bytes());
        extended.extend_from_slice(&[0u8; 8]); // unknown future root padding
        extended.push(7);
        extended.extend_from_slice(b"ETHUSDT");
        let events = decode_sbe_frame(&extended, VenueId::BINANCE, None).unwrap();
        match &events[0] {
            MarketEvent::Quote(q) => {
                assert_eq!(q.symbol.as_str(), "ETHUSDT");
                assert_eq!(q.bid.price.0, dec("50000.0"));
                assert_eq!(q.bid.quantity.0, dec("20"));
                assert_eq!(q.ask.quantity.0, dec("30"));
            }
            other => panic!("expected Quote, got {other:?}"),
        }

        // Exponent and 96-bit Decimal mantissa overflow fail closed without panicking.
        assert!(sbe_decimal(1, -29).is_err());
        assert!(sbe_decimal(i64::MAX, 12).is_err());
        assert!(sbe_decimal(i64::MAX, 20).is_err());
    }
}
