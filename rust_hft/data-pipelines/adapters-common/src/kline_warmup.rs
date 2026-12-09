//! Shared 1-minute kline REST warmup pagination, tail catch-up planning, and
//! deduplication helpers used across CEX market data adapters.

use hft_core::Symbol;
use ports::AggregatedBar;
use std::collections::{BTreeMap, HashMap};

/// Duration of one 1-minute kline interval in milliseconds.
pub const MINUTE_MS: u64 = 60_000;

/// Deduplicate bars by `open_time`, sort chronologically ascending, and retain
/// at most the latest `max_bars` entries.
pub fn merge_and_dedup_warmup_bars(
    bars: Vec<AggregatedBar>,
    max_bars: usize,
) -> Vec<AggregatedBar> {
    if max_bars == 0 {
        return Vec::new();
    }
    let mut by_open_time: BTreeMap<u64, AggregatedBar> = BTreeMap::new();
    for bar in bars {
        by_open_time.insert(bar.open_time, bar);
    }
    let mut ordered: Vec<AggregatedBar> = by_open_time.into_values().collect();
    if ordered.len() > max_bars {
        let drop_count = ordered.len() - max_bars;
        ordered.drain(0..drop_count);
    }
    ordered
}

/// Compute the exclusive `endTime` cursor (`earliest_open_ms - 1`) for backward
/// REST kline pagination.
pub fn plan_rest_kline_pagination_end_ms(earliest_open_ms: Option<u64>) -> Option<u64> {
    earliest_open_ms.filter(|ms| *ms > 0).map(|ms| ms - 1)
}

/// Compute how many trailing 1m bars to fetch when WebSocket subscription
/// completes after a UTC minute boundary relative to the initial warmup cutoff.
pub fn plan_tail_catchup_bars(
    warmup_cutoff_minute_open_ms: u64,
    post_subscribe_minute_open_ms: u64,
) -> usize {
    if post_subscribe_minute_open_ms <= warmup_cutoff_minute_open_ms {
        return 0;
    }
    let crossed_minutes =
        (post_subscribe_minute_open_ms - warmup_cutoff_minute_open_ms) / MINUTE_MS;
    usize::try_from(crossed_minutes.saturating_add(1))
        .unwrap_or(10)
        .clamp(2, 60)
}

