#![forbid(unsafe_code)]

use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const LIGHTGBM_ENSEMBLE_SCHEMA_V1: &str = "monday.lightgbm_ensemble.v1";
pub const STRATEGY_B_V2_SLEEVE_KEY: &str = "bps_200__long_only";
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
            node = if fval <= self.threshold[idx] {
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
}

#[derive(Debug, Clone, PartialEq)]
pub struct PreparedLightGbmEnsemble {
    model_id: String,
    model_sha256: String,
    feature_names: Vec<String>,
    rolling_seed_scores: Vec<f64>,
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

    fn predict_widened(&self, features: &[f64]) -> Result<EnsembleScoreV1, String> {
        let raw_std = self.clf_std.predict_raw(features);
        let raw_et = self.clf_et.predict_raw(features);
        let reg_huber_raw = self.reg_huber.predict_raw(features);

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
                let tree = finalize_tree_block(
                    booster_name,
                    block,
                    trees.len(),
                    n_features,
                    total_nodes,
                )?;
                trees.push(tree);
            }
            saw_end_of_trees = true;
            break;
        }

        if let Some(rest) = line.strip_prefix("Tree=") {
            if let Some(block) = current.take() {
                let tree = finalize_tree_block(
                    booster_name,
                    block,
                    trees.len(),
                    n_features,
                    total_nodes,
                )?;
                trees.push(tree);
                if trees.len() >= MAX_TREES_PER_BOOSTER {
                    return Err(format!(
                        "{booster_name}: tree count exceeds MAX_TREES_PER_BOOSTER {MAX_TREES_PER_BOOSTER}"
                    ));
                }
            }
            let tree_index = rest.parse::<usize>().map_err(|err| {
                format!("{booster_name}: invalid Tree index '{rest}': {err}")
            })?;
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
                    "average_output"
                        if value != "0" && !value.eq_ignore_ascii_case("false") =>
                    {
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

    Ok(PreparedLightGbmBooster { trees })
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
    let split_feature = block.split_feature.ok_or_else(|| {
        format!("{booster_name} Tree={expected_tree_idx}: missing split_feature")
    })?;
    let threshold = block
        .threshold
        .ok_or_else(|| format!("{booster_name} Tree={expected_tree_idx}: missing threshold"))?;
    let decision_type = block.decision_type.ok_or_else(|| {
        format!("{booster_name} Tree={expected_tree_idx}: missing decision_type")
    })?;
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
        validate_child_ref(booster_name, expected_tree_idx, idx, "left_child", lc, num_internal, num_leaves)?;
        validate_child_ref(booster_name, expected_tree_idx, idx, "right_child", rc, num_internal, num_leaves)?;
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
        let nan_score = ens.predict_sanitized(&[f32::NAN, f32::INFINITY]).expect("sanitized");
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
            bad_header.lgbm_clf_std_model.replacen("tree\n", "not_a_tree\n", 1);
        assert!(bad_header.prepare().is_err());

        let mut missing_sentinel = minimal_ensemble();
        missing_sentinel.lgbm_clf_std_model =
            missing_sentinel.lgbm_clf_std_model.replace("end of trees", "");
        assert!(missing_sentinel.prepare().is_err());

        let mut avg_output = minimal_ensemble();
        avg_output.lgbm_clf_std_model = avg_output
            .lgbm_clf_std_model
            .replacen("version=v4\n", "version=v4\naverage_output\n", 1);
        assert!(avg_output.prepare().is_err());
    }

    #[test]
    fn rejects_categorical_linear_and_unsupported_decision_type() {
        let mut num_cat = minimal_ensemble();
        num_cat.lgbm_clf_std_model = num_cat.lgbm_clf_std_model.replace("num_cat=0", "num_cat=1");
        assert!(num_cat.prepare().is_err());

        let mut linear = minimal_ensemble();
        linear.lgbm_clf_std_model = linear.lgbm_clf_std_model.replace("is_linear=0", "is_linear=1");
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
        too_many_leaves.lgbm_clf_std_model = too_many_leaves
            .lgbm_clf_std_model
            .replace("num_leaves=2", &format!("num_leaves={}", MAX_LEAVES_PER_TREE + 1));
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
}
