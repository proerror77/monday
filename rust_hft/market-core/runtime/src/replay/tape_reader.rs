//! Wire-frame tape reader for Q-1 sanitized `.ndjson` and `.ndjson.gz` market tapes.
//!
//! Decodes every wire record exclusively through the live `adapter-bybit` and
//! `adapter-binance` parsers without duplicating venue JSON schemas.

#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Cursor};
use std::path::Path;

use adapter_binance_data::{parse_binance_ws_frame_with_recv_ts, BinanceWireDecoder};
use adapter_bybit_data::{parse_bybit_ws_message_with_recv_ts, BybitWireDecoder};
use flate2::read::GzDecoder;
use hft_core::{HftError, HftResult, Symbol, Timestamp, VenueId, VenueSymbol};
use ports::MarketEvent;
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::system_builder::ReplayClockSource;

#[derive(Debug, Deserialize)]
struct WireRecord {
    stream: String,
    event: WireEventEnvelope,
}

#[derive(Debug, Deserialize)]
struct WireEventEnvelope {
    r: u64,
    d: serde_json::Value,
}

/// One decoded wire frame preserving its exact packet boundary and monotonic
/// virtual replay timestamp.
#[derive(Debug, Clone)]
pub struct ReplayTapeFrame {
    pub stream: String,
    pub recv_ts_us: Timestamp,
    pub replay_ts_us: Timestamp,
    pub events: Vec<MarketEvent>,
}

/// Wire-level load counters captured while decoding a recorded tape.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TapeLoadStats {
    pub frame_count: u64,
    pub event_count: u64,
    pub min_event_ts_us: Timestamp,
    pub max_event_ts_us: Timestamp,
    pub crossed_frames: u64,
    pub gapped_frames: u64,
}

/// Decoded wire tape with its raw file SHA-256 digest and load statistics.
#[derive(Debug, Clone)]
pub struct LoadedWireTape {
    pub fixture_sha256: String,
    pub raw_bytes_len: usize,
    pub frames: Vec<ReplayTapeFrame>,
    pub stats: TapeLoadStats,
}

/// Read, hash, holdout-check, and decode a `.ndjson` or `.ndjson.gz` tape file.
pub fn load_wire_tape(
    path: impl AsRef<Path>,
    venue: VenueId,
    clock_source: ReplayClockSource,
    max_allowed_ts_us: Option<Timestamp>,
) -> HftResult<LoadedWireTape> {
    let raw_bytes = std::fs::read(path.as_ref()).map_err(|err| HftError::Generic {
        message: format!(
            "failed to read replay tape {}: {err}",
            path.as_ref().display()
        ),
    })?;
    load_wire_tape_from_bytes(&raw_bytes, venue, clock_source, max_allowed_ts_us)
}