/// Deduplicate 1m bars per symbol across REST warmup, tail catch-up, and live
/// WebSocket handoff. Non-1m bars are forwarded unchanged.
pub fn filter_dedup_kline_bar(
    last_emitted_open_us: &mut HashMap<Symbol, u64>,
    bar: AggregatedBar,
) -> Option<AggregatedBar> {
    if bar.interval_ms != MINUTE_MS {
        return Some(bar);
    }
    if last_emitted_open_us
        .get(&bar.symbol)
        .is_some_and(|&prev| bar.open_time <= prev)
    {
        return None;
    }
    last_emitted_open_us.insert(bar.symbol.clone(), bar.open_time);
    Some(bar)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hft_core::tick_lot::Decimal;
    use hft_core::{MarketDataTimestamps, Price, Quantity, VenueId};

    fn make_bar(symbol: &str, open_ms: u64, interval_ms: u64, close_price: i64) -> AggregatedBar {
        AggregatedBar {
            symbol: Symbol::new(symbol),
            interval_ms,
            open_time: open_ms.saturating_mul(1_000),
            close_time: open_ms.saturating_add(interval_ms).saturating_mul(1_000),
            open: Price(Decimal::from(100)),
            high: Price(Decimal::from(101)),
            low: Price(Decimal::from(99)),
            close: Price(Decimal::from(close_price)),
            volume: Quantity(Decimal::from(10)),
            quote_volume: Some(Decimal::from(1_000)),
            trade_count: 5,
            source_venue: Some(VenueId::BYBIT_LINEAR),
            timestamps: MarketDataTimestamps::default(),
        }
    }

    #[test]
    fn merge_and_dedup_orders_deduplicates_and_retains_latest_window() {
        let m0 = 1_765_152_000_000u64;
        assert!(
            merge_and_dedup_warmup_bars(vec![make_bar("BTCUSDT", m0, MINUTE_MS, 100)], 0)
                .is_empty()
        );
        assert!(merge_and_dedup_warmup_bars(Vec::new(), 10).is_empty());

        let bars = vec![
            make_bar("BTCUSDT", m0 + 2 * MINUTE_MS, MINUTE_MS, 102),
            make_bar("BTCUSDT", m0, MINUTE_MS, 100),
            make_bar("BTCUSDT", m0 + MINUTE_MS, MINUTE_MS, 101),
            // Duplicate open_time overwrites with newer payload.
            make_bar("BTCUSDT", m0 + MINUTE_MS, MINUTE_MS, 111),
            make_bar("BTCUSDT", m0 + 3 * MINUTE_MS, MINUTE_MS, 103),
        ];

        let merged = merge_and_dedup_warmup_bars(bars, 3);
        assert_eq!(merged.len(), 3);
        assert_eq!(merged[0].open_time, (m0 + MINUTE_MS) * 1_000);
        assert_eq!(merged[0].close, Price(Decimal::from(111)));
        assert_eq!(merged[1].open_time, (m0 + 2 * MINUTE_MS) * 1_000);
        assert_eq!(merged[2].open_time, (m0 + 3 * MINUTE_MS) * 1_000);
    }

    #[test]
    fn pagination_end_cursor_handles_none_zero_and_positive_timestamps() {
        assert_eq!(plan_rest_kline_pagination_end_ms(None), None);
        assert_eq!(plan_rest_kline_pagination_end_ms(Some(0)), None);
        assert_eq!(plan_rest_kline_pagination_end_ms(Some(1)), Some(0));
        assert_eq!(
            plan_rest_kline_pagination_end_ms(Some(1_765_152_000_000)),
            Some(1_765_151_999_999)
        );
    }

    #[test]
    fn tail_catchup_plans_zero_boundary_clamped_windows() {
        let m0 = 1_765_152_000_000u64;
        assert_eq!(plan_tail_catchup_bars(m0, m0), 0);
        assert_eq!(plan_tail_catchup_bars(m0, m0 - MINUTE_MS), 0);
        assert_eq!(plan_tail_catchup_bars(m0, m0 + 1), 2);
        assert_eq!(plan_tail_catchup_bars(m0, m0 + MINUTE_MS), 2);
        assert_eq!(plan_tail_catchup_bars(m0, m0 + 3 * MINUTE_MS), 4);
        assert_eq!(plan_tail_catchup_bars(m0, m0 + 59 * MINUTE_MS), 60);
        assert_eq!(plan_tail_catchup_bars(m0, m0 + 500 * MINUTE_MS), 60);
    }

    #[test]
    fn filter_dedup_tracks_per_symbol_monotonic_1m_and_passes_non_1m() {
        let m0 = 1_765_152_000_000u64;
        let mut seen = HashMap::new();

        assert!(
            filter_dedup_kline_bar(&mut seen, make_bar("BTCUSDT", m0, MINUTE_MS, 100)).is_some()
        );
        assert!(
            filter_dedup_kline_bar(&mut seen, make_bar("ETHUSDT", m0, MINUTE_MS, 200)).is_some()
        );
        // Exact replay and older bar are dropped.
        assert!(
            filter_dedup_kline_bar(&mut seen, make_bar("BTCUSDT", m0, MINUTE_MS, 100)).is_none()
        );
        assert!(filter_dedup_kline_bar(
            &mut seen,
            make_bar("BTCUSDT", m0 - MINUTE_MS, MINUTE_MS, 99)
        )
        .is_none());
        // Strictly newer bar advances the per-symbol watermark.
        assert!(filter_dedup_kline_bar(
            &mut seen,
            make_bar("BTCUSDT", m0 + MINUTE_MS, MINUTE_MS, 101)
        )
        .is_some());
        assert!(filter_dedup_kline_bar(
            &mut seen,
            make_bar("ETHUSDT", m0 + MINUTE_MS, MINUTE_MS, 201)
        )
        .is_some());
        // Non-1m interval bypasses 1m dedup without modifying the 1m watermark.
        assert!(
            filter_dedup_kline_bar(&mut seen, make_bar("BTCUSDT", m0, 5 * MINUTE_MS, 105))
                .is_some()
        );
        assert_eq!(
            seen.get(&Symbol::new("BTCUSDT")),
            Some(&((m0 + MINUTE_MS) * 1_000))
        );
    }
}
