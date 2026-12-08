use std::collections::{BTreeMap, VecDeque};

use serde::{Deserialize, Serialize};

use crate::config::{EXPECTED_SYMBOL_COUNT, FROZEN_GRACE_WINDOW_MS, REQUIRED_ANCHOR_SYMBOL};
use crate::GbdtWickError;

pub const RING_CAPACITY: usize = 1_600;
pub const WARMUP_BARS_REQUIRED: usize = 1_445;
pub const MINUTE_MS: i64 = 60_000;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct OhlcvBar {
    pub bar_open_ms: i64,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    pub turnover: f64,
}

#[derive(Debug, Clone)]
pub struct MultiSymbolBarRing {
    symbols: Vec<String>,
    btc_idx: usize,
    grace_window_ms: i64,
    rings: Vec<VecDeque<OhlcvBar>>,
    last_committed_open_ms: Option<i64>,
    warmup_buffer: BTreeMap<i64, Vec<Option<OhlcvBar>>>,
    pending_open_ms: Option<i64>,
    pending_bars: Vec<Option<OhlcvBar>>,
}

impl MultiSymbolBarRing {
    pub fn new(symbols: Vec<String>, grace_window_ms: i64) -> Result<Self, GbdtWickError> {
        if symbols.len() != EXPECTED_SYMBOL_COUNT {
            return Err(GbdtWickError::InvalidRingBuffer(format!(
                "expected {EXPECTED_SYMBOL_COUNT} symbols, got {}",
                symbols.len()
            )));
        }
        if grace_window_ms < 0 {
            return Err(GbdtWickError::InvalidRingBuffer(format!(
                "grace_window_ms={grace_window_ms} must be >= 0"
            )));
        }
        let btc_idx = symbols
            .iter()
            .position(|s| s == REQUIRED_ANCHOR_SYMBOL)
            .ok_or_else(|| {
                GbdtWickError::InvalidRingBuffer(format!(
                    "required anchor symbol '{REQUIRED_ANCHOR_SYMBOL}' missing"
                ))
            })?;
        let n = symbols.len();
        let rings = (0..n)
            .map(|_| VecDeque::with_capacity(RING_CAPACITY))
            .collect();
        Ok(Self {
            symbols,
            btc_idx,
            grace_window_ms,
            rings,
            last_committed_open_ms: None,
            warmup_buffer: BTreeMap::new(),
            pending_open_ms: None,
            pending_bars: vec![None; n],
        })
    }

    pub fn from_aligned_history(
        symbols: Vec<String>,
        open: &[Vec<f64>],
        high: &[Vec<f64>],
        low: &[Vec<f64>],
        close: &[Vec<f64>],
        turnover: &[Vec<f64>],
        last_bar_close_ms: i64,
    ) -> Result<Self, GbdtWickError> {
        let mut ring = Self::new(symbols, FROZEN_GRACE_WINDOW_MS)?;
        let n = ring.symbols.len();
        if open.len() != n
            || high.len() != n
            || low.len() != n
            || close.len() != n
            || turnover.len() != n
        {
            return Err(GbdtWickError::InvalidRingBuffer(
                "OHLCV array symbol dimension mismatch".to_string(),
            ));
        }
        let w = open[0].len();
        if w == 0 {
            return Err(GbdtWickError::InvalidRingBuffer(
                "history window cannot be empty".to_string(),
            ));
        }
        for s in 0..n {
            if open[s].len() != w
                || high[s].len() != w
                || low[s].len() != w
                || close[s].len() != w
                || turnover[s].len() != w
            {
                return Err(GbdtWickError::InvalidRingBuffer(format!(
                    "symbol {s} bar length mismatch (expected {w})"
                )));
            }
        }
        let first_open_ms = last_bar_close_ms - (w as i64) * MINUTE_MS;
        for j in 0..w {
            let bar_open_ms = first_open_ms + (j as i64) * MINUTE_MS;
            for s in 0..n {
                ring.push_bar_unchecked(
                    s,
                    OhlcvBar {
                        bar_open_ms,
                        open: open[s][j],
                        high: high[s][j],
                        low: low[s][j],
                        close: close[s][j],
                        turnover: turnover[s][j],
                    },
                );
            }
            ring.last_committed_open_ms = Some(bar_open_ms);
        }
        Ok(ring)
    }

