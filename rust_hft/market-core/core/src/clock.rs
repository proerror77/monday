//! Zero-cost monomorphized clock abstraction for deterministic replay and testing.
//!
//! Hot-path components must never use `Arc<dyn Clock>` or `&dyn Clock`. Instead, accept an
//! explicit [`Timestamp`] or parameterize over `C: Clock = SystemClock` (a zero-sized type).

use crate::Timestamp;
use std::time::{SystemTime, UNIX_EPOCH};

/// Monomorphized wall-clock source returning Unix timestamps in microseconds.
pub trait Clock: Copy + Send + Sync + 'static {
    /// Current Unix timestamp in microseconds.
    fn now_micros(&self) -> Timestamp;

    /// Current Unix timestamp in milliseconds.
    #[inline]
    fn now_millis(&self) -> u64 {
        self.now_micros() / 1_000
    }

    /// Current Unix timestamp in whole seconds.
    #[inline]
    fn now_secs(&self) -> u64 {
        self.now_micros() / 1_000_000
    }
}

/// Zero-sized production wall-clock implementation backed by [`SystemTime::now`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SystemClock;

const _: () = assert!(std::mem::size_of::<SystemClock>() == 0);

impl Clock for SystemClock {
    #[inline]
    #[expect(
        clippy::disallowed_methods,
        reason = "SystemClock is the single canonical wall-clock boundary implementation in hft-core"
    )]
    fn now_micros(&self) -> Timestamp {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_micros() as Timestamp
    }
}

/// Deterministic fixed clock for unit tests and offline replay.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FixedClock(pub Timestamp);

impl FixedClock {
    /// Create a fixed clock pinned to `micros` since Unix epoch.
    pub const fn new(micros: Timestamp) -> Self {
        Self(micros)
    }
}

impl Clock for FixedClock {
    #[inline]
    fn now_micros(&self) -> Timestamp {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_clock_is_zero_sized() {
        assert_eq!(std::mem::size_of::<SystemClock>(), 0);
        assert!(SystemClock.now_micros() > 0);
    }

    #[test]
    fn fixed_clock_returns_exact_units() {
        let clock = FixedClock::new(1_700_000_123_456_789);
        assert_eq!(clock.now_micros(), 1_700_000_123_456_789);
        assert_eq!(clock.now_millis(), 1_700_000_123_456);
        assert_eq!(clock.now_secs(), 1_700_000_123);
    }
}
