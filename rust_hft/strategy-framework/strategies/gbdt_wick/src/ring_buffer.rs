use std::collections::{BTreeMap, VecDeque};

use serde::{Deserialize, Serialize};

use crate::config::{EXPECTED_SYMBOL_COUNT, FROZEN_GRACE_WINDOW_MS, REQUIRED_ANCHOR_SYMBOL};
use crate::features::{np_maximum, WICK_RANGE_THRESHOLD};
use crate::GbdtWickError;

pub const RING_CAPACITY: usize = 1_600;
pub const WARMUP_BARS_REQUIRED: usize = 1_445;
pub const MINUTE_MS: i64 = 60_000;

const SOA_CAP: usize = 2_048;
const SOA_MASK: usize = SOA_CAP - 1;
const WICK_CAP: usize = 64;
const WICK_MASK: usize = WICK_CAP - 1;
const REANCHOR_INTERVAL: u16 = 1_440;

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Dd {
    hi: f64,
    lo: f64,
}

#[inline]
fn two_sum(a: f64, b: f64) -> (f64, f64) {
    let s = a + b;
    let bb = s - a;
    let e = (a - (s - bb)) + (b - bb);
    (s, e)
}

impl Dd {
    #[inline]
    fn from_f64(x: f64) -> Self {
        Self { hi: x, lo: 0.0 }
    }

    #[inline]
    fn add_f64(self, b: f64) -> Self {
        let (s, e) = two_sum(self.hi, b);
        let lo = self.lo + e;
        let (hi, lo2) = two_sum(s, lo);
        Self { hi, lo: lo2 }
    }

    #[inline]
    fn sub_f64(self, b: f64) -> Self {
        self.add_f64(-b)
    }

    #[inline]
    fn add(self, other: Self) -> Self {
        let (s1, s2) = two_sum(self.hi, other.hi);
        let (t1, t2) = two_sum(self.lo, other.lo);
        let c = s2 + t1;
        let (v1, v2) = two_sum(s1, c);
        let (hi, lo) = two_sum(v1, t2 + v2);
        Self { hi, lo }
    }

    #[inline]
    fn sub(self, other: Self) -> Self {
        self.add(Self {
            hi: -other.hi,
            lo: -other.lo,
        })
    }

    #[inline]
    fn sq_f64(x: f64) -> Self {
        let p = x * x;
        let e = x.mul_add(x, -p);
        Self { hi: p, lo: e }
    }

    #[inline]
    fn mul(self, other: Self) -> Self {
        let p = self.hi * other.hi;
        let e = self.hi.mul_add(other.hi, -p) + (self.hi * other.lo + self.lo * other.hi);
        let (hi, lo) = two_sum(p, e);
        Self { hi, lo }
    }

    #[inline]
    fn div_f64(self, d: f64) -> Self {
        let q1 = self.hi / d;
        let p = q1 * d;
        let pe = q1.mul_add(d, -p);
        let r = self.sub(Self { hi: p, lo: pe });
        let q2 = r.hi / d;
        let (hi, lo) = two_sum(q1, q2);
        Self { hi, lo }
    }