/// Hash, holdout-check, and decode a `.ndjson` or `.ndjson.gz` tape from raw bytes.
pub fn load_wire_tape_from_bytes(
    raw_bytes: &[u8],
    venue: VenueId,
    clock_source: ReplayClockSource,
    max_allowed_ts_us: Option<Timestamp>,
) -> HftResult<LoadedWireTape> {
    let fixture_sha256 = hex::encode(Sha256::digest(raw_bytes));
    let is_gzip = raw_bytes.len() >= 2 && raw_bytes[0] == 0x1f && raw_bytes[1] == 0x8b;
    let reader: Box<dyn BufRead> = if is_gzip {
        Box::new(BufReader::new(GzDecoder::new(Cursor::new(raw_bytes))))
    } else {
        Box::new(BufReader::new(Cursor::new(raw_bytes)))
    };

    let bybit_venue = match venue {
        VenueId::BYBIT | VenueId::BYBIT_LINEAR => venue,
        _ => VenueId::BYBIT_LINEAR,
    };
    let binance_venue = match venue {
        VenueId::BINANCE | VenueId::BINANCE_FUTURES => venue,
        _ => VenueId::BINANCE_FUTURES,
    };
    let mut decode_state = WireDecodeState {
        binance_venue,
        bybit: BybitWireDecoder::new(bybit_venue),
        binance: BinanceWireDecoder::new(binance_venue),
        stats: TapeLoadStats::default(),
    };
    let mut per_symbol_last_ts: HashMap<VenueSymbol, Timestamp> = HashMap::new();
    let mut global_last_ts: Timestamp = 0;

    let mut frames = Vec::new();
    let mut line_buf = String::new();
    let mut line_no: usize = 0;

    let mut reader = reader;
    loop {
        line_buf.clear();
        let bytes_read = reader
            .read_line(&mut line_buf)
            .map_err(|err| HftError::Parse(format!("tape read error at line {line_no}: {err}")))?;
        if bytes_read == 0 {
            break;
        }
        line_no += 1;
        let trimmed = line_buf.trim();
        if trimmed.is_empty() {
            continue;
        }

        let record: WireRecord = serde_json::from_str(trimmed).map_err(|err| {
            HftError::Parse(format!("invalid wire record JSON at line {line_no}: {err}"))
        })?;
        let recv_ts_us = record.event.r.checked_mul(1_000).ok_or_else(|| {
            HftError::Parse(format!("receive timestamp overflow at line {line_no}"))
        })?;
        enforce_cutoff("receive", recv_ts_us, max_allowed_ts_us, line_no)?;

        let mut payload_bytes = serde_json::to_vec(&record.event.d).map_err(|err| {
            HftError::Serialization(format!(
                "failed to serialize wire payload at line {line_no}: {err}"
            ))
        })?;

        let events = decode_state.decode_stream_payload(
            &record.stream,
            &mut payload_bytes,
            recv_ts_us,
            line_no,
        )?;

        for event in &events {
            enforce_event_cutoff(event, max_allowed_ts_us, line_no)?;
        }

        let replay_ts_us = compute_monotonic_replay_ts(
            clock_source,
            venue,
            recv_ts_us,
            &events,
            &mut per_symbol_last_ts,
            &mut global_last_ts,
        );

        decode_state.stats.frame_count = decode_state.stats.frame_count.saturating_add(1);
        decode_state.stats.event_count = decode_state
            .stats
            .event_count
            .saturating_add(events.len() as u64);
        if decode_state.stats.frame_count == 1 || replay_ts_us < decode_state.stats.min_event_ts_us
        {
            decode_state.stats.min_event_ts_us = replay_ts_us;
        }
        if replay_ts_us > decode_state.stats.max_event_ts_us {
            decode_state.stats.max_event_ts_us = replay_ts_us;
        }

        frames.push(ReplayTapeFrame {
            stream: record.stream,
            recv_ts_us,
            replay_ts_us,
            events,
        });
    }

    Ok(LoadedWireTape {
        fixture_sha256,
        raw_bytes_len: raw_bytes.len(),
        frames,
        stats: decode_state.stats,
    })
}

struct WireDecodeState {
    binance_venue: VenueId,
    bybit: BybitWireDecoder,
    binance: BinanceWireDecoder,
    stats: TapeLoadStats,
}

