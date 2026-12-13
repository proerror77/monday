//! Allocation-free own-order-excluded Top-16 microprice and exact basis-point math.
//!
//! Operates strictly stack-only over [`TopNSnapshot`] slices and [`LedgerReadView`]
//! resting GTC/PostOnly limit orders (`Accepted | PartiallyFilled | CancelPending`).

#![forbid(unsafe_code)]

use crate::aggregation::TopNSnapshot;
use hft_core::{Price, Quantity, Side, VenueId};
use ports::LedgerReadView;
use rust_decimal::Decimal;

/// Maximum orderbook depth per side scanned for own-order-excluded microprice.
pub const MARKOUT_TOP_LEVELS: usize = 16;

/// Number of fixed fill markout evaluation horizons (`0s, 1s, 2s, 4s, 8s, 16s`).
pub const MARKOUT_HORIZON_COUNT: usize = 6;

/// Fixed markout horizon offsets in microseconds: `[0, 1, 2, 4, 8, 16]s`.
pub const MARKOUT_HORIZONS_US: [u64; MARKOUT_HORIZON_COUNT] =
    [0, 1_000_000, 2_000_000, 4_000_000, 8_000_000, 16_000_000];

/// Hard upper bound on concurrently tracked unmatured fills (oldest evicted on overflow).
pub const MAX_PENDING_MARKOUT_FILLS: usize = 4_096;

/// Stale grace window in microseconds (`60s`): incomplete fills past this age are dropped cleanly.
pub const STALE_MARKOUT_EXPIRY_US: u64 = 60_000_000;

const BPS_MULTIPLIER: i64 = 10_000;

/// Formats an exact `Decimal` basis-point value into a canonical `#/$defs/signedDecimalString`
/// rounded to 6 decimal places (`-0` -> `"0"`, trailing zeros stripped, never scientific notation).
#[inline]
pub fn format_markout_bps(value: Decimal) -> String {
    let rounded = value.round_dp(6);
    if rounded.is_zero() {
        "0".to_string()
    } else {
        rounded.normalize().to_string()
    }
}

#[inline]
pub(crate) fn normalize_nonzero(value: Decimal) -> Decimal {
    if value.scale() == 0 {
        value
    } else {
        value.normalize()
    }
}

/// Computes the own-order-excluded Top-16 best bid and best ask `(bid_px, bid_qty, ask_px, ask_qty)`
/// using stack-only buffers and zero heap allocation.
///
/// Strictly ignores `is_synthetic == true`, empty, or crossed `TopNSnapshot` books and fails closed
/// (`None`) if either side is exhausted across all 16 levels or becomes locked/crossed.
pub fn compute_own_order_excluded_bbo(
    venue: VenueId,
    snapshot: &TopNSnapshot,
    ledger: &dyn LedgerReadView,
) -> Option<(Price, Quantity, Price, Quantity)> {
    if snapshot.is_synthetic
        || snapshot.bid_prices.is_empty()
        || snapshot.ask_prices.is_empty()
        || snapshot.is_crossed()
    {
        return None;
    }

    let bid_len = snapshot
        .bid_prices
        .len()
        .min(snapshot.bid_quantities.len())
        .min(MARKOUT_TOP_LEVELS);
    let ask_len = snapshot
        .ask_prices
        .len()
        .min(snapshot.ask_quantities.len())
        .min(MARKOUT_TOP_LEVELS);
    if bid_len == 0 || ask_len == 0 {
        return None;
    }

    let mut own_bid_qty = [Decimal::ZERO; MARKOUT_TOP_LEVELS];
    let mut own_ask_qty = [Decimal::ZERO; MARKOUT_TOP_LEVELS];
    let bid_prices = &snapshot.bid_prices[..bid_len];
    let ask_prices = &snapshot.ask_prices[..ask_len];

    ledger.for_each_resting_book_order(venue, &snapshot.symbol, &mut |order| {
        if order.remaining_qty.0 <= Decimal::ZERO || order.limit_price.0 <= Decimal::ZERO {
            return;
        }
        match order.side {
            Side::Buy => {
                if let Some(idx) = bid_prices.iter().position(|px| *px == order.limit_price) {
                    own_bid_qty[idx] = own_bid_qty[idx]
                        .checked_add(order.remaining_qty.0)
                        .unwrap_or(Decimal::MAX);
                }
            }
            Side::Sell => {
                if let Some(idx) = ask_prices.iter().position(|px| *px == order.limit_price) {
                    own_ask_qty[idx] = own_ask_qty[idx]
                        .checked_add(order.remaining_qty.0)
                        .unwrap_or(Decimal::MAX);
                }
            }
        }
    });

    let mut best_bid: Option<(Price, Quantity)> = None;
    for (idx, &own_qty) in own_bid_qty.iter().enumerate().take(bid_len) {
        let px = snapshot.bid_prices[idx];
        let raw_qty = snapshot.bid_quantities[idx].0;
        if px.0 <= Decimal::ZERO || raw_qty <= Decimal::ZERO {
            continue;
        }
        if raw_qty > own_qty {
            let adj_qty = raw_qty.checked_sub(own_qty)?;
            if adj_qty > Decimal::ZERO {
                best_bid = Some((px, Quantity(adj_qty)));
                break;
            }
        }
    }

    let mut best_ask: Option<(Price, Quantity)> = None;
    for (idx, &own_qty) in own_ask_qty.iter().enumerate().take(ask_len) {
        let px = snapshot.ask_prices[idx];
        let raw_qty = snapshot.ask_quantities[idx].0;
        if px.0 <= Decimal::ZERO || raw_qty <= Decimal::ZERO {
            continue;
        }
        if raw_qty > own_qty {
            let adj_qty = raw_qty.checked_sub(own_qty)?;
            if adj_qty > Decimal::ZERO {
                best_ask = Some((px, Quantity(adj_qty)));
                break;
            }
        }
    }

    let ((bid_px, bid_qty), (ask_px, ask_qty)) = (best_bid?, best_ask?);
    if bid_px >= ask_px {
        return None;
    }
    let total_qty = bid_qty.0.checked_add(ask_qty.0)?;
    if total_qty <= Decimal::ZERO {
        return None;
    }
    Some((bid_px, bid_qty, ask_px, ask_qty))
}

