//! Authoritative venue execution capability matrix and semantic rejection escalation types.
//!
//! Single source of truth consulted by `ExecutionWorker`, `SimulatedExecutionClient`,
//! live venue adapters, and `AccountLedger` OMS controls.

#![forbid(unsafe_code)]

use crate::events::CancelRejectKind;
use hft_core::{HftError, Side, Symbol, TimeInForce, Timestamp, VenueId};
use serde::{Deserialize, Serialize};

const ALL_CEX_TIFS: &[TimeInForce] = &[
    TimeInForce::GTC,
    TimeInForce::IOC,
    TimeInForce::FOK,
    TimeInForce::PostOnly,
];

const NO_POST_ONLY_TIFS: &[TimeInForce] = &[TimeInForce::GTC, TimeInForce::IOC, TimeInForce::FOK];

/// Single authoritative execution-capability table per [`VenueId`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VenueExecutionCapabilities {
    pub venue: VenueId,
    /// Whether the venue accepts cancel requests keyed by Monday's `client_order_id`.
    pub can_cancel_by_client_id: bool,
    /// Whether an order may be canceled before a venue-assigned `order_id` ack arrives.
    pub can_cancel_pending_submit: bool,
    /// Whether the venue exposes an atomic in-place amend endpoint (not cancel-and-resubmit).
    pub supports_native_modify: bool,
    /// Whether the venue exposes a multi-order batch submission endpoint.
    pub supports_batch_orders: bool,
    /// Whether the venue exposes a native cancel-all endpoint.
    pub supports_cancel_all: bool,
    /// Time-in-force policies supported by this venue's execution adapter.
    pub supported_tifs: &'static [TimeInForce],
    /// Maximum ASCII length accepted for `client_order_id` (`orderLinkId` / `newClientOrderId`).
    pub client_order_id_max_len: usize,
}

impl VenueExecutionCapabilities {
    /// Returns the authoritative static capability descriptor for `venue`.
    pub const fn for_venue(venue: VenueId) -> Self {
        match venue {
            VenueId::BYBIT_LINEAR | VenueId::BYBIT => Self {
                venue,
                can_cancel_by_client_id: true,
                can_cancel_pending_submit: true,
                supports_native_modify: true,
                supports_batch_orders: true,
                supports_cancel_all: true,
                supported_tifs: ALL_CEX_TIFS,
                client_order_id_max_len: 36,
            },
            VenueId::BINANCE | VenueId::BINANCE_SPOT | VenueId::BINANCE_TOKENIZED_SECURITIES => {
                Self {
                    venue,
                    can_cancel_by_client_id: true,
                    can_cancel_pending_submit: true,
                    supports_native_modify: false,
                    supports_batch_orders: false,
                    supports_cancel_all: true,
                    supported_tifs: ALL_CEX_TIFS,
                    client_order_id_max_len: 36,
                }
            }
            VenueId::BINANCE_FUTURES => Self {
                venue,
                can_cancel_by_client_id: true,
                can_cancel_pending_submit: true,
                supports_native_modify: false,
                supports_batch_orders: true,
                supports_cancel_all: true,
                supported_tifs: ALL_CEX_TIFS,
                client_order_id_max_len: 36,
            },
            VenueId::POLYMARKET => Self {
                venue,
                can_cancel_by_client_id: false,
                can_cancel_pending_submit: false,
                supports_native_modify: false,
                supports_batch_orders: true,
                supports_cancel_all: true,
                supported_tifs: NO_POST_ONLY_TIFS,
                client_order_id_max_len: 64,
            },
            VenueId::MOCK => Self {
                venue,
                can_cancel_by_client_id: true,
                can_cancel_pending_submit: true,
                supports_native_modify: true,
                supports_batch_orders: true,
                supports_cancel_all: true,
                supported_tifs: ALL_CEX_TIFS,
                client_order_id_max_len: 64,
            },
            VenueId::BITGET => Self {
                venue,
                can_cancel_by_client_id: true,
                can_cancel_pending_submit: true,
                supports_native_modify: true,
                supports_batch_orders: true,
                supports_cancel_all: true,
                supported_tifs: ALL_CEX_TIFS,
                client_order_id_max_len: 40,
            },
            _ => Self::conservative_default(venue),
        }
    }

    /// Fail-closed conservative capability descriptor for unrecognized venues.
    pub const fn conservative_default(venue: VenueId) -> Self {
        Self {
            venue,
            can_cancel_by_client_id: false,
            can_cancel_pending_submit: false,
            supports_native_modify: false,
            supports_batch_orders: false,
            supports_cancel_all: false,
            supported_tifs: NO_POST_ONLY_TIFS,
            client_order_id_max_len: 36,
        }
    }

    /// Returns `true` when `tif` is supported by this venue.
    #[inline]
    pub fn supports_tif(&self, tif: TimeInForce) -> bool {
        self.supported_tifs.contains(&tif)
    }

    /// Validates `client_order_id` length against this venue's ceiling.
    #[inline]
    pub fn validate_client_order_id_len(&self, client_order_id: &str) -> Result<(), String> {
        if client_order_id.len() > self.client_order_id_max_len {
            return Err(format!(
                "venue {} client_order_id length {} exceeds max {}",
                self.venue,
                client_order_id.len(),
                self.client_order_id_max_len
            ));
        }
        Ok(())
    }
}