impl WireDecodeState {
    fn decode_stream_payload(
        &mut self,
        stream: &str,
        payload_bytes: &mut [u8],
        recv_ts_us: Timestamp,
        line_no: usize,
    ) -> HftResult<Vec<MarketEvent>> {
        match stream {
            "bybit_ob200" | "bybit_ob1" | "bybit_ob50" | "bybit_ob500" | "bybit_ob1000"
            | "bybit_trades" => {
                let events = self
                    .bybit
                    .decode_frame(payload_bytes, recv_ts_us)
                    .map_err(|err| {
                        HftError::Parse(format!(
                            "Bybit decode failed for stream {stream} at line {line_no}: {err}"
                        ))
                    })?;
                for event in &events {
                    if let MarketEvent::Disconnect { reason, .. } = event {
                        let lower = reason.to_ascii_lowercase();
                        if lower.contains("gap") || lower.contains("sequence") {
                            self.stats.gapped_frames = self.stats.gapped_frames.saturating_add(1);
                        }
                    }
                }
                Ok(events)
            }
            "bybit_liquidations" => {
                // `allLiquidation.<SYM>` is linear-perpetual only and carries no L2 sequence state.
                let mut empty_seq = HashMap::new();
                parse_bybit_ws_message_with_recv_ts(
                    payload_bytes,
                    &mut empty_seq,
                    false,
                    VenueId::BYBIT_LINEAR,
                    recv_ts_us,
                )
                .map_err(|err| {
                    HftError::Parse(format!(
                        "Bybit decode failed for stream {stream} at line {line_no}: {err}"
                    ))
                })
            }
            "binance_liquidations" => {
                // `!forceOrder@arr` is USD-M Futures only; always stamp `BINANCE_FUTURES` so
                // cross-venue replay tapes bound to Bybit preserve Binance side conventions.
                match parse_binance_ws_frame_with_recv_ts(
                    payload_bytes,
                    VenueId::BINANCE_FUTURES,
                    recv_ts_us,
                ) {
                    Ok(Some(event)) => Ok(vec![event]),
                    Ok(None) => Ok(Vec::new()),
                    Err(err) => Err(HftError::Parse(format!(
                        "Binance decode failed for stream {stream} at line {line_no}: {err}"
                    ))),
                }
            }
            "binance_depth20" | "binance_depth" | "binance_bookticker" | "binance_aggtrade"
            | "binance_trade" => match self.binance.decode_frame(payload_bytes, recv_ts_us) {
                Ok(Some(event)) => Ok(vec![event]),
                Ok(None) => Ok(Vec::new()),
                Err(err) => {
                    let msg = err.to_string();
                    let lower = msg.to_ascii_lowercase();
                    if lower.contains("crossed") {
                        self.stats.crossed_frames = self.stats.crossed_frames.saturating_add(1);
                        Ok(vec![MarketEvent::Disconnect {
                            reason: msg,
                            source_venue: Some(self.binance_venue),
                            symbol: None,
                            connection_started_at: None,
                        }])
                    } else if lower.contains("gap") || lower.contains("sequence") {
                        self.stats.gapped_frames = self.stats.gapped_frames.saturating_add(1);
                        Ok(vec![MarketEvent::Disconnect {
                            reason: msg,
                            source_venue: Some(self.binance_venue),
                            symbol: None,
                            connection_started_at: None,
                        }])
                    } else {
                        Err(HftError::Parse(format!(
                            "Binance decode failed for stream {stream} at line {line_no}: {msg}"
                        )))
                    }
                }
            },
            other => Err(HftError::Parse(format!(
                "unsupported replay wire stream '{other}' at line {line_no}"
            ))),
        }
    }
}

fn enforce_cutoff(
    label: &str,
    ts_us: Timestamp,
    max_allowed_ts_us: Option<Timestamp>,
    line_no: usize,
) -> HftResult<()> {
    if let Some(cutoff) = max_allowed_ts_us {
        if ts_us >= cutoff {
            return Err(HftError::Config(format!(
                "holdout cutoff violation on {label} timestamp at line {line_no}: {ts_us} >= {cutoff}"
            )));
        }
    }
    Ok(())
}

fn enforce_event_cutoff(
    event: &MarketEvent,
    max_allowed_ts_us: Option<Timestamp>,
    line_no: usize,
) -> HftResult<()> {
    if max_allowed_ts_us.is_none() {
        return Ok(());
    }
    if let Some(ts) = event.timestamps() {
        if let Some(v) = ts.exchange_event {
            enforce_cutoff("exchange_event", v.as_micros(), max_allowed_ts_us, line_no)?;
        }
        if let Some(v) = ts.exchange_publish {
            enforce_cutoff(
                "exchange_publish",
                v.as_micros(),
                max_allowed_ts_us,
                line_no,
            )?;
        }
        if let Some(v) = ts.exchange_trade {
            enforce_cutoff("exchange_trade", v.as_micros(), max_allowed_ts_us, line_no)?;
        }
        if let Some(v) = ts.local_receive {
            enforce_cutoff("local_receive", v.as_micros(), max_allowed_ts_us, line_no)?;
        }
    }
    Ok(())
}