/// Computes exact `Decimal` volume-weighted microprice excluding own resting GTC/PostOnly orders:
/// `(adj_bid_px * adj_ask_qty + adj_ask_px * adj_bid_qty) / (adj_bid_qty + adj_ask_qty)`.
///
/// Allocation-free on the hot path; returns `None` on synthetic, crossed, empty, or exhausted books.
pub fn compute_own_order_excluded_microprice(
    venue: VenueId,
    snapshot: &TopNSnapshot,
    ledger: &dyn LedgerReadView,
) -> Option<Decimal> {
    let (bid_px, bid_qty, ask_px, ask_qty) =
        compute_own_order_excluded_bbo(venue, snapshot, ledger)?;
    let bp = normalize_nonzero(bid_px.0);
    let bq = normalize_nonzero(bid_qty.0);
    let ap = normalize_nonzero(ask_px.0);
    let aq = normalize_nonzero(ask_qty.0);
    let denom = bq.checked_add(aq)?;
    if denom <= Decimal::ZERO {
        return None;
    }
    let bid_weighted = bp.checked_mul(aq)?;
    let ask_weighted = ap.checked_mul(bq)?;
    let numer = bid_weighted.checked_add(ask_weighted)?;
    let micro = numer.checked_div(denom)?;
    if micro <= Decimal::ZERO {
        return None;
    }
    Some(normalize_nonzero(micro))
}

#[inline]
pub(crate) fn compute_gross_markout_bps(
    side: Side,
    fill_price: Decimal,
    mark_px: Decimal,
) -> Option<Decimal> {
    if fill_price <= Decimal::ZERO || mark_px <= Decimal::ZERO {
        return None;
    }
    let diff = match side {
        Side::Buy => mark_px.checked_sub(fill_price)?,
        Side::Sell => fill_price.checked_sub(mark_px)?,
    };
    diff.checked_mul(Decimal::from(BPS_MULTIPLIER))?
        .checked_div(fill_price)
}

#[inline]
pub(crate) fn compute_fee_bps(fee_quote: Decimal, notional: Decimal) -> Option<Decimal> {
    if notional <= Decimal::ZERO {
        return None;
    }
    fee_quote
        .checked_mul(Decimal::from(BPS_MULTIPLIER))?
        .checked_div(notional)
}
