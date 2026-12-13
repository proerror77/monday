//! Pure deterministic Binance WebSocket wire-frame decoder reusing the live
//! `MessageConverter` and `BinanceBook::validate_not_crossed` validation logic.

#![forbid(unsafe_code)]

use crate::book::{BinanceBook, LiveDepthBookValidator};
use crate::{stamp_received_event, MessageConverter};
use hft_core::{HftResult, Timestamp, VenueId};
use ports::MarketEvent;

/// Parse one raw Binance WebSocket combined-stream frame at an explicit receive
/// timestamp (`recv_ts_us`), stamping `local_receive` and enforcing
/// `BinanceBook::validate_not_crossed` on depth snapshots.
pub fn parse_binance_ws_frame_with_recv_ts(
    bytes: &mut [u8],
    source_venue: VenueId,
    recv_ts_us: Timestamp,
) -> HftResult<Option<MarketEvent>> {
    let parsed = MessageConverter::parse_stream_message_bytes_with_metadata_and_fallback(
        bytes,
        source_venue,
        Some(recv_ts_us),
    )?;
    let Some(mut parsed) = parsed else {
        return Ok(None);
    };
    stamp_received_event(&mut parsed.event, Some(recv_ts_us));
    if let MarketEvent::Snapshot(ref snapshot) = parsed.event {
        let mut book = BinanceBook::default();
        book.validate_and_apply_snapshot(snapshot)?;
    }
    Ok(Some(parsed.event))
}

/// Stateful Binance wire-frame decoder sharing `MessageConverter` and
/// `LiveDepthBookValidator` (`BinanceBook::validate_not_crossed` + sequence
/// continuity) across frames without network or wall-clock access.
#[derive(Debug)]
pub struct BinanceWireDecoder {
    venue_id: VenueId,
    validator: LiveDepthBookValidator,
}

impl BinanceWireDecoder {
    pub fn new(venue_id: VenueId) -> Self {
        Self {
            venue_id,
            validator: LiveDepthBookValidator::new_snapshot_only(),
        }
    }

    /// Decode and validate a single raw Binance combined-stream JSON frame at `recv_ts_us`.
    pub fn decode_frame(
        &mut self,
        bytes: &mut [u8],
        recv_ts_us: Timestamp,
    ) -> HftResult<Option<MarketEvent>> {
        let parsed = MessageConverter::parse_stream_message_bytes_with_metadata_and_fallback(
            bytes,
            self.venue_id,
            Some(recv_ts_us),
        )?;
        let Some(mut parsed) = parsed else {
            return Ok(None);
        };
        stamp_received_event(&mut parsed.event, Some(recv_ts_us));
        if !self
            .validator
            .validate_and_advance(&parsed.event, parsed.previous_update_id)?
        {
            return Ok(None);
        }
        Ok(Some(parsed.event))
    }

    /// Decode and validate a single raw Binance Spot SBE binary frame (`stream_1_0.xml`)
    /// at `recv_ts_us`, enforcing `LiveDepthBookValidator` across every emitted event.
    pub fn decode_sbe_frame(
        &mut self,
        bytes: &[u8],
        recv_ts_us: Timestamp,
    ) -> HftResult<Vec<MarketEvent>> {
        let mut decoded = Vec::with_capacity(1);
        crate::sbe::decode_sbe_frame_into(bytes, self.venue_id, Some(recv_ts_us), &mut decoded)?;
        let mut accepted = Vec::with_capacity(decoded.len());
        for mut event in decoded {
            stamp_received_event(&mut event, Some(recv_ts_us));
            if self.validator.validate_and_advance(&event, None)? {
                accepted.push(event);
            }
        }
        Ok(accepted)
    }
}