fn compute_monotonic_replay_ts(
    clock_source: ReplayClockSource,
    default_venue: VenueId,
    recv_ts_us: Timestamp,
    events: &[MarketEvent],
    per_symbol_last_ts: &mut HashMap<VenueSymbol, Timestamp>,
    global_last_ts: &mut Timestamp,
) -> Timestamp {
    let candidate = match clock_source {
        ReplayClockSource::Receive => recv_ts_us,
        ReplayClockSource::Venue => {
            let mut max_venue_ts: Option<Timestamp> = None;
            let mut primary_key: Option<VenueSymbol> = None;
            for event in events {
                if primary_key.is_none() {
                    if let Some(sym) = event_symbol(event) {
                        let v = event_venue(event).unwrap_or(default_venue);
                        primary_key = Some(VenueSymbol::new(v, sym.clone()));
                    }
                }
                if let Some(ts) = event.timestamps() {
                    if let Some(venue_ts) = ts
                        .exchange_event
                        .or(ts.exchange_publish)
                        .map(|t| t.as_micros())
                    {
                        max_venue_ts = Some(max_venue_ts.map_or(venue_ts, |m| m.max(venue_ts)));
                    }
                }
            }
            let raw_venue_ts = max_venue_ts.unwrap_or(recv_ts_us);
            if let Some(key) = primary_key {
                let prev_sym = per_symbol_last_ts.get(&key).copied().unwrap_or(0);
                let clamped = raw_venue_ts.max(prev_sym);
                per_symbol_last_ts.insert(key, clamped);
                clamped
            } else {
                raw_venue_ts
            }
        }
    };
    let monotonic = candidate.max(*global_last_ts);
    *global_last_ts = monotonic;
    monotonic
}

fn event_symbol(event: &MarketEvent) -> Option<&Symbol> {
    match event {
        MarketEvent::Snapshot(s) => Some(&s.symbol),
        MarketEvent::Update(u) => Some(&u.symbol),
        MarketEvent::Quote(q) => Some(&q.symbol),
        MarketEvent::Trade(t) => Some(&t.symbol),
        MarketEvent::Bar(b) => Some(&b.symbol),
        MarketEvent::Liquidation(l) => Some(&l.symbol),
        MarketEvent::TickerMeta(t) => Some(&t.symbol),
        MarketEvent::Disconnect { symbol, .. } => symbol.as_ref(),
        _ => None,
    }
}

fn event_venue(event: &MarketEvent) -> Option<VenueId> {
    match event {
        MarketEvent::Snapshot(s) => s.source_venue,
        MarketEvent::Update(u) => u.source_venue,
        MarketEvent::Quote(q) => q.source_venue,
        MarketEvent::Trade(t) => t.source_venue,
        MarketEvent::Bar(b) => b.source_venue,
        MarketEvent::Liquidation(l) => l.source_venue,
        MarketEvent::TickerMeta(t) => t.source_venue,
        MarketEvent::Disconnect { source_venue, .. } => *source_venue,
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mixed_tape_binance_fault_disconnect_attributes_to_binance_decoder_venue() {
        let crossed_binance_frame = concat!(
            r#"{"stream":"binance_depth20","event":{"r":1797192001000,"d":{"stream":"btcusdt@depth20@100ms","data":{"e":"depthUpdate","E":1797192001000,"s":"BTCUSDT","U":10,"u":11,"b":[["101.0","1.0"]],"a":[["100.0","1.0"]]}}}}"#,
            "\n"
        );
        let loaded = load_wire_tape_from_bytes(
            crossed_binance_frame.as_bytes(),
            VenueId::BYBIT_LINEAR,
            ReplayClockSource::Receive,
            None,
        )
        .expect("crossed binance depth frame should map to Disconnect");
        assert_eq!(loaded.stats.crossed_frames, 1);
        assert_eq!(loaded.frames.len(), 1);
        match loaded.frames[0].events.as_slice() {
            [MarketEvent::Disconnect { source_venue, .. }] => {
                assert_eq!(*source_venue, Some(VenueId::BINANCE_FUTURES));
            }
            other => panic!("expected Binance Disconnect event, got {other:?}"),
        }
    }
}