    pub fn symbols(&self) -> &[String] {
        &self.symbols
    }

    pub fn symbol_count(&self) -> usize {
        self.symbols.len()
    }

    pub fn btc_idx(&self) -> usize {
        self.btc_idx
    }

    pub fn len(&self, sym_idx: usize) -> usize {
        self.rings.get(sym_idx).map_or(0, VecDeque::len)
    }

    pub fn min_len(&self) -> usize {
        self.rings.iter().map(VecDeque::len).min().unwrap_or(0)
    }

    pub fn is_ready(&self) -> bool {
        self.min_len() >= WARMUP_BARS_REQUIRED
    }

    pub fn last_committed_close_ms(&self) -> Option<i64> {
        self.last_committed_open_ms.map(|open| open + MINUTE_MS)
    }

    pub fn ring_slice(&self, sym_idx: usize) -> Option<&VecDeque<OhlcvBar>> {
        self.rings.get(sym_idx)
    }

    pub fn warmup_buffered_minutes(&self) -> usize {
        self.warmup_buffer.len()
    }

    /// Buffers a historical warmup bar by its exact `bar_open_ms` without touching the live
    /// pending minute or triggering grace-window flushes.
    pub fn buffer_warmup_bar(
        &mut self,
        sym_idx: usize,
        bar: OhlcvBar,
    ) -> Result<(), GbdtWickError> {
        if sym_idx >= self.rings.len() {
            return Err(GbdtWickError::InvalidRingBuffer(format!(
                "sym_idx {sym_idx} out of range"
            )));
        }
        if bar.bar_open_ms.rem_euclid(MINUTE_MS) != 0 {
            return Err(GbdtWickError::InvalidRingBuffer(format!(
                "bar_open_ms={} is not aligned to 60000ms UTC minute",
                bar.bar_open_ms
            )));
        }
        if self
            .last_committed_open_ms
            .is_some_and(|last| bar.bar_open_ms <= last)
        {
            return Ok(());
        }
        let n = self.rings.len();
        let slots = self
            .warmup_buffer
            .entry(bar.bar_open_ms)
            .or_insert_with(|| vec![None; n]);
        slots[sym_idx] = Some(bar);
        Ok(())
    }

    /// Commits all leading complete 36-symbol minutes from the warmup buffer in strict
    /// chronological order and returns their bar close timestamps (`open_ms + MINUTE_MS`).
    pub fn commit_ready_warmup_minutes(&mut self) -> Vec<i64> {
        let mut committed = Vec::new();
        while let Some((&open_ms, slots)) = self.warmup_buffer.first_key_value() {
            if !slots.iter().all(Option::is_some) {
                break;
            }
            let Some(slots) = self.warmup_buffer.remove(&open_ms) else {
                break;
            };
            if self
                .last_committed_open_ms
                .is_some_and(|last| open_ms <= last)
            {
                continue;
            }
            for (sym_idx, slot) in slots.into_iter().enumerate() {
                if let Some(bar) = slot {
                    self.push_bar_unchecked(sym_idx, bar);
                }
            }
            self.last_committed_open_ms = Some(open_ms);
            committed.push(open_ms + MINUTE_MS);
        }
        committed
    }

    /// Buffers a historical warmup bar by exact `bar_open_ms` and commits any leading complete
    /// 36-symbol minutes in chronological order without touching the live grace-flush path.
    pub fn push_warmup_bar(
        &mut self,
        sym_idx: usize,
        bar: OhlcvBar,
    ) -> Result<(), GbdtWickError> {
        self.buffer_warmup_bar(sym_idx, bar)?;
        let _ = self.commit_ready_warmup_minutes();
        Ok(())
    }

