//! Check immutable bytes before decoding. The existing decoder enforces the
//! exclusive cutoff on receive, event, publication and trade timestamps.

use std::fs::File;
use std::io::Read;
use std::path::Path;

use flate2::bufread::GzDecoder;
use hft_core::{RoundingMode, Symbol, VenueId};
use ports::MarketEvent;
use runtime::replay::{load_wire_tape_from_bytes, LoadedWireTape, ReplayConfig};
use rust_decimal::Decimal;
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::{Request, Result};

const MAX_BYTES: u64 = 64 * 1024 * 1024;
const MAX_FRAMES: usize = 100_000;

fn bounded(reader: impl Read, limit: u64) -> Result<Vec<u8>> {
    let mut data = Vec::new();
    reader.take(limit + 1).read_to_end(&mut data)?;
    if data.len() as u64 > limit || data.is_empty() {
        return Err("empty or oversized input".into());
    }
    Ok(data)
}

pub(super) fn read(path: &Path, limit: u64) -> Result<Vec<u8>> {
    if !path.symlink_metadata()?.file_type().is_file() {
        return Err("input must be a regular file".into());
    }
    bounded(File::open(path)?, limit)
}

// The native decoder normalizes venue payloads to book events and discards
// the subscription name. Read just that header during the size preflight.
#[derive(Deserialize)]
struct Header<'a> {
    stream: &'a str,
    #[serde(borrow)]
    event: Envelope<'a>,
}

#[derive(Deserialize)]
struct Envelope<'a> {
    #[serde(borrow)]
    d: Subscription<'a>,
}

#[derive(Deserialize)]
struct Subscription<'a> {
    #[serde(borrow)]
    topic: Option<&'a str>,
    #[serde(borrow)]
    stream: Option<&'a str>,
}

fn validate_headers(bytes: &[u8], venue: VenueId, symbol: &str) -> Result<()> {
    let mut subscription = None;
    for (index, line) in bytes
        .split(|b| *b == b'\n')
        .filter(|l| !l.is_empty())
        .enumerate()
    {
        if index >= MAX_FRAMES || line.len() > 1024 * 1024 {
            return Err("too many frames or oversized packet".into());
        }
        let header: Header<'_> = serde_json::from_slice(line).map_err(|_| "invalid wire header")?;
        let d = header.event.d;
        let key = (header.stream, d.topic, d.stream);
        if let Some(first) = subscription {
            if first != key {
                return Err("mixed depth subscriptions".into());
            }
            continue;
        }
        let valid = match (venue, d.topic, d.stream) {
            (VenueId::BYBIT_LINEAR, Some(topic), None) => header
                .stream
                .strip_prefix("bybit_ob")
                .is_some_and(|depth| topic == format!("orderbook.{depth}.{symbol}")),
            (VenueId::BINANCE_FUTURES, None, Some(stream))
                if header.stream == "binance_depth20" =>
            {
                stream.split_once('@').is_some_and(|(pair, feed)| {
                    pair.eq_ignore_ascii_case(symbol)
                        && matches!(
                            feed,
                            "depth20" | "depth20@100ms" | "depth20@250ms" | "depth20@500ms"
                        )
                })
            }
            _ => false,
        };
        if !valid {
            return Err("depth subscription does not match venue or symbol".into());
        }
        subscription = Some(key);
    }
    Ok(())
}

pub(super) fn load(path: &Path, req: &Request, cfg: &ReplayConfig) -> Result<LoadedWireTape> {
    let raw = read(path, MAX_BYTES)?;
    if req.tape_sha256 != hex::encode(Sha256::digest(&raw)) {
        return Err("tape SHA-256 mismatch".into());
    }
    let bytes = if raw.starts_with(&[0x1f, 0x8b]) {
        let mut gzip = GzDecoder::new(raw.as_slice());
        let plain = bounded(&mut gzip, MAX_BYTES)?;
        if !gzip.into_inner().is_empty() || plain.starts_with(&[0x1f, 0x8b]) {
            return Err("expected one gzip member containing NDJSON".into());
        }
        plain
    } else {
        raw
    };
    validate_headers(&bytes, cfg.venue, &req.symbol)?;
    let precision = cfg
        .instrument_precisions
        .get(&Symbol::new(req.symbol.clone()))
        .ok_or("missing instrument precision")?;
    let loaded =
        load_wire_tape_from_bytes(&bytes, cfg.venue, cfg.clock_source, cfg.max_allowed_ts_us)
            .map_err(|_| "invalid tape or timestamp outside split")?;
    if loaded.frames.is_empty() || loaded.stats.event_count > MAX_FRAMES as u64 {
        return Err("empty tape or too many decoded events".into());
    }
    // Replay advances from packet to packet and drains the final IOC deadline.
    // Neither path may trade past the native feed's silence deadline.
    let silence = cfg.engine_config.feed_validity.silence_limit_us;
    if cfg.simulator_config.submit_latency_ms * 1_000 > silence
        || loaded
            .frames
            .windows(2)
            .any(|pair| pair[1].recv_ts_us.saturating_sub(pair[0].recv_ts_us) > silence)
    {
        return Err("replay gap or latency exceeds feed silence limit".into());
    }
    for (i, frame) in loaded.frames.iter().enumerate() {
        if frame.recv_ts_us < req.from_us
            || frame.recv_ts_us != frame.replay_ts_us
            || frame.events.is_empty()
        {
            return Err("missing events, early or out-of-order receipt".into());
        }
        for event in &frame.events {
            let (symbol, venue, times, snapshot, bids, asks) = match event {
                MarketEvent::Snapshot(s) if !s.is_synthetic => (
                    &s.symbol,
                    s.source_venue,
                    &s.timestamps,
                    true,
                    &s.bids,
                    &s.asks,
                ),
                MarketEvent::Update(u) if !u.is_synthetic => (
                    &u.symbol,
                    u.source_venue,
                    &u.timestamps,
                    u.is_snapshot,
                    &u.bids,
                    &u.asks,
                ),
                _ => return Err("expected decoded book snapshot or update".into()),
            };
            if symbol.as_str() != req.symbol || venue != Some(cfg.venue) || (i == 0 && !snapshot) {
                return Err("tape instrument mismatch or missing initial snapshot".into());
            }
            if (snapshot && (bids.is_empty() || asks.is_empty()))
                || (bids.is_empty() && asks.is_empty())
            {
                return Err("empty depth data".into());
            }
            for level in bids.iter().chain(asks) {
                if level.price.0 <= Decimal::ZERO
                    || level.quantity.0 < Decimal::ZERO
                    || (snapshot && level.quantity.0.is_zero())
                {
                    return Err("invalid depth level".into());
                }
                precision.quantize_price(level.price.0, RoundingMode::Exact)?;
                precision.quantize_qty(level.quantity.0, RoundingMode::Exact)?;
            }
            if times.local_receive.map(|t| t.as_micros()) != Some(frame.recv_ts_us)
                || times.exchange_event.is_none()
                || [
                    times.exchange_event.map(|v| v.as_micros()),
                    times.exchange_publish.map(|v| v.as_micros()),
                    times.exchange_trade.map(|v| v.as_micros()),
                ]
                .into_iter()
                .flatten()
                .any(|t| t < req.from_us || t > frame.recv_ts_us)
            {
                return Err("missing, early or noncausal market clock".into());
            }
        }
    }
    Ok(loaded)
}
