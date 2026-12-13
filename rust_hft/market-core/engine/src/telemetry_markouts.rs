//! Lock-free, cache-line-aligned atomic surface for matured multi-horizon fill markouts.
//!
//! Single-writer `Engine` publishes exact 6-dp micro-bps (`value * 1_000_000`) through a
//! 4-slot cache-line-aligned versioned seqlock ring (wait-free writer, 100% tear-free
//! lock-free reader). Cold HTTP `/metrics.json` readers obtain a consistent
//! [`FillMarkoutSnapshot`] without acquiring `Mutex<Engine>`.

#![forbid(unsafe_code)]

use crate::markouts::{format_markout_bps, FillMarkoutSnapshot, MARKOUT_HORIZON_COUNT};
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;
use std::sync::atomic::{fence, AtomicI64, AtomicU64, Ordering};

const MICRO_BPS_SCALE: i64 = 1_000_000;
const SLOT_COUNT: usize = 4;

#[inline]
fn decimal_to_micro_bps(value: Decimal) -> i64 {
    let rounded = value.round_dp(6);
    let scaled = rounded
        .checked_mul(Decimal::from(MICRO_BPS_SCALE))
        .map(|d| d.trunc());
    match scaled.and_then(|d| d.to_i64()) {
        Some(v) => v,
        None if rounded.is_sign_negative() => i64::MIN,
        None => i64::MAX,
    }
}

#[inline]
fn format_micro_bps(micro_bps: i64) -> String {
    if micro_bps == 0 {
        return "0".to_string();
    }
    format_markout_bps(Decimal::from_i128_with_scale(i128::from(micro_bps), 6))
}

/// One 64-byte cache-line slot holding one consistent horizon snapshot + version tag.
#[repr(align(64))]
#[derive(Debug, Default)]
struct MarkoutTelemetrySlot {
    seq: AtomicU64,
    sample_count: AtomicU64,
    horizons_micro_bps: [AtomicI64; MARKOUT_HORIZON_COUNT],
}

/// Cache-line-aligned lock-free atomic snapshot of matured `[0, 1, 2, 4, 8, 16]s` fill markouts.
#[repr(align(64))]
#[derive(Debug, Default)]
pub struct MarkoutTelemetryAtomic {
    latest_version: AtomicU64,
    latest_sample_count: AtomicU64,
    overflow_evicted_count: AtomicU64,
    dropped_stale_count: AtomicU64,
    slots: [MarkoutTelemetrySlot; SLOT_COUNT],
}

impl MarkoutTelemetryAtomic {
    /// Publishes the latest matured horizon means and `sample_count` (wait-free single writer).
    #[inline]
    pub fn publish(&self, means: [Decimal; MARKOUT_HORIZON_COUNT], sample_count: u64) {
        let scaled = [
            decimal_to_micro_bps(means[0]),
            decimal_to_micro_bps(means[1]),
            decimal_to_micro_bps(means[2]),
            decimal_to_micro_bps(means[3]),
            decimal_to_micro_bps(means[4]),
            decimal_to_micro_bps(means[5]),
        ];
        let next_ver = self.latest_version.load(Ordering::Relaxed).wrapping_add(1);
        let ver = if next_ver == 0 { 1 } else { next_ver };
        let slot = &self.slots[(ver as usize) & (SLOT_COUNT - 1)];
        let odd_seq = ver.wrapping_mul(2).wrapping_sub(1);
        let even_seq = ver.wrapping_mul(2);

        slot.seq.store(odd_seq, Ordering::Release);
        fence(Ordering::Release);
        for (dst, val) in slot.horizons_micro_bps.iter().zip(scaled) {
            dst.store(val, Ordering::Relaxed);
        }
        slot.sample_count.store(sample_count, Ordering::Relaxed);
        slot.seq.store(even_seq, Ordering::Release);
        self.latest_sample_count
            .store(sample_count, Ordering::Relaxed);
        self.latest_version.store(ver, Ordering::Release);
    }

    /// Records monotonic markout ring overflow and stale-drop diagnostic counts.
    #[inline]
    pub fn set_diagnostics(&self, overflow_evicted: u64, dropped_stale: u64) {
        self.overflow_evicted_count
            .store(overflow_evicted, Ordering::Relaxed);
        self.dropped_stale_count
            .store(dropped_stale, Ordering::Relaxed);
    }

    /// Lock-free, 100% tear-free snapshot of matured fill markouts (`None` when `sample_count == 0`).
    pub fn snapshot(&self) -> Option<FillMarkoutSnapshot> {
        let mut attempts = 0_u32;
        loop {
            let ver = self.latest_version.load(Ordering::Acquire);
            if ver == 0 {
                return None;
            }
            let expected_seq = ver.wrapping_mul(2);
            let slot = &self.slots[(ver as usize) & (SLOT_COUNT - 1)];
            let seq1 = slot.seq.load(Ordering::Acquire);
            if seq1 == expected_seq {
                let sample_count = slot.sample_count.load(Ordering::Relaxed);
                let mut micro = [0_i64; MARKOUT_HORIZON_COUNT];
                for (dst, src) in micro.iter_mut().zip(&slot.horizons_micro_bps) {
                    *dst = src.load(Ordering::Relaxed);
                }
                fence(Ordering::Acquire);
                let seq2 = slot.seq.load(Ordering::Acquire);
                if seq1 == seq2 {
                    return Self::build_snapshot(micro, sample_count);
                }
            }
            attempts = attempts.wrapping_add(1);
            if attempts.is_multiple_of(16) {
                std::thread::yield_now();
            } else {
                std::hint::spin_loop();
            }
        }
    }

    #[inline]
    fn build_snapshot(
        micro: [i64; MARKOUT_HORIZON_COUNT],
        sample_count: u64,
    ) -> Option<FillMarkoutSnapshot> {
        if sample_count == 0 {
            return None;
        }
        Some(FillMarkoutSnapshot {
            h0s: format_micro_bps(micro[0]),
            h1s: format_micro_bps(micro[1]),
            h2s: format_micro_bps(micro[2]),
            h4s: format_micro_bps(micro[3]),
            h8s: format_micro_bps(micro[4]),
            h16s: format_micro_bps(micro[5]),
            sample_count,
        })
    }

    #[inline]
    pub fn sample_count(&self) -> u64 {
        self.latest_sample_count.load(Ordering::Acquire)
    }

    #[inline]
    pub fn overflow_evicted_count(&self) -> u64 {
        self.overflow_evicted_count.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn dropped_stale_count(&self) -> u64 {
        self.dropped_stale_count.load(Ordering::Relaxed)
    }
}