    pub fn finalize_warmup(&mut self, aligned_last_open_ms: i64) -> Result<(), GbdtWickError> {
        if aligned_last_open_ms.rem_euclid(MINUTE_MS) != 0 {
            return Err(GbdtWickError::InvalidRingBuffer(format!(
                "aligned_last_open_ms={aligned_last_open_ms} not aligned to 60000ms"
            )));
        }
        let _ = self.commit_ready_warmup_minutes();

        // Commit any remaining buffered historical minutes <= aligned_last_open_ms in order,
        // forward-filling missing symbols from their previous close when available.
        let remaining_keys: Vec<i64> = self
            .warmup_buffer
            .range(..=aligned_last_open_ms)
            .map(|(&k, _)| k)
            .collect();
        for open_ms in remaining_keys {
            let Some(slots) = self.warmup_buffer.remove(&open_ms) else {
                continue;
            };
            if self
                .last_committed_open_ms
                .is_some_and(|last| open_ms <= last)
            {
                continue;
            }
            for (sym_idx, slot) in slots.into_iter().enumerate() {
                if let Some(bar) = slot {
                    self.push_bar_unchecked(sym_idx, bar);
                } else if let Some(prev) = self.rings[sym_idx].back().copied() {
                    self.push_bar_unchecked(
                        sym_idx,
                        OhlcvBar {
                            bar_open_ms: open_ms,
                            open: prev.close,
                            high: prev.close,
                            low: prev.close,
                            close: prev.close,
                            turnover: 0.0,
                        },
                    );
                }
            }
            self.last_committed_open_ms = Some(open_ms);
        }

        self.last_committed_open_ms = Some(
            self.last_committed_open_ms
                .map_or(aligned_last_open_ms, |last| last.max(aligned_last_open_ms)),
        );
        self.pending_open_ms = None;
        self.pending_bars.fill(None);
        Ok(())
    }

    pub fn push_live_bar(
        &mut self,
        sym_idx: usize,
        bar: OhlcvBar,
    ) -> Result<Option<i64>, GbdtWickError> {
        self.ingest_closed_bar(sym_idx, bar)
    }

    pub fn ingest_closed_bar(
        &mut self,
        sym_idx: usize,
        bar: OhlcvBar,
    ) -> Result<Option<i64>, GbdtWickError> {
        if sym_idx >= self.rings.len() {
            return Err(GbdtWickError::InvalidRingBuffer(format!(
                "sym_idx {sym_idx} out of range"
            )));
        }
        if bar.bar_open_ms.rem_euclid(MINUTE_MS) != 0 {
            return Err(GbdtWickError::InvalidRingBuffer(format!(
                "bar_open_ms={} is not aligned to 60000ms UTC minute",
                bar.bar_open_ms
            )));
        }
        if self
            .last_committed_open_ms
            .is_some_and(|last| bar.bar_open_ms <= last)
        {
            return Ok(None);
        }

        let mut committed_close_ms = None;
        match self.pending_open_ms {
            None => {
                self.pending_open_ms = Some(bar.bar_open_ms);
            }
            Some(pending_open) if bar.bar_open_ms < pending_open => {
                return Ok(None);
            }
            Some(pending_open) if bar.bar_open_ms > pending_open => {
                committed_close_ms = Some(self.commit_pending_minute(pending_open));
                self.pending_open_ms = Some(bar.bar_open_ms);
            }
            Some(_) => {}
        }

        self.pending_bars[sym_idx] = Some(bar);
        if self.pending_bars.iter().all(Option::is_some) {
            if let Some(open_ms) = self.pending_open_ms.take() {
                committed_close_ms = Some(self.commit_pending_minute(open_ms));
            }
        }
        Ok(committed_close_ms)
    }

    pub fn flush_if_grace_elapsed(&mut self, now_ms: i64) -> Option<i64> {
        let open_ms = self.pending_open_ms?;
        let close_ms = open_ms + MINUTE_MS;
        if now_ms < close_ms + self.grace_window_ms {
            return None;
        }
        self.pending_open_ms = None;
        Some(self.commit_pending_minute(open_ms))
    }

