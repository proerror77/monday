//! Pure deterministic Bybit WebSocket wire-frame decoder sharing the exact
//! parsing and `u == prev + 1` sequence continuity validation of the live stream.

#![forbid(unsafe_code)]

use crate::fast_wire::BybitSymbolCache;
use crate::{parse_received_ws_frame, parse_received_ws_frame_cached, BybitL2TopicSequence};
use hft_core::{HftResult, Timestamp, VenueId};
use ports::MarketEvent;
use std::collections::HashMap;

/// Parse one raw Bybit WebSocket JSON frame at an explicit receive timestamp
/// (`recv_ts_us`), reusing the live adapter's parser and `u == prev + 1` tracker.
pub fn parse_bybit_ws_message_with_recv_ts(
    bytes: &mut [u8],
    last_update_ids: &mut HashMap<String, BybitL2TopicSequence>,
    fast_bbo_enabled: bool,
    venue_id: VenueId,
    recv_ts_us: Timestamp,
) -> HftResult<Vec<MarketEvent>> {
    parse_received_ws_frame(
        bytes,
        last_update_ids,
        fast_bbo_enabled,
        venue_id,
        Some(recv_ts_us),
    )
}

/// Stateful Bybit wire-frame decoder preserving per-topic `u == prev + 1`
/// sequence tracking and symbol interning across frames without network or wall-clock access.
#[derive(Debug, Clone)]
pub struct BybitWireDecoder {
    venue_id: VenueId,
    fast_bbo_enabled: bool,
    last_update_ids: HashMap<String, BybitL2TopicSequence>,
    symbol_cache: BybitSymbolCache,
}

impl BybitWireDecoder {
    pub fn new(venue_id: VenueId) -> Self {
        Self {
            venue_id,
            fast_bbo_enabled: false,
            last_update_ids: HashMap::new(),
            symbol_cache: BybitSymbolCache::default(),
        }
    }

    #[must_use]
    pub const fn with_fast_bbo(mut self, enabled: bool) -> Self {
        self.fast_bbo_enabled = enabled;
        self
    }

    /// Decode a single raw Bybit WebSocket JSON payload at `recv_ts_us`.
    pub fn decode_frame(
        &mut self,
        bytes: &mut [u8],
        recv_ts_us: Timestamp,
    ) -> HftResult<Vec<MarketEvent>> {
        parse_received_ws_frame_cached(
            bytes,
            &mut self.last_update_ids,
            &mut self.symbol_cache,
            self.fast_bbo_enabled,
            self.venue_id,
            Some(recv_ts_us),
        )
    }

    pub fn last_sequence(&self, topic: &str) -> Option<BybitL2TopicSequence> {
        self.last_update_ids.get(topic).copied()
    }
}
