#![forbid(unsafe_code)]

use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const LIGHTGBM_ENSEMBLE_SCHEMA_V1: &str = "monday.lightgbm_ensemble.v1";
pub const STRATEGY_B_V2_SLEEVE_KEY: &str = "bps_200__long_only";
pub const STRATEGY_B_V2_SLEEVE_KEY_120: &str = "bps_120__long_only";
pub const MAX_MODEL_TEXT_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_TREES_PER_BOOSTER: usize = 1_024;
pub const MAX_LEAVES_PER_TREE: usize = 256;
pub const MAX_TOTAL_NODES: usize = 65_536;
pub const MAX_TREE_DEPTH: usize = 16;
pub const MAX_FEATURES: usize = 256;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LightGbmEnsembleV1 {
    pub schema_version: String,
    pub model_id: String,
    pub model_sha256: String,
    pub feature_names: Vec<String>,
    pub lgbm_clf_std_model: String,
    pub lgbm_clf_et_model: String,
    pub lgbm_reg_huber_model: String,
    pub rolling_seed_scores: Vec<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rolling_seed_scores_120: Option<Vec<f64>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct EnsembleScoreV1 {
    pub clf_std_prob: f64,
    pub clf_et_prob: f64,
    pub reg_huber_raw: f64,
    pub reg_huber_mapped: f64,
    pub ensemble_score: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PreparedLightGbmTree {
    pub split_feature: Vec<u16>,
    pub threshold: Vec<f64>,
    pub left_child: Vec<i32>,
    pub right_child: Vec<i32>,
    pub leaf_value: Vec<f64>,
    pub default_left: Vec<bool>,
}

/// Packed split node: threshold (`f32`) + feature index (`u8` in `u32` slot) = 8 B aligned,
/// enabling a single 64-bit load for both threshold and feature index.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq)]
struct FlatSplitNode {
    thresh: f32,
    feat: u32,
}

impl FlatSplitNode {
    #[inline]
    fn child(self, parent: usize, row: &[f32; 64]) -> usize {
        (parent << 1) | usize::from(row[self.feat as usize & 63] > self.thresh)
    }
}

/// Bounds are computed across sanitized rows, once per tile for all boosters.
struct Tile64<'a> {
    rows: &'a [[f32; 64]],
    min: [f32; 64],
    max: [f32; 64],
}

impl<'a> Tile64<'a> {
    fn new(rows: &'a [[f32; 64]]) -> Self {
        let mut min = rows[0];
        let mut max = min;
        for row in &rows[1..] {
            for i in 0..64 {
                min[i] = min[i].min(row[i]);
                max[i] = max[i].max(row[i]);
            }
        }
        Self { rows, min, max }
    }

    #[inline]
    fn common_branch(&self, split: FlatSplitNode) -> Option<usize> {
        let feature = split.feat as usize & 63;
        let left = self.max[feature] <= split.thresh;
        let right = self.min[feature] > split.thresh;
        (left || right).then_some(usize::from(right))
    }

    #[inline]
    fn add(&self, out: &mut [f64], eval: impl Fn(&[f32; 64]) -> f64) {
        for (row, value) in self.rows.iter().zip(out) {
            *value += eval(row);
        }
    }
}

/// Complete depth-4 flat tree layout (240 B/tree; each booster ~52 KiB < 42% of M3 128 KiB L1d)
/// for branchless, bounds-check-free evaluation in 100% safe Rust.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq)]
struct FlatDepth4Tree {
    l0: FlatSplitNode,
    l1: [FlatSplitNode; 2],
    l2: [FlatSplitNode; 4],
    l3: [FlatSplitNode; 8],
    leaves: [f64; 16],
}

/// Exact mathematically lossless `f64 -> f32` split threshold conversion:
/// for every finite `x: f32`, `f64::from(x) <= t` iff `x <= floor_f64_to_f32(t)`.
#[inline]
fn floor_f64_to_f32(t: f64) -> f32 {
    debug_assert!(t.is_finite());
    if t >= f64::from(f32::MAX) {
        return f32::MAX;
    }
    if t < f64::from(f32::MIN) {
        return f32::NEG_INFINITY;
    }
    let c = t as f32;
    if f64::from(c) <= t {
        c
    } else {
        c.next_down()
    }
}

impl FlatDepth4Tree {
    fn try_compile(tree: &PreparedLightGbmTree) -> Option<Self> {
        let zero_node = FlatSplitNode {
            thresh: 0.0,
            feat: 0,
        };
        let mut flat = Self {
            l0: zero_node,
            l1: [zero_node; 2],
            l2: [zero_node; 4],
            l3: [zero_node; 8],
            leaves: [0.0; 16],
        };
        let root: i32 = if tree.split_feature.is_empty() { -1 } else { 0 };
        flat.fill_subtree(tree, root, 0, 0)?;
        Some(flat)
    }

    fn fill_subtree(
        &mut self,
        tree: &PreparedLightGbmTree,
        node: i32,
        depth: usize,
        pos: usize,
    ) -> Option<()> {
        if node < 0 {
            let leaf_val = tree.leaf_value[(!node) as usize];
            let span = 1_usize << (4 - depth);
            let leaf_start = pos * span;
            for leaf in &mut self.leaves[leaf_start..(leaf_start + span)] {
                *leaf = leaf_val;
            }
            return Some(());
        }
        if depth >= 4 {
            return None;
        }
        let idx = node as usize;
        let feat = u32::from(u8::try_from(tree.split_feature[idx]).ok()?);
        let split = FlatSplitNode {
            thresh: floor_f64_to_f32(tree.threshold[idx]),
            feat,
        };
        match depth {
            0 => self.l0 = split,
            1 => self.l1[pos] = split,
            2 => self.l2[pos] = split,
            3 => self.l3[pos] = split,
            _ => unreachable!(),
        }
        self.fill_subtree(tree, tree.left_child[idx], depth + 1, pos * 2)?;
        self.fill_subtree(tree, tree.right_child[idx], depth + 1, pos * 2 + 1)?;
        Some(())
    }

    #[inline(always)]
    fn eval_64(&self, row: &[f32; 64]) -> f64 {
        let c1 = usize::from(row[(self.l0.feat as usize) & 63] > self.l0.thresh);
        let n1 = self.l1[c1];
        let c2 = (c1 << 1) | usize::from(row[(n1.feat as usize) & 63] > n1.thresh);
        let n2 = self.l2[c2];
        let c3 = (c2 << 1) | usize::from(row[(n2.feat as usize) & 63] > n2.thresh);
        let n3 = self.l3[c3];
        let leaf = (c3 << 1) | usize::from(row[(n3.feat as usize) & 63] > n3.thresh);
        self.leaves[leaf]
    }

    #[inline(always)]
    fn eval_256(&self, row: &[f32; 256]) -> f64 {
        let c1 = usize::from(row[(self.l0.feat as usize) & 255] > self.l0.thresh);
        let n1 = self.l1[c1];
        let c2 = (c1 << 1) | usize::from(row[(n1.feat as usize) & 255] > n1.thresh);
        let n2 = self.l2[c2];
        let c3 = (c2 << 1) | usize::from(row[(n2.feat as usize) & 255] > n2.thresh);
        let n3 = self.l3[c3];
        let leaf = (c3 << 1) | usize::from(row[(n3.feat as usize) & 255] > n3.thresh);
        self.leaves[leaf]
    }
}

fn compile_flat_depth4_trees(
    trees: &[PreparedLightGbmTree],
    n_features: usize,
) -> Option<Vec<FlatDepth4Tree>> {
    if n_features == 0 || n_features > 256 {
        return None;
    }
    let mut flat = Vec::with_capacity(trees.len());
    for tree in trees {
        flat.push(FlatDepth4Tree::try_compile(tree)?);
    }
    Some(flat)
}

impl PreparedLightGbmTree {
    #[inline]
    pub fn predict_f64(&self, features: &[f64]) -> f64 {
        if self.split_feature.is_empty() {
            return self.leaf_value[0];
        }
        let mut node: i32 = 0;
        while node >= 0 {
            let idx = node as usize;
            let feat_idx = self.split_feature[idx] as usize;
            let fval = features[feat_idx];
            node = if fval.is_nan() {
                if self.default_left[idx] {
                    self.left_child[idx]
                } else {
                    self.right_child[idx]
                }
            } else if fval <= self.threshold[idx] {
                self.left_child[idx]
            } else {
                self.right_child[idx]
            };
        }
        self.leaf_value[(!node) as usize]
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct PreparedLightGbmBooster {
    trees: Vec<PreparedLightGbmTree>,
    flat_depth4: Option<Vec<FlatDepth4Tree>>,
}

impl PreparedLightGbmBooster {
    pub fn trees(&self) -> &[PreparedLightGbmTree] {
        &self.trees
    }

    pub fn predict_raw(&self, features: &[f64]) -> f64 {
        let mut sum = 0.0_f64;
        for tree in &self.trees {
            sum += tree.predict_f64(features);
        }
        sum
    }

    #[inline]
    fn has_flat_depth4(&self) -> bool {
        self.flat_depth4.is_some()
    }

    fn predict_raw_flat64(&self, row: &[f32; 64]) -> f64 {
        let flat = self.flat_depth4.as_deref().expect("checked flat_depth4");
        let mut sum = 0.0_f64;
        let (chunks, rem) = flat.as_chunks::<4>();
        for [t0, t1, t2, t3] in chunks {
            let l0 = t0.eval_64(row);
            let l1 = t1.eval_64(row);
            let l2 = t2.eval_64(row);
            let l3 = t3.eval_64(row);
            sum = (((sum + l0) + l1) + l2) + l3;
        }
        for tree in rem {
            sum += tree.eval_64(row);
        }
        sum
    }

    fn predict_raw_flat256(&self, row: &[f32; 256]) -> f64 {
        let flat = self.flat_depth4.as_deref().expect("checked flat_depth4");
        let mut sum = 0.0_f64;
        let (chunks, rem) = flat.as_chunks::<4>();
        for [t0, t1, t2, t3] in chunks {
            let l0 = t0.eval_256(row);
            let l1 = t1.eval_256(row);
            let l2 = t2.eval_256(row);
            let l3 = t3.eval_256(row);
            sum = (((sum + l0) + l1) + l2) + l3;
        }
        for tree in rem {
            sum += tree.eval_256(row);
        }
        sum
    }

    fn predict_raw_batch_flat64(&self, tile: &Tile64<'_>, out: &mut [f64]) {
        let flat = self.flat_depth4.as_deref().expect("checked flat_depth4");
        out.fill(0.0);
        // Preserve tree order for bit-identical f64 accumulation. Each shared
        // prefix can be resolved once, even for distinct feature vectors.
        for t in flat {
            let Some(c1) = tile.common_branch(t.l0) else {
                tile.add(out, |row| t.eval_64(row));
                continue;
            };
            let Some(branch) = tile.common_branch(t.l1[c1]) else {
                tile.add(out, |row| {
                    let c2 = t.l1[c1].child(c1, row);
                    let c3 = t.l2[c2].child(c2, row);
                    t.leaves[t.l3[c3].child(c3, row)]
                });
                continue;
            };
            let c2 = 2 * c1 + branch;
            let Some(branch) = tile.common_branch(t.l2[c2]) else {
                tile.add(out, |row| {
                    let c3 = t.l2[c2].child(c2, row);
                    t.leaves[t.l3[c3].child(c3, row)]
                });
                continue;
            };
            let c3 = 2 * c2 + branch;
            if let Some(branch) = tile.common_branch(t.l3[c3]) {
                let leaf = t.leaves[2 * c3 + branch];
                for value in &mut *out {
                    *value += leaf;
                }
            } else {
                tile.add(out, |row| t.leaves[t.l3[c3].child(c3, row)]);
            }
        }
    }

    fn predict_raw_batch_flat256(&self, rows: &[[f32; 256]], out: &mut [f64]) {
        let flat = self.flat_depth4.as_deref().expect("checked flat_depth4");
        let (row_chunks, rem_rows) = rows.as_chunks::<8>();
        let (out_chunks, rem_out) = out.as_chunks_mut::<8>();
        for ([r0, r1, r2, r3, r4, r5, r6, r7], [o0, o1, o2, o3, o4, o5, o6, o7]) in
            row_chunks.iter().zip(out_chunks.iter_mut())
        {
            let (mut a0, mut a1, mut a2, mut a3) = (0.0_f64, 0.0_f64, 0.0_f64, 0.0_f64);
            let (mut a4, mut a5, mut a6, mut a7) = (0.0_f64, 0.0_f64, 0.0_f64, 0.0_f64);
            for t in flat {
                a0 += t.eval_256(r0);
                a1 += t.eval_256(r1);
                a2 += t.eval_256(r2);
                a3 += t.eval_256(r3);
                a4 += t.eval_256(r4);
                a5 += t.eval_256(r5);
                a6 += t.eval_256(r6);
                a7 += t.eval_256(r7);
            }
            *o0 = a0;
            *o1 = a1;
            *o2 = a2;
            *o3 = a3;
            *o4 = a4;
            *o5 = a5;
            *o6 = a6;
            *o7 = a7;
        }
        if !rem_rows.is_empty() {
            rem_out.fill(0.0);
            for t in flat {
                for (r, o) in rem_rows.iter().zip(rem_out.iter_mut()) {
                    *o += t.eval_256(r);
                }
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct PreparedLightGbmEnsemble {
    model_id: String,
    model_sha256: String,
    feature_names: Vec<String>,
    rolling_seed_scores: Vec<f64>,
    rolling_seed_scores_120: Option<Vec<f64>>,
    clf_std: PreparedLightGbmBooster,
    clf_et: PreparedLightGbmBooster,
    reg_huber: PreparedLightGbmBooster,
    total_nodes: usize,
}

#[derive(Debug, Deserialize)]
struct StrategyBPooledModelJson {
    lgbm_clf_std_model: String,
    lgbm_clf_et_model: String,
    lgbm_reg_huber_model: String,
}

#[derive(Debug, Deserialize)]
struct StrategyBModelFileJson {
    model_id: String,
    feature_names: Vec<String>,
    pooled_model: StrategyBPooledModelJson,
    rolling_seed_scores: BTreeMap<String, Vec<f64>>,
}

impl LightGbmEnsembleV1 {
    pub fn from_strategy_b_model_json(raw_json: &str) -> Result<Self, String> {
        let model_sha256 = sha256_hex(raw_json.as_bytes());
        let parsed: StrategyBModelFileJson = serde_json::from_str(raw_json)
            .map_err(|err| format!("failed to parse strategy B model JSON: {err}"))?;
        let rolling_seed_scores = parsed
            .rolling_seed_scores
            .get(STRATEGY_B_V2_SLEEVE_KEY)
            .ok_or_else(|| {
                format!(
                    "strategy B model JSON missing rolling_seed_scores[\"{STRATEGY_B_V2_SLEEVE_KEY}\"]"
                )
            })?
            .clone();

        let ensemble = Self {
            schema_version: LIGHTGBM_ENSEMBLE_SCHEMA_V1.to_string(),
            model_id: parsed.model_id,
            model_sha256,
            feature_names: parsed.feature_names,
            lgbm_clf_std_model: parsed.pooled_model.lgbm_clf_std_model,
            lgbm_clf_et_model: parsed.pooled_model.lgbm_clf_et_model,
            lgbm_reg_huber_model: parsed.pooled_model.lgbm_reg_huber_model,
            rolling_seed_scores,
            rolling_seed_scores_120: None,
        };
        ensemble.validate_contract()?;
        Ok(ensemble)
    }

    /// Parse a Strategy B v2 model JSON file and populate BOTH the primary `200bp` and
    /// secondary `120bp` in-support rolling seed score distributions (failing closed if
    /// `bps_120__long_only` is absent).
    pub fn from_strategy_b_model_json_dual_depth(raw_json: &str) -> Result<Self, String> {
        let model_sha256 = sha256_hex(raw_json.as_bytes());
        let parsed: StrategyBModelFileJson = serde_json::from_str(raw_json)
            .map_err(|err| format!("failed to parse strategy B model JSON: {err}"))?;
        let rolling_seed_scores = parsed
            .rolling_seed_scores
            .get(STRATEGY_B_V2_SLEEVE_KEY)
            .ok_or_else(|| {
                format!(
                    "strategy B model JSON missing rolling_seed_scores[\"{STRATEGY_B_V2_SLEEVE_KEY}\"]"
                )
            })?
            .clone();
        let rolling_seed_scores_120 = parsed
            .rolling_seed_scores
            .get(STRATEGY_B_V2_SLEEVE_KEY_120)
            .ok_or_else(|| {
                format!(
                    "strategy B model JSON missing rolling_seed_scores[\"{STRATEGY_B_V2_SLEEVE_KEY_120}\"]"
                )
            })?
            .clone();

        let ensemble = Self {
            schema_version: LIGHTGBM_ENSEMBLE_SCHEMA_V1.to_string(),
            model_id: parsed.model_id,
            model_sha256,
            feature_names: parsed.feature_names,
            lgbm_clf_std_model: parsed.pooled_model.lgbm_clf_std_model,
            lgbm_clf_et_model: parsed.pooled_model.lgbm_clf_et_model,
            lgbm_reg_huber_model: parsed.pooled_model.lgbm_reg_huber_model,
            rolling_seed_scores,
            rolling_seed_scores_120: Some(rolling_seed_scores_120),
        };
        ensemble.validate_contract()?;
        Ok(ensemble)
    }

    pub fn validate_contract(&self) -> Result<(), String> {
        if self.schema_version != LIGHTGBM_ENSEMBLE_SCHEMA_V1 {
            return Err(format!(
                "unsupported schema_version '{}', expected '{LIGHTGBM_ENSEMBLE_SCHEMA_V1}'",
                self.schema_version
            ));
        }
        if self.model_id.trim().is_empty() {
            return Err("model_id cannot be empty".to_string());
        }
        if !crate::valid_sha256(&self.model_sha256) {
            return Err(format!(
                "model_sha256 must be 64 lowercase hex chars, got '{}'",
                self.model_sha256
            ));
        }
        if self.feature_names.is_empty() {
            return Err("feature_names cannot be empty".to_string());
        }
        if self.feature_names.len() > MAX_FEATURES {
            return Err(format!(
                "feature_names length {} exceeds MAX_FEATURES {MAX_FEATURES}",
                self.feature_names.len()
            ));
        }
        let mut seen = HashSet::with_capacity(self.feature_names.len());
        for (idx, name) in self.feature_names.iter().enumerate() {
            if name.trim().is_empty() {
                return Err(format!("feature_names[{idx}] cannot be empty"));
            }
            if !seen.insert(name.as_str()) {
                return Err(format!("duplicate feature name '{name}'"));
            }
        }
        for (idx, &score) in self.rolling_seed_scores.iter().enumerate() {
            if !score.is_finite() || !(0.0..=1.0).contains(&score) {
                return Err(format!(
                    "rolling_seed_scores[{idx}]={score} must be finite within [0.0, 1.0]"
                ));
            }
        }
        if let Some(scores_120) = &self.rolling_seed_scores_120 {
            for (idx, &score) in scores_120.iter().enumerate() {
                if !score.is_finite() || !(0.0..=1.0).contains(&score) {
                    return Err(format!(
                        "rolling_seed_scores_120[{idx}]={score} must be finite within [0.0, 1.0]"
                    ));
                }
            }
        }
        Ok(())
    }

    pub fn prepare(&self) -> Result<PreparedLightGbmEnsemble, String> {
        self.validate_contract()?;
        let n_features = self.feature_names.len();
        let mut total_nodes: usize = 0;

        let clf_std = parse_lgbm_booster_text(
            "lgbm_clf_std_model",
            &self.lgbm_clf_std_model,
            n_features,
            "binary",
            &mut total_nodes,
        )?;
        let clf_et = parse_lgbm_booster_text(
            "lgbm_clf_et_model",
            &self.lgbm_clf_et_model,
            n_features,
            "binary",
            &mut total_nodes,
        )?;
        let reg_huber = parse_lgbm_booster_text(
            "lgbm_reg_huber_model",
            &self.lgbm_reg_huber_model,
            n_features,
            "huber",
            &mut total_nodes,
        )?;

        Ok(PreparedLightGbmEnsemble {
            model_id: self.model_id.clone(),
            model_sha256: self.model_sha256.clone(),
            feature_names: self.feature_names.clone(),
            rolling_seed_scores: self.rolling_seed_scores.clone(),
            rolling_seed_scores_120: self.rolling_seed_scores_120.clone(),
            clf_std,
            clf_et,
            reg_huber,
            total_nodes,
        })
    }
}

impl PreparedLightGbmEnsemble {
    pub fn model_id(&self) -> &str {
        &self.model_id
    }

    pub fn model_sha256(&self) -> &str {
        &self.model_sha256
    }

    pub fn feature_names(&self) -> &[String] {
        &self.feature_names
    }

    pub fn rolling_seed_scores(&self) -> &[f64] {
        &self.rolling_seed_scores
    }

    pub fn rolling_seed_scores_120(&self) -> Option<&[f64]> {
        self.rolling_seed_scores_120.as_deref()
    }

    pub fn clf_std_booster(&self) -> &PreparedLightGbmBooster {
        &self.clf_std
    }

    pub fn clf_et_booster(&self) -> &PreparedLightGbmBooster {
        &self.clf_et
    }

    pub fn reg_huber_booster(&self) -> &PreparedLightGbmBooster {
        &self.reg_huber
    }

    pub fn total_trees(&self) -> usize {
        self.clf_std.trees.len() + self.clf_et.trees.len() + self.reg_huber.trees.len()
    }

    pub fn total_nodes(&self) -> usize {
        self.total_nodes
    }

    pub fn predict_sanitized(&self, features_f32: &[f32]) -> Result<EnsembleScoreV1, String> {
        let expected = self.feature_names.len();
        if features_f32.len() != expected {
            return Err(format!(
                "feature vector length mismatch: got {}, expected {expected}",
                features_f32.len()
            ));
        }
        if self.all_flat_depth4() {
            if expected <= 64 {
                let mut row = [0.0_f32; 64];
                for (dst, &src) in row[..expected].iter_mut().zip(features_f32.iter()) {
                    *dst = if src.is_finite() { src } else { 0.0_f32 };
                }
                return Self::finalize_raw_scores(
                    self.clf_std.predict_raw_flat64(&row),
                    self.clf_et.predict_raw_flat64(&row),
                    self.reg_huber.predict_raw_flat64(&row),
                );
            } else {
                let mut row = [0.0_f32; MAX_FEATURES];
                for (dst, &src) in row[..expected].iter_mut().zip(features_f32.iter()) {
                    *dst = if src.is_finite() { src } else { 0.0_f32 };
                }
                return Self::finalize_raw_scores(
                    self.clf_std.predict_raw_flat256(&row),
                    self.clf_et.predict_raw_flat256(&row),
                    self.reg_huber.predict_raw_flat256(&row),
                );
            }
        }
        let mut widened = [0.0_f64; MAX_FEATURES];
        for (dst, &src) in widened[..expected].iter_mut().zip(features_f32.iter()) {
            *dst = if src.is_finite() {
                f64::from(src)
            } else {
                0.0_f64
            };
        }
        self.predict_widened(&widened[..expected])
    }

    pub fn predict_strict(&self, features_f32: &[f32]) -> Result<EnsembleScoreV1, String> {
        let expected = self.feature_names.len();
        if features_f32.len() != expected {
            return Err(format!(
                "feature vector length mismatch: got {}, expected {expected}",
                features_f32.len()
            ));
        }
        if self.all_flat_depth4() {
            if expected <= 64 {
                let mut row = [0.0_f32; 64];
                for (idx, (dst, &src)) in row[..expected]
                    .iter_mut()
                    .zip(features_f32.iter())
                    .enumerate()
                {
                    if !src.is_finite() {
                        return Err(format!("non-finite feature at index {idx}: {src}"));
                    }
                    *dst = src;
                }
                return Self::finalize_raw_scores(
                    self.clf_std.predict_raw_flat64(&row),
                    self.clf_et.predict_raw_flat64(&row),
                    self.reg_huber.predict_raw_flat64(&row),
                );
            } else {
                let mut row = [0.0_f32; MAX_FEATURES];
                for (idx, (dst, &src)) in row[..expected]
                    .iter_mut()
                    .zip(features_f32.iter())
                    .enumerate()
                {
                    if !src.is_finite() {
                        return Err(format!("non-finite feature at index {idx}: {src}"));
                    }
                    *dst = src;
                }
                return Self::finalize_raw_scores(
                    self.clf_std.predict_raw_flat256(&row),
                    self.clf_et.predict_raw_flat256(&row),
                    self.reg_huber.predict_raw_flat256(&row),
                );
            }
        }
        let mut widened = [0.0_f64; MAX_FEATURES];
        for (idx, (dst, &src)) in widened[..expected]
            .iter_mut()
            .zip(features_f32.iter())
            .enumerate()
        {
            if !src.is_finite() {
                return Err(format!("non-finite feature at index {idx}: {src}"));
            }
            *dst = f64::from(src);
        }
        self.predict_widened(&widened[..expected])
    }

    /// Batched sanitized inference with zero heap allocation (processes in 40-row tiles
    /// sharing common depth-4 split decisions when eligible, falling
    /// back transparently to the general tree walker otherwise).
    pub fn predict_batch_sanitized_into<const N: usize>(
        &self,
        rows: &[[f32; N]],
        out: &mut [EnsembleScoreV1],
    ) -> Result<(), String> {
        self.predict_mapped(rows, out, |score| score)
    }

    pub(crate) fn predict_mapped<const N: usize, T>(
        &self,
        rows: &[[f32; N]],
        out: &mut [T],
        project: impl Fn(EnsembleScoreV1) -> T,
    ) -> Result<(), String> {
        let expected = self.feature_names.len();
        if N != expected {
            return Err(format!(
                "feature vector length mismatch: got {N}, expected {expected}"
            ));
        }
        if rows.len() != out.len() {
            return Err(format!(
                "output buffer length {} != batch size {}",
                out.len(),
                rows.len()
            ));
        }
        if rows.is_empty() {
            return Ok(());
        }
        if !self.all_flat_depth4() {
            for (row, dst) in rows.iter().zip(out.iter_mut()) {
                *dst = project(self.predict_sanitized(row)?);
            }
            return Ok(());
        }

        const TILE: usize = 40;
        let mut raw_std = [0.0_f64; TILE];
        let mut raw_et = [0.0_f64; TILE];
        let mut raw_huber = [0.0_f64; TILE];

        if expected <= 64 {
            let mut tile_rows = [[0.0_f32; 64]; TILE];
            for (row_tile, out_tile) in rows.chunks(TILE).zip(out.chunks_mut(TILE)) {
                let len = row_tile.len();
                for (dst_row, src_row) in tile_rows[..len].iter_mut().zip(row_tile.iter()) {
                    for (d, &s) in dst_row[..expected].iter_mut().zip(src_row.iter()) {
                        *d = if s.is_finite() { s } else { 0.0_f32 };
                    }
                }
                let tile = Tile64::new(&tile_rows[..len]);
                self.clf_std
                    .predict_raw_batch_flat64(&tile, &mut raw_std[..len]);
                self.clf_et
                    .predict_raw_batch_flat64(&tile, &mut raw_et[..len]);
                self.reg_huber
                    .predict_raw_batch_flat64(&tile, &mut raw_huber[..len]);
                for i in 0..len {
                    out_tile[i] = project(Self::finalize_raw_scores(
                        raw_std[i],
                        raw_et[i],
                        raw_huber[i],
                    )?);
                }
            }
        } else {
            let mut tile_rows = [[0.0_f32; MAX_FEATURES]; TILE];
            for (row_tile, out_tile) in rows.chunks(TILE).zip(out.chunks_mut(TILE)) {
                let len = row_tile.len();
                for (dst_row, src_row) in tile_rows[..len].iter_mut().zip(row_tile.iter()) {
                    for (d, &s) in dst_row[..expected].iter_mut().zip(src_row.iter()) {
                        *d = if s.is_finite() { s } else { 0.0_f32 };
                    }
                }
                self.clf_std
                    .predict_raw_batch_flat256(&tile_rows[..len], &mut raw_std[..len]);
                self.clf_et
                    .predict_raw_batch_flat256(&tile_rows[..len], &mut raw_et[..len]);
                self.reg_huber
                    .predict_raw_batch_flat256(&tile_rows[..len], &mut raw_huber[..len]);
                for i in 0..len {
                    out_tile[i] = project(Self::finalize_raw_scores(
                        raw_std[i],
                        raw_et[i],
                        raw_huber[i],
                    )?);
                }
            }
        }
        Ok(())
    }

    /// Convenience allocating wrapper over [`Self::predict_batch_sanitized_into`].
    pub fn predict_batch_sanitized<const N: usize>(
        &self,
        rows: &[[f32; N]],
    ) -> Result<Vec<EnsembleScoreV1>, String> {
        let mut out = vec![
            EnsembleScoreV1 {
                clf_std_prob: 0.0,
                clf_et_prob: 0.0,
                reg_huber_raw: 0.0,
                reg_huber_mapped: 0.0,
                ensemble_score: 0.0,
            };
            rows.len()
        ];
        self.predict_batch_sanitized_into(rows, &mut out)?;
        Ok(out)
    }

    #[inline]
    fn all_flat_depth4(&self) -> bool {
        self.clf_std.has_flat_depth4()
            && self.clf_et.has_flat_depth4()
            && self.reg_huber.has_flat_depth4()
    }

    fn predict_widened(&self, features: &[f64]) -> Result<EnsembleScoreV1, String> {
        let raw_std = self.clf_std.predict_raw(features);
        let raw_et = self.clf_et.predict_raw(features);
        let reg_huber_raw = self.reg_huber.predict_raw(features);
        Self::finalize_raw_scores(raw_std, raw_et, reg_huber_raw)
    }

    #[inline]
    fn finalize_raw_scores(
        raw_std: f64,
        raw_et: f64,
        reg_huber_raw: f64,
    ) -> Result<EnsembleScoreV1, String> {
        if !raw_std.is_finite() || !raw_et.is_finite() || !reg_huber_raw.is_finite() {
            return Err(format!(
                "non-finite raw booster output: std={raw_std}, et={raw_et}, huber={reg_huber_raw}"
            ));
        }

        let clf_std_prob = sigmoid(raw_std);
        let clf_et_prob = sigmoid(raw_et);
        let reg_huber_mapped = 0.5 + 0.5 * (reg_huber_raw / 100.0).tanh();
        let ensemble_score = (clf_std_prob + clf_et_prob + reg_huber_mapped) / 3.0;

        for (label, value) in [
            ("clf_std_prob", clf_std_prob),
            ("clf_et_prob", clf_et_prob),
            ("reg_huber_mapped", reg_huber_mapped),
            ("ensemble_score", ensemble_score),
        ] {
            if !value.is_finite() || !(0.0..=1.0).contains(&value) {
                return Err(format!(
                    "invalid ensemble output {label}={value} outside [0.0, 1.0]"
                ));
            }
        }

        Ok(EnsembleScoreV1 {
            clf_std_prob,
            clf_et_prob,
            reg_huber_raw,
            reg_huber_mapped,
            ensemble_score,
        })
    }
}

#[inline]
fn sigmoid(raw: f64) -> f64 {
    1.0 / (1.0 + (-raw).exp())
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

#[derive(Default)]
struct RawTreeBlock {
    tree_index: usize,
    num_leaves: Option<usize>,
    num_cat: Option<usize>,
    is_linear: Option<usize>,
    split_feature: Option<Vec<u16>>,
    threshold: Option<Vec<f64>>,
    decision_type: Option<Vec<u8>>,
    left_child: Option<Vec<i32>>,
    right_child: Option<Vec<i32>>,
    leaf_value: Option<Vec<f64>>,
}

pub(crate) fn parse_lgbm_linear_link_booster(
    booster_name: &str,
    text: &str,
    n_features: usize,
    total_nodes: &mut usize,
) -> Result<PreparedLightGbmBooster, String> {
    parse_lgbm_booster_text(booster_name, text, n_features, "linear_link", total_nodes)
}

fn parse_lgbm_booster_text(
    booster_name: &str,
    text: &str,
    n_features: usize,
    expected_objective_prefix: &str,
    total_nodes: &mut usize,
) -> Result<PreparedLightGbmBooster, String> {
    if text.len() > MAX_MODEL_TEXT_BYTES {
        return Err(format!(
            "{booster_name}: model text size {} exceeds MAX_MODEL_TEXT_BYTES {MAX_MODEL_TEXT_BYTES}",
            text.len()
        ));
    }

    let mut lines = text.lines();
    let first_line = loop {
        match lines.next() {
            Some(line) => {
                let trimmed = line.trim();
                if !trimmed.is_empty() {
                    break trimmed;
                }
            }
            None => return Err(format!("{booster_name}: empty model text")),
        }
    };
    if first_line != "tree" {
        return Err(format!(
            "{booster_name}: invalid header line '{first_line}', expected 'tree'"
        ));
    }

    let mut version: Option<String> = None;
    let mut num_class: Option<usize> = None;
    let mut num_tree_per_iteration: Option<usize> = None;
    let mut max_feature_idx: Option<usize> = None;
    let mut objective: Option<String> = None;
    let mut saw_end_of_trees = false;

    let mut trees: Vec<PreparedLightGbmTree> = Vec::new();
    let mut current: Option<RawTreeBlock> = None;

    for raw_line in lines {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if line == "end of trees" {
            if let Some(block) = current.take() {
                let tree =
                    finalize_tree_block(booster_name, block, trees.len(), n_features, total_nodes)?;
                trees.push(tree);
            }
            saw_end_of_trees = true;
            break;
        }

        if let Some(rest) = line.strip_prefix("Tree=") {
            if let Some(block) = current.take() {
                let tree =
                    finalize_tree_block(booster_name, block, trees.len(), n_features, total_nodes)?;
                trees.push(tree);
                if trees.len() >= MAX_TREES_PER_BOOSTER {
                    return Err(format!(
                        "{booster_name}: tree count exceeds MAX_TREES_PER_BOOSTER {MAX_TREES_PER_BOOSTER}"
                    ));
                }
            }
            let tree_index = rest
                .parse::<usize>()
                .map_err(|err| format!("{booster_name}: invalid Tree index '{rest}': {err}"))?;
            current = Some(RawTreeBlock {
                tree_index,
                ..RawTreeBlock::default()
            });
            continue;
        }

        if let Some(block) = current.as_mut() {
            if let Some((key, value)) = line.split_once('=') {
                parse_tree_field(booster_name, block, key, value, n_features)?;
            }
        } else {
            if line == "average_output" {
                return Err(format!(
                    "{booster_name}: unsupported header flag 'average_output'"
                ));
            }
            if let Some((key, value)) = line.split_once('=') {
                match key {
                    "version" => version = Some(value.to_string()),
                    "num_class" => {
                        num_class = Some(parse_usize(booster_name, key, value)?);
                    }
                    "num_tree_per_iteration" => {
                        num_tree_per_iteration = Some(parse_usize(booster_name, key, value)?);
                    }
                    "max_feature_idx" => {
                        max_feature_idx = Some(parse_usize(booster_name, key, value)?);
                    }
                    "objective" => objective = Some(value.to_string()),
                    "average_output" if value != "0" && !value.eq_ignore_ascii_case("false") => {
                        return Err(format!(
                            "{booster_name}: unsupported average_output={value}"
                        ));
                    }
                    _ => {}
                }
            }
        }
    }

    if !saw_end_of_trees {
        return Err(format!("{booster_name}: missing 'end of trees' sentinel"));
    }

    match version.as_deref() {
        Some("v4") => {}
        Some(other) => {
            return Err(format!(
                "{booster_name}: unsupported LightGBM version '{other}', expected 'v4'"
            ));
        }
        None => return Err(format!("{booster_name}: missing LightGBM version header")),
    }
    if num_class != Some(1) {
        return Err(format!(
            "{booster_name}: expected num_class=1, got {num_class:?}"
        ));
    }
    if num_tree_per_iteration != Some(1) {
        return Err(format!(
            "{booster_name}: expected num_tree_per_iteration=1, got {num_tree_per_iteration:?}"
        ));
    }
    if let Some(max_idx) = max_feature_idx {
        if max_idx >= n_features {
            return Err(format!(
                "{booster_name}: max_feature_idx={max_idx} >= n_features={n_features}"
            ));
        }
    }
    match objective.as_deref() {
        Some(obj)
            if expected_objective_prefix == "linear_link"
                && (obj.starts_with("huber")
                    || obj.starts_with("regression")
                    || obj.starts_with("fair")
                    || obj.starts_with("mae")
                    || obj.starts_with("mape")
                    || obj.starts_with("l1")
                    || obj.starts_with("l2")) => {}
        Some(obj) if obj.starts_with(expected_objective_prefix) => {}
        Some(other) => {
            return Err(format!(
                "{booster_name}: unexpected objective '{other}', expected prefix '{expected_objective_prefix}'"
            ));
        }
        None => return Err(format!("{booster_name}: missing objective header")),
    }

    if trees.is_empty() {
        return Err(format!("{booster_name}: model contains zero trees"));
    }
    if trees.len() > MAX_TREES_PER_BOOSTER {
        return Err(format!(
            "{booster_name}: tree count {} exceeds MAX_TREES_PER_BOOSTER {MAX_TREES_PER_BOOSTER}",
            trees.len()
        ));
    }

    let flat_depth4 = compile_flat_depth4_trees(&trees, n_features);
    Ok(PreparedLightGbmBooster { trees, flat_depth4 })
}

fn parse_tree_field(
    booster_name: &str,
    block: &mut RawTreeBlock,
    key: &str,
    value: &str,
    n_features: usize,
) -> Result<(), String> {
    match key {
        "num_leaves" => {
            block.num_leaves = Some(parse_usize(booster_name, key, value)?);
        }
        "num_cat" => {
            block.num_cat = Some(parse_usize(booster_name, key, value)?);
        }
        "is_linear" => {
            block.is_linear = Some(parse_usize(booster_name, key, value)?);
        }
        "split_feature" => {
            let mut out = Vec::new();
            for tok in value.split_whitespace() {
                let raw = tok.parse::<usize>().map_err(|err| {
                    format!(
                        "{booster_name} Tree={}: invalid split_feature '{tok}': {err}",
                        block.tree_index
                    )
                })?;
                if raw >= n_features {
                    return Err(format!(
                        "{booster_name} Tree={}: split_feature {raw} >= n_features {n_features}",
                        block.tree_index
                    ));
                }
                let feat_u16 = u16::try_from(raw).map_err(|_| {
                    format!(
                        "{booster_name} Tree={}: split_feature {raw} overflows u16",
                        block.tree_index
                    )
                })?;
                out.push(feat_u16);
            }
            block.split_feature = Some(out);
        }
        "threshold" => {
            block.threshold = Some(parse_finite_f64_vec(
                booster_name,
                block.tree_index,
                key,
                value,
            )?);
        }
        "decision_type" => {
            let mut out = Vec::new();
            for tok in value.split_whitespace() {
                let dt = tok.parse::<u8>().map_err(|err| {
                    format!(
                        "{booster_name} Tree={}: invalid decision_type '{tok}': {err}",
                        block.tree_index
                    )
                })?;
                out.push(dt);
            }
            block.decision_type = Some(out);
        }
        "left_child" => {
            block.left_child = Some(parse_i32_vec(booster_name, block.tree_index, key, value)?);
        }
        "right_child" => {
            block.right_child = Some(parse_i32_vec(booster_name, block.tree_index, key, value)?);
        }
        "leaf_value" => {
            block.leaf_value = Some(parse_finite_f64_vec(
                booster_name,
                block.tree_index,
                key,
                value,
            )?);
        }
        _ => {}
    }
    Ok(())
}

fn finalize_tree_block(
    booster_name: &str,
    block: RawTreeBlock,
    expected_tree_idx: usize,
    n_features: usize,
    total_nodes: &mut usize,
) -> Result<PreparedLightGbmTree, String> {
    if block.tree_index != expected_tree_idx {
        return Err(format!(
            "{booster_name}: non-sequential Tree index {}, expected {expected_tree_idx}",
            block.tree_index
        ));
    }
    let num_leaves = block
        .num_leaves
        .ok_or_else(|| format!("{booster_name} Tree={expected_tree_idx}: missing num_leaves"))?;
    if num_leaves == 0 || num_leaves > MAX_LEAVES_PER_TREE {
        return Err(format!(
            "{booster_name} Tree={expected_tree_idx}: num_leaves={num_leaves} outside 1..={MAX_LEAVES_PER_TREE}"
        ));
    }
    if let Some(num_cat) = block.num_cat {
        if num_cat != 0 {
            return Err(format!(
                "{booster_name} Tree={expected_tree_idx}: categorical trees unsupported (num_cat={num_cat})"
            ));
        }
    }
    if let Some(is_linear) = block.is_linear {
        if is_linear != 0 {
            return Err(format!(
                "{booster_name} Tree={expected_tree_idx}: linear trees unsupported (is_linear={is_linear})"
            ));
        }
    }

    let leaf_value = block
        .leaf_value
        .ok_or_else(|| format!("{booster_name} Tree={expected_tree_idx}: missing leaf_value"))?;
    if leaf_value.len() != num_leaves {
        return Err(format!(
            "{booster_name} Tree={expected_tree_idx}: leaf_value len {} != num_leaves {num_leaves}",
            leaf_value.len()
        ));
    }

    if num_leaves == 1 {
        *total_nodes = total_nodes
            .checked_add(1)
            .ok_or_else(|| format!("{booster_name}: total_nodes overflow"))?;
        if *total_nodes > MAX_TOTAL_NODES {
            return Err(format!(
                "{booster_name}: total_nodes {} exceeds MAX_TOTAL_NODES {MAX_TOTAL_NODES}",
                *total_nodes
            ));
        }
        return Ok(PreparedLightGbmTree {
            split_feature: Vec::new(),
            threshold: Vec::new(),
            left_child: Vec::new(),
            right_child: Vec::new(),
            leaf_value,
            default_left: Vec::new(),
        });
    }

    let num_internal = num_leaves - 1;
    let split_feature = block
        .split_feature
        .ok_or_else(|| format!("{booster_name} Tree={expected_tree_idx}: missing split_feature"))?;
    let threshold = block
        .threshold
        .ok_or_else(|| format!("{booster_name} Tree={expected_tree_idx}: missing threshold"))?;
    let decision_type = block
        .decision_type
        .ok_or_else(|| format!("{booster_name} Tree={expected_tree_idx}: missing decision_type"))?;
    let left_child = block
        .left_child
        .ok_or_else(|| format!("{booster_name} Tree={expected_tree_idx}: missing left_child"))?;
    let right_child = block
        .right_child
        .ok_or_else(|| format!("{booster_name} Tree={expected_tree_idx}: missing right_child"))?;

    if split_feature.len() != num_internal
        || threshold.len() != num_internal
        || decision_type.len() != num_internal
        || left_child.len() != num_internal
        || right_child.len() != num_internal
    {
        return Err(format!(
            "{booster_name} Tree={expected_tree_idx}: split array length mismatch (expected {num_internal})"
        ));
    }

    for &feat in &split_feature {
        if usize::from(feat) >= n_features {
            return Err(format!(
                "{booster_name} Tree={expected_tree_idx}: split_feature {feat} >= n_features {n_features}"
            ));
        }
    }

    let mut default_left = Vec::with_capacity(num_internal);
    for (idx, &dt) in decision_type.iter().enumerate() {
        if (dt & 1) != 0 {
            return Err(format!(
                "{booster_name} Tree={expected_tree_idx}: categorical decision_type={dt} at node {idx} unsupported"
            ));
        }
        if (dt & !2) != 0 {
            return Err(format!(
                "{booster_name} Tree={expected_tree_idx}: unsupported decision_type={dt} (missing-type or unknown flags) at node {idx}"
            ));
        }
        default_left.push((dt & 2) != 0);
    }

    for (idx, (&lc, &rc)) in left_child.iter().zip(right_child.iter()).enumerate() {
        validate_child_ref(
            booster_name,
            expected_tree_idx,
            idx,
            "left_child",
            lc,
            num_internal,
            num_leaves,
        )?;
        validate_child_ref(
            booster_name,
            expected_tree_idx,
            idx,
            "right_child",
            rc,
            num_internal,
            num_leaves,
        )?;
    }

    validate_tree_structure(
        booster_name,
        expected_tree_idx,
        &left_child,
        &right_child,
        num_internal,
    )?;

    *total_nodes = total_nodes
        .checked_add(num_internal + num_leaves)
        .ok_or_else(|| format!("{booster_name}: total_nodes overflow"))?;
    if *total_nodes > MAX_TOTAL_NODES {
        return Err(format!(
            "{booster_name}: total_nodes {} exceeds MAX_TOTAL_NODES {MAX_TOTAL_NODES}",
            *total_nodes
        ));
    }

    Ok(PreparedLightGbmTree {
        split_feature,
        threshold,
        left_child,
        right_child,
        leaf_value,
        default_left,
    })
}

fn validate_child_ref(
    booster_name: &str,
    tree_idx: usize,
    node_idx: usize,
    side: &str,
    child: i32,
    num_internal: usize,
    num_leaves: usize,
) -> Result<(), String> {
    if child >= 0 {
        if (child as usize) >= num_internal {
            return Err(format!(
                "{booster_name} Tree={tree_idx} node {node_idx}: {side}={child} >= num_internal {num_internal}"
            ));
        }
    } else {
        let leaf_idx = (!child) as usize;
        if leaf_idx >= num_leaves {
            return Err(format!(
                "{booster_name} Tree={tree_idx} node {node_idx}: {side}={child} leaf index {leaf_idx} >= num_leaves {num_leaves}"
            ));
        }
    }
    Ok(())
}

fn validate_tree_structure(
    booster_name: &str,
    tree_idx: usize,
    left_child: &[i32],
    right_child: &[i32],
    num_internal: usize,
) -> Result<(), String> {
    let mut visited = vec![false; num_internal];
    let mut stack: Vec<(usize, usize)> = vec![(0, 0)];

    while let Some((node, depth)) = stack.pop() {
        if visited[node] {
            return Err(format!(
                "{booster_name} Tree={tree_idx}: cycle or shared internal node detected at node {node}"
            ));
        }
        visited[node] = true;
        let next_depth = depth + 1;
        if next_depth > MAX_TREE_DEPTH {
            return Err(format!(
                "{booster_name} Tree={tree_idx}: tree depth {next_depth} exceeds MAX_TREE_DEPTH {MAX_TREE_DEPTH}"
            ));
        }
        for child in [left_child[node], right_child[node]] {
            if child >= 0 {
                stack.push((child as usize, next_depth));
            }
        }
    }
    Ok(())
}

fn parse_usize(booster_name: &str, key: &str, value: &str) -> Result<usize, String> {
    value
        .trim()
        .parse::<usize>()
        .map_err(|err| format!("{booster_name}: invalid {key} '{value}': {err}"))
}

fn parse_finite_f64_vec(
    booster_name: &str,
    tree_idx: usize,
    key: &str,
    value: &str,
) -> Result<Vec<f64>, String> {
    let mut out = Vec::new();
    for tok in value.split_whitespace() {
        let parsed = tok.parse::<f64>().map_err(|err| {
            format!("{booster_name} Tree={tree_idx}: invalid {key} '{tok}': {err}")
        })?;
        if !parsed.is_finite() {
            return Err(format!(
                "{booster_name} Tree={tree_idx}: non-finite {key} '{tok}'"
            ));
        }
        out.push(parsed);
    }
    Ok(out)
}

fn parse_i32_vec(
    booster_name: &str,
    tree_idx: usize,
    key: &str,
    value: &str,
) -> Result<Vec<i32>, String> {
    let mut out = Vec::new();
    for tok in value.split_whitespace() {
        let parsed = tok.parse::<i32>().map_err(|err| {
            format!("{booster_name} Tree={tree_idx}: invalid {key} '{tok}': {err}")
        })?;
        out.push(parsed);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn minimal_booster(objective: &str, body: &str) -> String {
        format!(
            "tree\nversion=v4\nnum_class=1\nnum_tree_per_iteration=1\nmax_feature_idx=1\nobjective={objective}\n\n{body}\nend of trees\n"
        )
    }

    fn minimal_tree_body() -> &'static str {
        "Tree=0\nnum_leaves=2\nnum_cat=0\nsplit_feature=0\nthreshold=0.5\ndecision_type=2\nleft_child=-1\nright_child=-2\nleaf_value=-0.25 0.75\nis_linear=0\nshrinkage=1"
    }

    fn minimal_ensemble() -> LightGbmEnsembleV1 {
        LightGbmEnsembleV1 {
            schema_version: LIGHTGBM_ENSEMBLE_SCHEMA_V1.to_string(),
            model_id: "unit_test_model".to_string(),
            model_sha256: "a".repeat(64),
            feature_names: vec!["f0".to_string(), "f1".to_string()],
            lgbm_clf_std_model: minimal_booster("binary sigmoid:1", minimal_tree_body()),
            lgbm_clf_et_model: minimal_booster("binary sigmoid:1", minimal_tree_body()),
            lgbm_reg_huber_model: minimal_booster("huber", minimal_tree_body()),
            rolling_seed_scores: vec![0.4, 0.6],
            rolling_seed_scores_120: None,
        }
    }

    #[test]
    fn minimal_ensemble_prepares_and_predicts() {
        let ens = minimal_ensemble().prepare().expect("valid ensemble");
        let left = ens.predict_strict(&[0.5, 0.0]).expect("left branch");
        let right = ens.predict_strict(&[0.5001, 0.0]).expect("right branch");
        assert!((left.reg_huber_raw - (-0.25)).abs() < 1e-12);
        assert!((right.reg_huber_raw - 0.75).abs() < 1e-12);
        assert!(right.ensemble_score > left.ensemble_score);
    }

    #[test]
    fn predict_strict_rejects_non_finite_and_sanitized_maps_to_zero() {
        let ens = minimal_ensemble().prepare().expect("valid ensemble");
        assert!(ens.predict_strict(&[f32::NAN, 0.0]).is_err());
        assert!(ens.predict_strict(&[f32::INFINITY, 0.0]).is_err());
        assert!(ens.predict_strict(&[f32::NEG_INFINITY, 0.0]).is_err());

        let zero_score = ens.predict_strict(&[0.0, 0.0]).expect("zero");
        let nan_score = ens
            .predict_sanitized(&[f32::NAN, f32::INFINITY])
            .expect("sanitized");
        assert_eq!(zero_score, nan_score);
    }

    #[test]
    fn rejects_wrong_feature_length() {
        let ens = minimal_ensemble().prepare().expect("valid ensemble");
        assert!(ens.predict_sanitized(&[0.0]).is_err());
        assert!(ens.predict_strict(&[0.0, 1.0, 2.0]).is_err());
    }

    #[test]
    fn rejects_corrupt_header_and_missing_end_of_trees() {
        let mut bad_header = minimal_ensemble();
        bad_header.lgbm_clf_std_model =
            bad_header
                .lgbm_clf_std_model
                .replacen("tree\n", "not_a_tree\n", 1);
        assert!(bad_header.prepare().is_err());

        let mut missing_sentinel = minimal_ensemble();
        missing_sentinel.lgbm_clf_std_model = missing_sentinel
            .lgbm_clf_std_model
            .replace("end of trees", "");
        assert!(missing_sentinel.prepare().is_err());

        let mut avg_output = minimal_ensemble();
        avg_output.lgbm_clf_std_model = avg_output.lgbm_clf_std_model.replacen(
            "version=v4\n",
            "version=v4\naverage_output\n",
            1,
        );
        assert!(avg_output.prepare().is_err());
    }

    #[test]
    fn rejects_categorical_linear_and_unsupported_decision_type() {
        let mut num_cat = minimal_ensemble();
        num_cat.lgbm_clf_std_model = num_cat.lgbm_clf_std_model.replace("num_cat=0", "num_cat=1");
        assert!(num_cat.prepare().is_err());

        let mut linear = minimal_ensemble();
        linear.lgbm_clf_std_model = linear
            .lgbm_clf_std_model
            .replace("is_linear=0", "is_linear=1");
        assert!(linear.prepare().is_err());

        let mut cat_dt = minimal_ensemble();
        cat_dt.lgbm_clf_std_model = cat_dt
            .lgbm_clf_std_model
            .replace("decision_type=2", "decision_type=3");
        assert!(cat_dt.prepare().is_err());

        let mut zero_missing_dt = minimal_ensemble();
        zero_missing_dt.lgbm_clf_std_model = zero_missing_dt
            .lgbm_clf_std_model
            .replace("decision_type=2", "decision_type=6");
        assert!(zero_missing_dt.prepare().is_err());
    }

    #[test]
    fn rejects_cyclic_and_oob_child_indices_and_bad_split_feature() {
        let cyclic_tree = "Tree=0\nnum_leaves=3\nnum_cat=0\nsplit_feature=0 1\nthreshold=0.5 0.5\ndecision_type=2 2\nleft_child=1 0\nright_child=-1 -2\nleaf_value=0.1 0.2 0.3\nis_linear=0\nshrinkage=1";
        let mut cyclic = minimal_ensemble();
        cyclic.lgbm_clf_std_model = minimal_booster("binary sigmoid:1", cyclic_tree);
        assert!(cyclic.prepare().is_err());

        let oob_internal = "Tree=0\nnum_leaves=2\nnum_cat=0\nsplit_feature=0\nthreshold=0.5\ndecision_type=2\nleft_child=1\nright_child=-2\nleaf_value=0.1 0.2\nis_linear=0\nshrinkage=1";
        let mut oob1 = minimal_ensemble();
        oob1.lgbm_clf_std_model = minimal_booster("binary sigmoid:1", oob_internal);
        assert!(oob1.prepare().is_err());

        let oob_leaf = "Tree=0\nnum_leaves=2\nnum_cat=0\nsplit_feature=0\nthreshold=0.5\ndecision_type=2\nleft_child=-3\nright_child=-2\nleaf_value=0.1 0.2\nis_linear=0\nshrinkage=1";
        let mut oob2 = minimal_ensemble();
        oob2.lgbm_clf_std_model = minimal_booster("binary sigmoid:1", oob_leaf);
        assert!(oob2.prepare().is_err());

        let mut bad_feat = minimal_ensemble();
        bad_feat.lgbm_clf_std_model = bad_feat
            .lgbm_clf_std_model
            .replace("split_feature=0", "split_feature=2");
        assert!(bad_feat.prepare().is_err());
    }

    #[test]
    fn rejects_non_finite_thresholds_and_leaves() {
        let mut nan_thr = minimal_ensemble();
        nan_thr.lgbm_clf_std_model = nan_thr
            .lgbm_clf_std_model
            .replace("threshold=0.5", "threshold=NaN");
        assert!(nan_thr.prepare().is_err());

        let mut inf_leaf = minimal_ensemble();
        inf_leaf.lgbm_clf_std_model = inf_leaf
            .lgbm_clf_std_model
            .replace("leaf_value=-0.25 0.75", "leaf_value=inf 0.75");
        assert!(inf_leaf.prepare().is_err());
    }

    #[test]
    fn rejects_excessive_depth_leaves_trees_and_text_size() {
        let depth = MAX_TREE_DEPTH + 1;
        let num_internal = depth;
        let num_leaves = depth + 1;
        let split_feature = vec!["0"; num_internal].join(" ");
        let threshold = vec!["0.5"; num_internal].join(" ");
        let decision_type = vec!["2"; num_internal].join(" ");
        let left_child: Vec<String> = (0..num_internal)
            .map(|i| {
                if i + 1 < num_internal {
                    (i + 1).to_string()
                } else {
                    format!("-{}", i + 2)
                }
            })
            .collect();
        let right_child: Vec<String> = (0..num_internal).map(|i| format!("-{}", i + 1)).collect();
        let leaf_value = vec!["0.0"; num_leaves].join(" ");
        let deep_tree = format!(
            "Tree=0\nnum_leaves={num_leaves}\nnum_cat=0\nsplit_feature={split_feature}\nthreshold={threshold}\ndecision_type={decision_type}\nleft_child={}\nright_child={}\nleaf_value={leaf_value}\nis_linear=0\nshrinkage=1",
            left_child.join(" "),
            right_child.join(" ")
        );
        let mut too_deep = minimal_ensemble();
        too_deep.lgbm_clf_std_model = minimal_booster("binary sigmoid:1", &deep_tree);
        assert!(too_deep.prepare().is_err());

        let mut too_many_leaves = minimal_ensemble();
        too_many_leaves.lgbm_clf_std_model = too_many_leaves.lgbm_clf_std_model.replace(
            "num_leaves=2",
            &format!("num_leaves={}", MAX_LEAVES_PER_TREE + 1),
        );
        assert!(too_many_leaves.prepare().is_err());

        let mut many_trees_body = String::new();
        for idx in 0..=MAX_TREES_PER_BOOSTER {
            let _ = writeln!(
                &mut many_trees_body,
                "Tree={idx}\nnum_leaves=1\nnum_cat=0\nleaf_value=0.0\nis_linear=0\nshrinkage=1\n"
            );
        }
        let mut too_many_trees = minimal_ensemble();
        too_many_trees.lgbm_clf_std_model = minimal_booster("binary sigmoid:1", &many_trees_body);
        assert!(too_many_trees.prepare().is_err());

        let mut oversized = minimal_ensemble();
        oversized.lgbm_clf_std_model = "a".repeat(MAX_MODEL_TEXT_BYTES + 1);
        assert!(oversized.prepare().is_err());
    }

    #[test]
    fn floor_f64_to_f32_exact_boundary_ulp_equivalence() {
        let min_sub = f32::from_bits(1);
        let neg_min_sub = f32::from_bits(0x8000_0001);
        let probe_x: Vec<f32> = vec![
            f32::MIN,
            f32::MIN.next_up(),
            -1e10,
            -1.0_f32.next_down(),
            -1.0,
            -1.0_f32.next_up(),
            -f32::MIN_POSITIVE,
            -f32::MIN_POSITIVE.next_down(),
            neg_min_sub,
            -0.0,
            0.0,
            min_sub,
            f32::MIN_POSITIVE.next_down(),
            f32::MIN_POSITIVE,
            0.5_f32.next_down(),
            0.5,
            0.5_f32.next_up(),
            1.0_f32.next_down(),
            1.0,
            1.0_f32.next_up(),
            1e10,
            f32::MAX.next_down(),
            f32::MAX,
        ];
        let mut thresholds: Vec<f64> = vec![
            -1e100,
            f64::from(f32::MIN) * 1.0000001,
            f64::from(f32::MIN),
            -1.0 - 1e-12,
            -1.0,
            -1.0 + 1e-12,
            -f64::from(f32::MIN_POSITIVE),
            -f64::from(min_sub),
            -1e-50,
            -0.0,
            0.0,
            1e-50,
            f64::from(min_sub),
            f64::from(f32::MIN_POSITIVE),
            0.5 - 1e-12,
            0.5,
            0.5 + 1e-12,
            1.0 - 1e-15,
            1.0,
            1.0 + 1e-15,
            f64::from(f32::MAX),
            f64::from(f32::MAX) * 1.0000001,
            1e100,
        ];
        // Add exact midpoints and +/- 1 f64 ULP around every finite probe_x
        for &x in &probe_x {
            let xf = f64::from(x);
            thresholds.push(xf);
            thresholds.push(xf.next_down());
            thresholds.push(xf.next_up());
            let xu = x.next_up();
            if xu.is_finite() {
                thresholds.push(0.5 * (xf + f64::from(xu)));
            }
        }
        for t in thresholds {
            let tf32 = floor_f64_to_f32(t);
            for &x in &probe_x {
                let ref_left = f64::from(x) <= t;
                let fast_left = x <= tf32;
                assert_eq!(
                    fast_left,
                    ref_left,
                    "mismatch for x={x:e} ({:#010x}) t={t:e} tf32={tf32:e}",
                    x.to_bits()
                );
                let fast_right = x > tf32;
                assert_eq!(
                    fast_right, !ref_left,
                    "right mismatch for x={x:e} t={t:e} tf32={tf32:e}"
                );
            }
        }
    }

    #[test]
    fn flat_depth4_and_batched_match_reference_tree_walker_bit_identically() {
        // Depth-4 asymmetric tree (mix of depth-1, depth-2, depth-3, depth-4 leaves)
        let depth4_tree = concat!(
            "Tree=0\nnum_leaves=7\nnum_cat=0\n",
            "split_feature=0 1 2 3 4 0\n",
            "threshold=0.1234567890123456 -0.5000000000001 100.0 1e-50 -1e-50 0.0\n",
            "decision_type=2 2 2 2 2 2\n",
            "left_child=1 2 3 -4 -6 -7\n",
            "right_child=-1 4 5 -5 5 -2\n",
            "leaf_value=-0.41 0.82 -0.17 0.33 -0.95 0.64 0.11\n",
            "is_linear=0\nshrinkage=1"
        );
        // Fix right_child so there is no shared node 5: node 2 has right=-3, node 4 has left=-6, right=5, node 5 has left=-7, right=-2
        let _ = depth4_tree;
        let valid_depth4_tree = concat!(
            "Tree=0\nnum_leaves=7\nnum_cat=0\n",
            "split_feature=0 1 2 3 4 0\n",
            "threshold=0.1234567890123456 -0.5000000000001 100.0 1e-50 -1e-50 0.0\n",
            "decision_type=2 2 2 2 2 2\n",
            "left_child=1 2 3 -4 -6 -7\n",
            "right_child=-1 4 -3 -5 5 -2\n",
            "leaf_value=-0.41 0.82 -0.17 0.33 -0.95 0.64 0.11\n",
            "is_linear=0\nshrinkage=1"
        );
        let ens_v1 = LightGbmEnsembleV1 {
            schema_version: LIGHTGBM_ENSEMBLE_SCHEMA_V1.to_string(),
            model_id: "flat_depth4_equiv".to_string(),
            model_sha256: "b".repeat(64),
            feature_names: (0..5).map(|i| format!("f{i}")).collect(),
            lgbm_clf_std_model: minimal_booster("binary sigmoid:1", valid_depth4_tree)
                .replace("max_feature_idx=1", "max_feature_idx=4"),
            lgbm_clf_et_model: minimal_booster("binary sigmoid:1", valid_depth4_tree)
                .replace("max_feature_idx=1", "max_feature_idx=4"),
            lgbm_reg_huber_model: minimal_booster("huber", valid_depth4_tree)
                .replace("max_feature_idx=1", "max_feature_idx=4"),
            rolling_seed_scores: vec![0.4, 0.6],
            rolling_seed_scores_120: None,
        };
        let ens = ens_v1.prepare().expect("prepare depth4");
        assert!(ens.all_flat_depth4());

        // Test 5,000 diverse vectors including boundary values, subnormals, NaNs, and infs
        let mut rows = Vec::with_capacity(5_000);
        for i in 0..5_000_u32 {
            let f0 = match i % 7 {
                0 => 0.12345679_f32.next_down(),
                1 => 0.12345679_f32,
                2 => 0.12345679_f32.next_up(),
                3 => 0.0,
                4 => -0.0,
                5 => f32::NAN,
                _ => ((i as f32) * 0.013).sin(),
            };
            let f1 = if i % 11 == 0 {
                -0.5_f32.next_down()
            } else if i % 11 == 1 {
                -0.5_f32
            } else {
                ((i as f32) * 0.029).cos()
            };
            let f2 = if i % 5 == 0 { 100.0 } else { (i as f32) * 0.05 };
            let f3 = match i % 4 {
                0 => -f32::from_bits(1),
                1 => 0.0,
                2 => f32::from_bits(1),
                _ => f32::INFINITY,
            };
            let f4 = match i % 4 {
                0 => -f32::from_bits(1),
                1 => -0.0,
                2 => 0.0,
                _ => f32::from_bits(1),
            };
            rows.push([f0, f1, f2, f3, f4]);
        }

        let batch_scores = ens.predict_batch_sanitized(&rows).expect("batch");
        for (idx, row) in rows.iter().enumerate() {
            let single = ens.predict_sanitized(row).expect("single");
            let widened: Vec<f64> = row
                .iter()
                .map(|&v| if v.is_finite() { f64::from(v) } else { 0.0 })
                .collect();
            let ref_score = ens.predict_widened(&widened).expect("ref");
            assert_eq!(single, ref_score, "single vs ref mismatch at row {idx}");
            assert_eq!(
                batch_scores[idx], ref_score,
                "batch vs ref mismatch at row {idx}"
            );
        }

        // Verify depth-5 tree cleanly falls back to general tree walker without error
        let depth5_tree = concat!(
            "Tree=0\nnum_leaves=6\nnum_cat=0\n",
            "split_feature=0 1 2 3 4\n",
            "threshold=0.5 0.5 0.5 0.5 0.5\n",
            "decision_type=2 2 2 2 2\n",
            "left_child=1 2 3 4 -6\n",
            "right_child=-1 -2 -3 -4 -5\n",
            "leaf_value=0.1 0.2 0.3 0.4 0.5 0.6\n",
            "is_linear=0\nshrinkage=1"
        );
        let mut deep_ens_v1 = ens_v1;
        deep_ens_v1.lgbm_clf_std_model = minimal_booster("binary sigmoid:1", depth5_tree)
            .replace("max_feature_idx=1", "max_feature_idx=4");
        let deep_ens = deep_ens_v1.prepare().expect("prepare depth5");
        assert!(!deep_ens.all_flat_depth4());
        let deep_batch = deep_ens
            .predict_batch_sanitized(&rows[..16])
            .expect("deep batch");
        for (idx, row) in rows[..16].iter().enumerate() {
            let single = deep_ens.predict_sanitized(row).expect("deep single");
            assert_eq!(deep_batch[idx], single);
        }
    }

    #[test]
    fn dual_depth_seed_scores_are_backward_compatible_and_fail_closed() {
        let base = minimal_ensemble();
        let json = serde_json::to_string(&base).expect("ser");
        assert!(
            !json.contains("rolling_seed_scores_120"),
            "omitting rolling_seed_scores_120 when None preserves canonical digests"
        );
        let prepared_base = base.prepare().expect("prepare base");
        assert!(prepared_base.rolling_seed_scores_120().is_none());

        let mut with_120 = base.clone();
        with_120.rolling_seed_scores_120 = Some(vec![0.3, 0.7]);
        let prepared = with_120.prepare().expect("prepare with 120 seeds");
        assert_eq!(prepared.rolling_seed_scores_120(), Some(&[0.3, 0.7][..]));

        let mut bad_120 = base;
        bad_120.rolling_seed_scores_120 = Some(vec![0.5, 1.2]);
        assert!(bad_120.validate_contract().is_err());

        let raw_json = serde_json::json!({
            "model_id": "strategy_b_gbdt_v2",
            "feature_names": ["f0", "f1"],
            "pooled_model": {
                "lgbm_clf_std_model": minimal_booster("binary sigmoid:1", minimal_tree_body()),
                "lgbm_clf_et_model": minimal_booster("binary sigmoid:1", minimal_tree_body()),
                "lgbm_reg_huber_model": minimal_booster("huber", minimal_tree_body()),
            },
            "rolling_seed_scores": {
                "bps_200__long_only": [0.4, 0.6],
                "bps_120__long_only": [0.35, 0.65],
            }
        })
        .to_string();
        let single_depth =
            LightGbmEnsembleV1::from_strategy_b_model_json(&raw_json).expect("single");
        assert!(single_depth.rolling_seed_scores_120.is_none());
        let dual_depth =
            LightGbmEnsembleV1::from_strategy_b_model_json_dual_depth(&raw_json).expect("dual");
        assert_eq!(dual_depth.rolling_seed_scores, vec![0.4, 0.6]);
        assert_eq!(dual_depth.rolling_seed_scores_120, Some(vec![0.35, 0.65]));
    }
}