    fn commit_pending_minute(&mut self, open_ms: i64) -> i64 {
        for sym_idx in 0..self.rings.len() {
            if let Some(bar) = self.pending_bars[sym_idx].take() {
                self.push_bar_unchecked(sym_idx, bar);
            } else if let Some(prev) = self.rings[sym_idx].back().copied() {
                let synthetic = OhlcvBar {
                    bar_open_ms: open_ms,
                    open: prev.close,
                    high: prev.close,
                    low: prev.close,
                    close: prev.close,
                    turnover: 0.0,
                };
                self.push_bar_unchecked(sym_idx, synthetic);
            }
        }
        self.last_committed_open_ms = Some(open_ms);
        open_ms + MINUTE_MS
    }

    fn push_bar_unchecked(&mut self, sym_idx: usize, bar: OhlcvBar) {
        let ring = &mut self.rings[sym_idx];
        if ring.len() >= RING_CAPACITY {
            ring.pop_front();
        }
        ring.push_back(bar);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ESTABLISHED_ALL_36;

    fn make_ring() -> MultiSymbolBarRing {
        let symbols = ESTABLISHED_ALL_36.iter().map(|s| (*s).to_string()).collect();
        MultiSymbolBarRing::new(symbols, FROZEN_GRACE_WINDOW_MS).expect("ring")
    }

    #[test]
    fn commits_immediately_when_all_36_arrive() {
        let mut ring = make_ring();
        let open_ms = 1_765_152_000_000;
        for s in 0..35 {
            let bar = OhlcvBar {
                bar_open_ms: open_ms,
                open: 100.0,
                high: 101.0,
                low: 99.0,
                close: 100.5,
                turnover: 1000.0,
            };
            assert_eq!(ring.ingest_closed_bar(s, bar).expect("ok"), None);
        }
        let last_bar = OhlcvBar {
            bar_open_ms: open_ms,
            open: 100.0,
            high: 101.0,
            low: 99.0,
            close: 100.5,
            turnover: 1000.0,
        };
        assert_eq!(
            ring.ingest_closed_bar(35, last_bar).expect("ok"),
            Some(open_ms + MINUTE_MS)
        );
        assert_eq!(ring.min_len(), 1);
    }

    #[test]
    fn grace_window_forward_fills_missing_symbol_flat() {
        let mut ring = make_ring();
        let m0 = 1_765_152_000_000;
        for s in 0..36 {
            ring.ingest_closed_bar(
                s,
                OhlcvBar {
                    bar_open_ms: m0,
                    open: 50.0 + s as f64,
                    high: 51.0 + s as f64,
                    low: 49.0 + s as f64,
                    close: 50.5 + s as f64,
                    turnover: 500.0,
                },
            )
            .expect("ok");
        }
        let m1 = m0 + MINUTE_MS;
        for s in 0..35 {
            assert_eq!(
                ring.ingest_closed_bar(
                    s,
                    OhlcvBar {
                        bar_open_ms: m1,
                        open: 50.5 + s as f64,
                        high: 52.0 + s as f64,
                        low: 50.0 + s as f64,
                        close: 51.0 + s as f64,
                        turnover: 600.0,
                    },
                )
                .expect("ok"),
                None
            );
        }
        assert_eq!(ring.flush_if_grace_elapsed(m1 + MINUTE_MS + 1_499), None);
        assert_eq!(
            ring.flush_if_grace_elapsed(m1 + MINUTE_MS + 1_500),
            Some(m1 + MINUTE_MS)
        );
        assert_eq!(ring.min_len(), 2);
        let filled = ring.ring_slice(35).expect("slice").back().copied().expect("bar");
        assert_eq!(filled.bar_open_ms, m1);
        assert_eq!(filled.open, 85.5);
        assert_eq!(filled.high, 85.5);
        assert_eq!(filled.low, 85.5);
        assert_eq!(filled.close, 85.5);
        assert_eq!(filled.turnover, 0.0);
    }

    #[test]
    fn ring_capacity_caps_at_1600_and_ready_at_1445() {
        let mut ring = make_ring();
        let base = 1_765_000_020_000;
        for step in 0..1605 {
            let open_ms = base + step * MINUTE_MS;
            for s in 0..36 {
                ring.push_warmup_bar(
                    s,
                    OhlcvBar {
                        bar_open_ms: open_ms,
                        open: 10.0,
                        high: 10.1,
                        low: 9.9,
                        close: 10.0,
                        turnover: 100.0,
                    },
                )
                .expect("ok");
            }
            if step == 1443 {
                assert!(!ring.is_ready());
            }
            if step == 1444 {
                assert!(ring.is_ready());
            }
        }
        assert_eq!(ring.min_len(), RING_CAPACITY);
    }

    #[test]
    fn warmup_buffers_interleaved_historical_bars_without_grace_flush_corruption() {
        let mut ring = make_ring();
        let base = 1_765_000_020_000;
        let wall_clock_now_ms = base + 25 * 3_600_000; // 25 hours after earliest warmup bar

        // Stream symbol-by-symbol across 5 historical minutes (simulating REST warmup drain).
        for s in 0..35 {
            for step in 0..5 {
                let open_ms = base + step * MINUTE_MS;
                ring.push_warmup_bar(
                    s,
                    OhlcvBar {
                        bar_open_ms: open_ms,
                        open: 100.0 + step as f64,
                        high: 101.0 + step as f64,
                        low: 99.0 + step as f64,
                        close: 100.5 + step as f64,
                        turnover: 1_000.0 + s as f64,
                    },
                )
                .expect("warmup bar");
            }
            // Wall-clock 500ms tick firing mid-warmup MUST NEVER grace-flush incomplete warmup bars!
            assert_eq!(ring.flush_if_grace_elapsed(wall_clock_now_ms), None);
            assert_eq!(ring.min_len(), 0);
            assert_eq!(ring.warmup_buffered_minutes(), 5);
        }

        // Now deliver symbol 35 in reverse order (minutes 4..0) using buffer_warmup_bar + commit_ready_warmup_minutes.
        for step in (1..5).rev() {
            let open_ms = base + step * MINUTE_MS;
            ring.buffer_warmup_bar(
                35,
                OhlcvBar {
                    bar_open_ms: open_ms,
                    open: 100.0 + step as f64,
                    high: 101.0 + step as f64,
                    low: 99.0 + step as f64,
                    close: 100.5 + step as f64,
                    turnover: 1_035.0,
                },
            )
            .expect("buffer sym 35");
            // Minute 0 still missing sym 35 -> nothing commits out of order!
            assert!(ring.commit_ready_warmup_minutes().is_empty());
            assert_eq!(ring.min_len(), 0);
        }

        // Delivering minute 0 for sym 35 releases all 5 minutes in strict chronological order!
        ring.buffer_warmup_bar(
            35,
            OhlcvBar {
                bar_open_ms: base,
                open: 100.0,
                high: 101.0,
                low: 99.0,
                close: 100.5,
                turnover: 1_035.0,
            },
        )
        .expect("buffer sym 35 m0");
        let committed = ring.commit_ready_warmup_minutes();
        assert_eq!(
            committed,
            (0..5).map(|step| base + (step + 1) * MINUTE_MS).collect::<Vec<_>>()
        );
        assert_eq!(ring.warmup_buffered_minutes(), 0);
        assert_eq!(ring.min_len(), 5);
        for s in 0..36 {
            let slice = ring.ring_slice(s).expect("slice");
            assert_eq!(slice.len(), 5);
            for (step, bar) in slice.iter().enumerate() {
                assert_eq!(bar.bar_open_ms, base + (step as i64) * MINUTE_MS);
                assert!((bar.turnover - (1_000.0 + s as f64)).abs() < 1e-12);
            }
        }

        // Live bars continue cleanly after warmup with push_live_bar + grace window intact.
        let live_open = base + 5 * MINUTE_MS;
        for s in 0..35 {
            assert_eq!(
                ring.push_live_bar(
                    s,
                    OhlcvBar {
                        bar_open_ms: live_open,
                        open: 105.0,
                        high: 106.0,
                        low: 104.0,
                        close: 105.5,
                        turnover: 500.0,
                    },
                )
                .expect("live"),
                None
            );
        }
        assert_eq!(ring.flush_if_grace_elapsed(live_open + MINUTE_MS + 1_499), None);
        assert_eq!(
            ring.flush_if_grace_elapsed(live_open + MINUTE_MS + 1_500),
            Some(live_open + MINUTE_MS)
        );
        assert_eq!(ring.min_len(), 6);
    }
}