    #[inline]
    fn to_f64(self) -> f64 {
        self.hi + self.lo
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct SlidingSum {
    sum: Dd,
    finite_count: u16,
    pos_inf: u16,
    neg_inf: u16,
}

impl SlidingSum {
    #[inline]
    fn add(&mut self, x: f64) {
        if x.is_finite() {
            self.sum = self.sum.add_f64(x);
            self.finite_count += 1;
        } else if x.is_infinite() {
            if x.is_sign_positive() {
                self.pos_inf += 1;
            } else {
                self.neg_inf += 1;
            }
        }
    }

    #[inline]
    fn remove(&mut self, x: f64) {
        if x.is_finite() {
            self.sum = self.sum.sub_f64(x);
            self.finite_count -= 1;
        } else if x.is_infinite() {
            if x.is_sign_positive() {
                self.pos_inf -= 1;
            } else {
                self.neg_inf -= 1;
            }
        }
    }

    #[inline]
    pub(crate) fn mean(&self) -> f64 {
        if self.pos_inf > 0 && self.neg_inf > 0 {
            f64::NAN
        } else if self.pos_inf > 0 {
            f64::INFINITY
        } else if self.neg_inf > 0 {
            f64::NEG_INFINITY
        } else if self.finite_count == 0 {
            f64::NAN
        } else {
            self.sum.to_f64() / f64::from(self.finite_count)
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct SlidingVar {
    sum_dx: Dd,
    sum_dx2: Dd,
    finite_count: u16,
    pos_inf: u16,
    neg_inf: u16,
}

impl SlidingVar {
    #[inline]
    fn add(&mut self, x: f64, c_ref: f64) {
        if x.is_finite() {
            let dx = x - c_ref;
            self.sum_dx = self.sum_dx.add_f64(dx);
            self.sum_dx2 = self.sum_dx2.add(Dd::sq_f64(dx));
            self.finite_count += 1;
        } else if x.is_infinite() {
            if x.is_sign_positive() {
                self.pos_inf += 1;
            } else {
                self.neg_inf += 1;
            }
        }
    }

    #[inline]
    fn remove(&mut self, x: f64, c_ref: f64) {
        if x.is_finite() {
            let dx = x - c_ref;
            self.sum_dx = self.sum_dx.sub_f64(dx);
            self.sum_dx2 = self.sum_dx2.sub(Dd::sq_f64(dx));
            self.finite_count -= 1;
        } else if x.is_infinite() {
            if x.is_sign_positive() {
                self.pos_inf -= 1;
            } else {
                self.neg_inf -= 1;
            }
        }
    }

    #[inline]
    pub(crate) fn zscore_parts(&self, c_last: f64, c_ref: f64) -> (f64, f64) {
        if self.pos_inf > 0 || self.neg_inf > 0 || self.finite_count == 0 {
            return (f64::NAN, f64::NAN);
        }
        let n = f64::from(self.finite_count);
        let mean_dx = self.sum_dx.div_f64(n);
        let diff = if c_last.is_finite() {
            Dd::from_f64(c_last - c_ref).sub(mean_dx).to_f64()
        } else {
            c_last - Dd::from_f64(c_ref).add(mean_dx).to_f64()
        };
        let sq_correction = self.sum_dx.mul(self.sum_dx).div_f64(n);
        let sq_sum = self.sum_dx2.sub(sq_correction).to_f64();
        let std = (sq_sum / n).max(0.0).sqrt();
        (diff, std)
    }
}

/// Compact per-symbol hot summary (~340 B × 36 ≈ 12 KiB, 100% L1d-resident during feature readout).
#[derive(Debug, Clone)]
pub(crate) struct SymbolHotState {
    pub(crate) c_last: f64,
    pub(crate) r1m: f64,
    pub(crate) r5m: f64,
    pub(crate) r15m: f64,
    pub(crate) r60m: f64,
    pub(crate) r240m: f64,
    pub(crate) r1440m: f64,
    pub(crate) atr15: SlidingSum,
    pub(crate) atr60: SlidingSum,
    pub(crate) atr240: SlidingSum,
    pub(crate) atr1440: SlidingSum,
    pub(crate) tv5: SlidingSum,
    pub(crate) tv15: SlidingSum,
    pub(crate) tv60: SlidingSum,
    pub(crate) tv240: SlidingSum,
    pub(crate) tv1440: SlidingSum,
    pub(crate) c_ref: f64,
    pub(crate) c_ref_initialized: bool,
    pub(crate) var60: SlidingVar,
    pub(crate) var240: SlidingVar,
    pub(crate) hi240: f64,
    pub(crate) lo240: f64,
    pub(crate) consec_streak: i8,
    pub(crate) wick5: u16,
    pub(crate) wick15: u16,
    pub(crate) wick60: u16,
}

impl Default for SymbolHotState {
    fn default() -> Self {
        Self {
            c_last: f64::NAN,
            r1m: f64::NAN,
            r5m: f64::NAN,
            r15m: f64::NAN,
            r60m: f64::NAN,
            r240m: f64::NAN,
            r1440m: f64::NAN,
            atr15: SlidingSum::default(),
            atr60: SlidingSum::default(),
            atr240: SlidingSum::default(),
            atr1440: SlidingSum::default(),
            tv5: SlidingSum::default(),
            tv15: SlidingSum::default(),
            tv60: SlidingSum::default(),
            tv240: SlidingSum::default(),
            tv1440: SlidingSum::default(),
            c_ref: 0.0,
            c_ref_initialized: false,
            var60: SlidingVar::default(),
            var240: SlidingVar::default(),
            hi240: f64::NAN,
            lo240: f64::NAN,
            consec_streak: 0,
            wick5: 0,
            wick15: 0,
            wick60: 0,
        }
    }
}

/// Cold SoA ring columns & monotonic deques touched only on `push_bar_unchecked`.
#[derive(Debug, Clone)]
struct SymbolHistoryCols {
    write_pos: usize,
    seq: u64,
    bars_since_reanchor: u16,
    close: [f64; SOA_CAP],
    ln_close: [f64; SOA_CAP],
    hl: [f64; SOA_CAP],
    turnover: [f64; SOA_CAP],
    wick_ring: [u8; WICK_CAP],
    max_high_240: VecDeque<(u64, f64)>,
    min_low_240: VecDeque<(u64, f64)>,
}

impl SymbolHistoryCols {
    fn new() -> Self {
        Self {
            write_pos: 0,
            seq: 0,
            bars_since_reanchor: 0,
            close: [0.0; SOA_CAP],
            ln_close: [0.0; SOA_CAP],
            hl: [0.0; SOA_CAP],
            turnover: [0.0; SOA_CAP],
            wick_ring: [0; WICK_CAP],
            max_high_240: VecDeque::with_capacity(256),
            min_low_240: VecDeque::with_capacity(256),
        }
    }

    #[inline]
    fn push(&mut self, hot: &mut SymbolHotState, bar: OhlcvBar) {
        let old_len = self.write_pos;
        let idx = old_len & SOA_MASK;

        let hl = 1e4 * (bar.high - bar.low) / np_maximum(bar.open, 1e-12);
        let ln_c = np_maximum(bar.close, 1e-12).ln();
        let denom = np_maximum(bar.open, 1e-12);
        let down_wick = (bar.open - bar.low) / denom >= WICK_RANGE_THRESHOLD;
        let up_wick = (bar.high - bar.open) / denom >= WICK_RANGE_THRESHOLD;
        let w_flag = u8::from(down_wick || up_wick);

        // Update sliding sums for hl (atr 15, 60, 240, 1440)
        hot.atr15.add(hl);
        if old_len >= 15 {
            hot.atr15.remove(self.hl[(old_len - 15) & SOA_MASK]);
        }
        hot.atr60.add(hl);
        if old_len >= 60 {
            hot.atr60.remove(self.hl[(old_len - 60) & SOA_MASK]);
        }
        hot.atr240.add(hl);
        if old_len >= 240 {
            hot.atr240.remove(self.hl[(old_len - 240) & SOA_MASK]);
        }
        hot.atr1440.add(hl);
        if old_len >= 1_440 {
            hot.atr1440.remove(self.hl[(old_len - 1_440) & SOA_MASK]);
        }

        // Update sliding sums for turnover (5, 15, 60, 240, 1440)
        hot.tv5.add(bar.turnover);
        if old_len >= 5 {
            hot.tv5.remove(self.turnover[(old_len - 5) & SOA_MASK]);
        }
        hot.tv15.add(bar.turnover);
        if old_len >= 15 {
            hot.tv15.remove(self.turnover[(old_len - 15) & SOA_MASK]);
        }
        hot.tv60.add(bar.turnover);
        if old_len >= 60 {
            hot.tv60.remove(self.turnover[(old_len - 60) & SOA_MASK]);
        }
        hot.tv240.add(bar.turnover);
        if old_len >= 240 {
            hot.tv240.remove(self.turnover[(old_len - 240) & SOA_MASK]);
        }
        hot.tv1440.add(bar.turnover);
        if old_len >= 1_440 {
            hot.tv1440
                .remove(self.turnover[(old_len - 1_440) & SOA_MASK]);
        }

        // Store derived columns in SoA rings before variance re-anchor check
        self.close[idx] = bar.close;
        self.ln_close[idx] = ln_c;
        self.hl[idx] = hl;
        self.turnover[idx] = bar.turnover;

        // Update shifted double-double sliding variance (z60 & z240)
        if !hot.c_ref_initialized && bar.close.is_finite() {
            hot.c_ref = bar.close;
            hot.c_ref_initialized = true;
            self.bars_since_reanchor = 0;
        }
        self.bars_since_reanchor = self.bars_since_reanchor.saturating_add(1);
        let need_reanchor = bar.close.is_finite()
            && hot.c_ref_initialized
            && (self.bars_since_reanchor >= REANCHOR_INTERVAL
                || (bar.close - hot.c_ref).abs() > hot.c_ref.abs().max(1.0));
        if need_reanchor {
            let new_len = old_len + 1;
            hot.c_ref = bar.close;
            self.bars_since_reanchor = 0;
            let mut v60 = SlidingVar::default();
            let mut v240 = SlidingVar::default();
            let win240 = new_len.min(240);
            let start240 = new_len - win240;
            let start60 = new_len.saturating_sub(60);
            for pos in start240..new_len {
                let c = self.close[pos & SOA_MASK];
                v240.add(c, hot.c_ref);
                if pos >= start60 {
                    v60.add(c, hot.c_ref);
                }
            }
            hot.var60 = v60;
            hot.var240 = v240;
        } else {
            let c_ref = hot.c_ref;
            hot.var60.add(bar.close, c_ref);
            if old_len >= 60 {
                hot.var60
                    .remove(self.close[(old_len - 60) & SOA_MASK], c_ref);
            }
            hot.var240.add(bar.close, c_ref);
            if old_len >= 240 {
                hot.var240
                    .remove(self.close[(old_len - 240) & SOA_MASK], c_ref);
            }
        }

        // Update exact monotonic deques for hi240 & lo240
        let seq = self.seq;
        self.seq = seq + 1;
        while let Some(&(front_seq, _)) = self.max_high_240.front() {
            if front_seq + 240 <= seq {
                self.max_high_240.pop_front();
            } else {
                break;
            }
        }
        if !bar.high.is_nan() {
            while let Some(&(_, back_val)) = self.max_high_240.back() {
                if back_val <= bar.high {
                    self.max_high_240.pop_back();
                } else {
                    break;
                }
            }
            self.max_high_240.push_back((seq, bar.high));
        }
        hot.hi240 = self.max_high_240.front().map_or(f64::NAN, |&(_, v)| v);

        while let Some(&(front_seq, _)) = self.min_low_240.front() {
            if front_seq + 240 <= seq {
                self.min_low_240.pop_front();
            } else {
                break;
            }
        }
        if !bar.low.is_nan() {
            while let Some(&(_, back_val)) = self.min_low_240.back() {
                if back_val >= bar.low {
                    self.min_low_240.pop_back();
                } else {
                    break;
                }
            }
            self.min_low_240.push_back((seq, bar.low));
        }
        hot.lo240 = self.min_low_240.front().map_or(f64::NAN, |&(_, v)| v);

        // Update O(1) consecutive bar streak (capped at +/-30, exact match to 30-bar loop)
        if bar.close > bar.open {
            hot.consec_streak = if hot.consec_streak > 0 {
                (hot.consec_streak + 1).min(30)
            } else {
                1
            };
        } else if bar.close < bar.open {
            hot.consec_streak = if hot.consec_streak < 0 {
                (hot.consec_streak - 1).max(-30)
            } else {
                -1
            };
        } else {
            hot.consec_streak = 0;
        }

        // Update O(1) sliding wick counts (5, 15, 60)
        hot.wick5 += u16::from(w_flag);
        if old_len >= 5 {
            hot.wick5 -= u16::from(self.wick_ring[(old_len - 5) & WICK_MASK]);
        }
        hot.wick15 += u16::from(w_flag);
        if old_len >= 15 {
            hot.wick15 -= u16::from(self.wick_ring[(old_len - 15) & WICK_MASK]);
        }
        hot.wick60 += u16::from(w_flag);
        if old_len >= 60 {
            hot.wick60 -= u16::from(self.wick_ring[(old_len - 60) & WICK_MASK]);
        }
        self.wick_ring[old_len & WICK_MASK] = w_flag;

        // Update precomputed log returns once warmup lags exist
        hot.c_last = bar.close;
        if old_len >= 1_440 {
            hot.r1m = 1e4 * (ln_c - self.ln_close[(old_len - 1) & SOA_MASK]);
            hot.r5m = 1e4 * (ln_c - self.ln_close[(old_len - 5) & SOA_MASK]);
            hot.r15m = 1e4 * (ln_c - self.ln_close[(old_len - 15) & SOA_MASK]);
            hot.r60m = 1e4 * (ln_c - self.ln_close[(old_len - 60) & SOA_MASK]);
            hot.r240m = 1e4 * (ln_c - self.ln_close[(old_len - 240) & SOA_MASK]);
            hot.r1440m = 1e4 * (ln_c - self.ln_close[(old_len - 1_440) & SOA_MASK]);
        }

        self.write_pos = old_len + 1;
    }
}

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
    hot: Vec<SymbolHotState>,
    hist: Vec<Box<SymbolHistoryCols>>,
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
        let hot = vec![SymbolHotState::default(); n];
        let hist = (0..n).map(|_| Box::new(SymbolHistoryCols::new())).collect();
        Ok(Self {
            symbols,
            btc_idx,
            grace_window_ms,
            rings,
            hot,
            hist,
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

    #[inline]
    pub(crate) fn hot_states(&self) -> &[SymbolHotState] {
        &self.hot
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
    pub fn push_warmup_bar(&mut self, sym_idx: usize, bar: OhlcvBar) -> Result<(), GbdtWickError> {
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
        self.hist[sym_idx].push(&mut self.hot[sym_idx], bar);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ESTABLISHED_ALL_36;

    fn make_ring() -> MultiSymbolBarRing {
        let symbols = ESTABLISHED_ALL_36
            .iter()
            .map(|s| (*s).to_string())
            .collect();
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
        let filled = ring
            .ring_slice(35)
            .expect("slice")
            .back()
            .copied()
            .expect("bar");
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
            (0..5)
                .map(|step| base + (step + 1) * MINUTE_MS)
                .collect::<Vec<_>>()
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
        assert_eq!(
            ring.flush_if_grace_elapsed(live_open + MINUTE_MS + 1_499),
            None
        );
        assert_eq!(
            ring.flush_if_grace_elapsed(live_open + MINUTE_MS + 1_500),
            Some(live_open + MINUTE_MS)
        );
        assert_eq!(ring.min_len(), 6);
    }
}
