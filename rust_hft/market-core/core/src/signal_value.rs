//! Finite-checked lightweight numeric signal value convention.
//!
//! Represents an optional finite `f64` signal output so callers distinguish
//! invalid/uninitialized/non-finite signals from numeric `0.0` at zero runtime cost.

#![forbid(unsafe_code)]

use serde::{Deserialize, Serialize};

/// Lightweight zero-cost signal value carrying only finite `f64` payloads.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SignalValue(Option<f64>);

impl SignalValue {
    /// Construct a signal value; non-finite (`NaN`, `±inf`) inputs become invalid (`None`).
    #[inline]
    pub fn new(value: f64) -> Self {
        Self(value.is_finite().then_some(value))
    }

    /// Construct an invalid (absent) signal value.
    #[inline]
    pub const fn invalid() -> Self {
        Self(None)
    }

    /// Returns `true` when this signal holds a finite value.
    #[inline]
    pub const fn is_valid(&self) -> bool {
        self.0.is_some()
    }

    /// Borrow/extract the underlying finite value, or `None` when invalid.
    #[inline]
    pub const fn as_option(&self) -> Option<f64> {
        self.0
    }

    /// Return the inner finite value, or `default` when invalid.
    #[inline]
    pub fn unwrap_or(self, default: f64) -> f64 {
        self.0.unwrap_or(default)
    }

    /// Return the inner finite value, or compute a fallback lazily when invalid.
    #[inline]
    pub fn unwrap_or_else<F: FnOnce() -> f64>(self, f: F) -> f64 {
        self.0.unwrap_or_else(f)
    }
}

impl From<f64> for SignalValue {
    #[inline]
    fn from(value: f64) -> Self {
        Self::new(value)
    }
}

#[cfg(test)]
mod tests {
    use super::SignalValue;

    #[test]
    fn finite_values_are_valid_and_non_finite_values_are_invalid() {
        let zero = SignalValue::new(0.0);
        assert!(zero.is_valid());
        assert_eq!(zero.as_option(), Some(0.0));
        assert_eq!(zero.unwrap_or(1.0), 0.0);

        let finite = SignalValue::from(-42.5);
        assert!(finite.is_valid());
        assert_eq!(finite.as_option(), Some(-42.5));
        assert_eq!(finite.unwrap_or_else(|| 99.0), -42.5);

        for invalid in [
            SignalValue::invalid(),
            SignalValue::default(),
            SignalValue::new(f64::NAN),
            SignalValue::new(f64::INFINITY),
            SignalValue::new(f64::NEG_INFINITY),
        ] {
            assert!(!invalid.is_valid());
            assert_eq!(invalid.as_option(), None);
            assert_eq!(invalid.unwrap_or(7.5), 7.5);
            assert_eq!(invalid.unwrap_or_else(|| -3.25), -3.25);
        }
    }
}
