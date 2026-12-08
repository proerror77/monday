use std::collections::VecDeque;

use crate::GbdtWickError;

pub const ROLLING_WINDOW: usize = 200;
pub const ROLLING_MIN_SAMPLES: usize = 20;
pub const ROLLING_QUANTILE: f64 = 0.50;
pub const ROLLING_FALLBACK_THRESHOLD: f64 = 0.50;

#[derive(Debug, Clone, PartialEq)]
pub struct RollingQuantileGate {
    window: usize,
    min_samples: usize,
    quantile: f64,
    fallback_threshold: f64,
    scores: VecDeque<f64>,
    cached_threshold: f64,
}

impl RollingQuantileGate {
    pub fn new(seed_scores: &[f64]) -> Result<Self, GbdtWickError> {
        let mut scores = VecDeque::with_capacity(ROLLING_WINDOW);
        let start = seed_scores.len().saturating_sub(ROLLING_WINDOW);
        for (idx, &val) in seed_scores[start..].iter().enumerate() {
            if !val.is_finite() || !(0.0..=1.0).contains(&val) {
                return Err(GbdtWickError::InvalidRollingQuantile(format!(
                    "seed_scores[{}]={val} must be finite within [0.0, 1.0]",
                    start + idx
                )));
            }
            scores.push_back(val);
        }
        let mut gate = Self {
            window: ROLLING_WINDOW,
            min_samples: ROLLING_MIN_SAMPLES,
            quantile: ROLLING_QUANTILE,
            fallback_threshold: ROLLING_FALLBACK_THRESHOLD,
            scores,
            cached_threshold: ROLLING_FALLBACK_THRESHOLD,
        };
        gate.recompute_cached_threshold();
        Ok(gate)
    }

    pub fn len(&self) -> usize {
        self.scores.len()
    }

    pub fn is_empty(&self) -> bool {
        self.scores.is_empty()
    }

    pub fn as_vec(&self) -> Vec<f64> {
        self.scores.iter().copied().collect()
    }

    #[inline]
    pub fn threshold(&self) -> f64 {
        self.cached_threshold
    }

    fn recompute_cached_threshold(&mut self) {
        let n = self.scores.len();
        if n < self.min_samples {
            self.cached_threshold = self.fallback_threshold;
            return;
        }
        let mut buf = [0.0_f64; ROLLING_WINDOW];
        for (dst, &src) in buf[..n].iter_mut().zip(self.scores.iter()) {
            *dst = src;
        }
        let sorted = &mut buf[..n];
        sorted.sort_by(f64::total_cmp);
        self.cached_threshold = numpy_linear_quantile(sorted, self.quantile);
    }

    pub fn record_entry_fill(&mut self, score: f64) -> Result<(), GbdtWickError> {
        if !score.is_finite() || !(0.0..=1.0).contains(&score) {
            return Err(GbdtWickError::InvalidRollingQuantile(format!(
                "entry fill score {score} must be finite within [0.0, 1.0]"
            )));
        }
        if self.scores.len() >= self.window {
            self.scores.pop_front();
        }
        self.scores.push_back(score);
        self.recompute_cached_threshold();
        Ok(())
    }
}

pub fn numpy_linear_quantile(sorted: &[f64], q: f64) -> f64 {
    debug_assert!(!sorted.is_empty());
    let n = sorted.len();
    if n == 1 {
        return sorted[0];
    }
    let pos = q * ((n - 1) as f64);
    let lo = pos.floor() as usize;
    let hi = pos.ceil() as usize;
    let frac = pos - (lo as f64);
    sorted[lo] + frac * (sorted[hi] - sorted[lo])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fallback_below_20_entries() {
        let gate = RollingQuantileGate::new(&[0.8; 19]).expect("gate");
        assert_eq!(gate.threshold(), 0.5);
    }

    #[test]
    fn linear_interpolation_matches_numpy() {
        let seeds: Vec<f64> = (1..=20).map(|i| (i as f64) / 100.0).collect();
        let gate = RollingQuantileGate::new(&seeds).expect("gate");
        // Median of 0.01..=0.20 is (0.10 + 0.11) / 2 = 0.105
        assert!((gate.threshold() - 0.105).abs() < 1e-12);
    }

    #[test]
    fn evicts_oldest_beyond_200_entries() {
        let mut gate = RollingQuantileGate::new(&[0.2; 200]).expect("gate");
        assert!((gate.threshold() - 0.2).abs() < 1e-12);
        for _ in 0..200 {
            gate.record_entry_fill(0.8).expect("record");
        }
        assert_eq!(gate.len(), 200);
        assert!((gate.threshold() - 0.8).abs() < 1e-12);
    }
}
