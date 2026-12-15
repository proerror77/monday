//! Frozen inference writes one scalar per row, preserving input order.
//! Strategies own filtering, mapping rows back to symbols, and thresholds.

use crate::gbdt::PreparedLightGbmEnsemble;
use crate::model::PreparedCexBaselineModel;

/// The caller owns both buffers. Discard all outputs on error.
/// Each implementation retains its own input precision and missing-value policy.
pub trait FrozenBatch<const WIDTH: usize> {
    type Input;

    fn score_into(&self, rows: &[[Self::Input; WIDTH]], out: &mut [f64]) -> Result<(), String>;
}

impl<const WIDTH: usize> FrozenBatch<WIDTH> for PreparedLightGbmEnsemble {
    type Input = f32;

    /// Non-finite inputs map to zero, matching the trained ensemble.
    fn score_into(&self, rows: &[[f32; WIDTH]], out: &mut [f64]) -> Result<(), String> {
        self.predict_mapped(rows, out, |score| score.ensemble_score)
    }
}

impl<const WIDTH: usize> FrozenBatch<WIDTH> for PreparedCexBaselineModel {
    type Input = f64;

    /// Preserve strict validation and the training precision of each baseline.
    fn score_into(&self, rows: &[[f64; WIDTH]], out: &mut [f64]) -> Result<(), String> {
        if rows.len() != out.len() || WIDTH != self.input_dim() {
            return Err("prepared model batch shape is invalid".into());
        }
        for (row, score) in rows.iter().zip(out) {
            *score = self.predict(row)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::CexBaselineModelV1;

    #[test]
    fn prepared_ridge_retains_precision_order_and_strict_input_validation() {
        let model = CexBaselineModelV1::Ridge {
            intercept: 1.0,
            means: vec![0.0, 0.0],
            scales: vec![1.0, 1.0],
            coefficients: vec![3.0, -2.0],
        }
        .prepare_inference(2)
        .unwrap();
        let rows = [[1.0 + 1e-9, 2.0], [1.0, 2.0]];
        let mut scores = [0.0; 2];
        model.score_into(&rows, &mut scores).unwrap();
        assert_ne!(scores[0], scores[1]);
        assert_eq!(scores, rows.map(|row| model.predict(&row).unwrap()));
        assert!(model.score_into(&rows, &mut []).is_err());
        assert!(model.score_into(&[[1.0]], &mut [0.0]).is_err());
        assert!(model.score_into(&[[1.0, f64::NAN]], &mut [0.0]).is_err());
        model.score_into(&[] as &[[f64; 2]], &mut []).unwrap();
    }
}