/// Classifies an execution-adapter cancel error into a canonical [`CancelRejectKind`].
pub fn classify_cancel_reject(error: &HftError) -> CancelRejectKind {
    match error {
        HftError::OrderNotFound(_) => CancelRejectKind::AlreadyFilledOrUnknown,
        HftError::Network(_)
        | HftError::Timeout(_)
        | HftError::RateLimit(_)
        | HftError::Io { .. } => CancelRejectKind::TransientOrRateLimit,
        _ => classify_cancel_reject_reason(&error.to_string()),
    }
}

/// Classifies a venue/adapter cancel rejection reason string into [`CancelRejectKind`].
pub fn classify_cancel_reject_reason(reason: &str) -> CancelRejectKind {
    let lower = reason.to_ascii_lowercase();
    if [
        "-2011",
        "110001",
        "order not found",
        "unknown order",
        "already filled",
        "already closed",
        "order does not exist",
        "order not exists",
        "order is filled",
        "order has been filled",
        "too late to cancel",
        "order_not_found",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
    {
        return CancelRejectKind::AlreadyFilledOrUnknown;
    }

    if [
        "rate limit",
        "rate_limit",
        "too many requests",
        "429",
        "timeout",
        "timed out",
        "temporarily",
        "busy",
        "network",
        "connection",
        "try again",
        "502",
        "503",
        "504",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
    {
        return CancelRejectKind::TransientOrRateLimit;
    }

    CancelRejectKind::Other
}

/// Order metadata resolved by `Engine` from `AccountLedger` when reporting a submit rejection
/// to [`crate::RiskManager::on_order_rejection_with_context`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubmitRejectContext {
    pub venue: Option<VenueId>,
    pub symbol: Option<Symbol>,
    pub side: Option<Side>,
    pub timestamp_us: Timestamp,
}

/// Graduated escalation directive returned by [`crate::RiskManager::on_order_rejection_with_context`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RejectEscalationOutcome {
    /// True when consecutive `Expected` rejects activated a per-`(VenueId, Symbol, Side)` cooldown.
    pub activated_expected_cooldown: bool,
    /// True when consecutive `Fatal` rejects hit the halt threshold and require protective
    /// synchronous cancel-all plus `TradingMode::Paused`.
    pub trigger_fatal_halt: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authoritative_capabilities_cover_all_target_venues() {
        let bybit = VenueExecutionCapabilities::for_venue(VenueId::BYBIT_LINEAR);
        assert!(bybit.can_cancel_by_client_id);
        assert!(bybit.can_cancel_pending_submit);
        assert!(bybit.supports_native_modify);
        assert!(bybit.supports_batch_orders);
        assert!(bybit.supports_cancel_all);
        assert!(bybit.supports_tif(TimeInForce::PostOnly));
        assert_eq!(bybit.client_order_id_max_len, 36);

        let binance_spot = VenueExecutionCapabilities::for_venue(VenueId::BINANCE);
        assert!(binance_spot.can_cancel_by_client_id);
        assert!(binance_spot.can_cancel_pending_submit);
        assert!(!binance_spot.supports_native_modify);
        assert!(!binance_spot.supports_batch_orders);
        assert!(binance_spot.supports_cancel_all);
        assert!(binance_spot.supports_tif(TimeInForce::PostOnly));
        assert_eq!(binance_spot.client_order_id_max_len, 36);

        let binance_futures = VenueExecutionCapabilities::for_venue(VenueId::BINANCE_FUTURES);
        assert!(binance_futures.can_cancel_by_client_id);
        assert!(binance_futures.can_cancel_pending_submit);
        assert!(!binance_futures.supports_native_modify);
        assert!(binance_futures.supports_batch_orders);
        assert!(binance_futures.supports_cancel_all);
        assert!(binance_futures.supports_tif(TimeInForce::PostOnly));
        assert_eq!(binance_futures.client_order_id_max_len, 36);

        let poly = VenueExecutionCapabilities::for_venue(VenueId::POLYMARKET);
        assert!(!poly.can_cancel_by_client_id);
        assert!(!poly.can_cancel_pending_submit);
        assert!(!poly.supports_native_modify);
        assert!(poly.supports_batch_orders);
        assert!(poly.supports_cancel_all);
        assert!(poly.supports_tif(TimeInForce::GTC));
        assert!(poly.supports_tif(TimeInForce::IOC));
        assert!(poly.supports_tif(TimeInForce::FOK));
        assert!(!poly.supports_tif(TimeInForce::PostOnly));
        assert_eq!(poly.client_order_id_max_len, 64);
    }

    #[test]
    fn cancel_reject_classifier_categorizes_venue_codes_and_transient_errors() {
        assert_eq!(
            classify_cancel_reject(&HftError::OrderNotFound("ord-1".into())),
            CancelRejectKind::AlreadyFilledOrUnknown
        );
        assert_eq!(
            classify_cancel_reject(&HftError::Exchange(
                "Binance -2011 Unknown order sent".into()
            )),
            CancelRejectKind::AlreadyFilledOrUnknown
        );
        assert_eq!(
            classify_cancel_reject(&HftError::Exchange(
                "Bybit retCode=110001 order not exists or too late to cancel".into()
            )),
            CancelRejectKind::AlreadyFilledOrUnknown
        );
        assert_eq!(
            classify_cancel_reject(&HftError::RateLimit("429 too many requests".into())),
            CancelRejectKind::TransientOrRateLimit
        );
        assert_eq!(
            classify_cancel_reject(&HftError::Timeout("request timed out".into())),
            CancelRejectKind::TransientOrRateLimit
        );
        assert_eq!(
            classify_cancel_reject(&HftError::Execution("invalid symbol state".into())),
            CancelRejectKind::Other
        );
    }
}
