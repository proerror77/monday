//! Prediction-market Ontology projection onto shared Monday V3 `hft-ontology-schema`
//! Interfaces (`DatasetView`, `ResearchLane`, `ContentAddressedArtifact`) and Mandatory Markings.
//!
//! Pure projection only: no database, network, execution, or live-trading authority.
//! Held-out cohort membership is strictly quarantined under `M:DATA_SEALED_HOLDOUT` and
//! never serialized into `M:DATA_DEV` objects.

use anyhow::{ensure, Result};
use hft_ontology_schema::{
    identity, sha256, valid_digest, LinkRecord, LinkType, MandatoryMarking, MarkingSet,
    ObjectEnvelope, ObjectType, Plane, Rid, SCHEMA_VERSION,
};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::{
    event_cohort_partition::EventCohortPartition, prediction_loop::PredictionResearchMission,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PredictionCohortSplit {
    Dev,
    IndependentSelect,
    SealedHoldout,
}

impl PredictionCohortSplit {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Dev => "dev",
            Self::IndependentSelect => "independent_select",
            Self::SealedHoldout => "sealed_holdout",
        }
    }

    pub const fn marking(self) -> MandatoryMarking {
        match self {
            Self::Dev => MandatoryMarking::DataDev,
            Self::IndependentSelect => MandatoryMarking::DataIndSelect,
            Self::SealedHoldout => MandatoryMarking::DataSealedHoldout,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PredictionOntologyBatch {
    pub objects: Vec<ObjectEnvelope>,
    pub links: Vec<LinkRecord>,
}

impl PredictionOntologyBatch {
    pub fn validate(&self) -> Result<()> {
        for obj in &self.objects {
            obj.validate()?;
        }
        for link in &self.links {
            link.validate()?;
        }
        Ok(())
    }
}

fn cohort_split_digest(partition_digest: &str, split: PredictionCohortSplit) -> Result<String> {
    let bare = partition_digest
        .strip_prefix("sha256:")
        .unwrap_or(partition_digest);
    ensure!(
        valid_digest(bare),
        "event cohort partition digest must be 64 lowercase hex characters (with optional sha256: prefix)"
    );
    Ok(sha256(
        format!("monday.prediction_cohort.v1:{bare}:{}", split.as_str()).as_bytes(),
    ))
}

/// Project one split of an `EventCohortPartition` into a content-addressed
/// `ObjectType::PredictionCohort` implementing `DatasetView` + `ContentAddressedArtifact`.
///
/// Only the `SealedHoldout` projection exposes `held_out_market_ids`; `Dev` and
/// `IndependentSelect` projections omit holdout identifiers completely.
pub fn project_prediction_cohort(
    tenant: &str,
    partition: &EventCohortPartition,
    split: PredictionCohortSplit,
    observed_at_ms: i64,
) -> Result<ObjectEnvelope> {
    ensure!(!tenant.is_empty() && tenant.len() <= 128, "invalid tenant");
    ensure!(observed_at_ms >= 0, "negative observed_at_ms");

    let split_digest = cohort_split_digest(partition.digest(), split)?;
    let rid = Rid::new(ObjectType::PredictionCohort, &split_digest)?;
    let properties = match split {
        PredictionCohortSplit::Dev | PredictionCohortSplit::IndependentSelect => json!({
            "market_family": "prediction",
            "split": split.as_str(),
            "partition_digest": partition.digest(),
            "common_time_boundary_ms": partition.common_time_boundary_ms(),
            "label_availability_cutoff_ms": partition.label_availability_cutoff_ms(),
            "causal_projection_policy_id": partition.causal_projection_policy_id(),
            "train_market_count": partition.train_market_ids().len(),
            "crossing_excluded_count": partition.crossing_excluded_market_ids().len(),
        }),
        PredictionCohortSplit::SealedHoldout => json!({
            "market_family": "prediction",
            "split": split.as_str(),
            "partition_digest": partition.digest(),
            "common_time_boundary_ms": partition.common_time_boundary_ms(),
            "label_availability_cutoff_ms": partition.label_availability_cutoff_ms(),
            "causal_projection_policy_id": partition.causal_projection_policy_id(),
            "held_out_market_count": partition.held_out_market_ids().len(),
            "held_out_market_ids": partition.held_out_market_ids(),
        }),
    };

    let obj = ObjectEnvelope {
        schema: SCHEMA_VERSION,
        rid,
        object_type: ObjectType::PredictionCohort,
        plane: Plane::Data,
        tenant: tenant.to_string(),
        interfaces: ObjectType::PredictionCohort
            .interfaces()
            .iter()
            .copied()
            .collect(),
        markings: MarkingSet::single(split.marking()),
        content_sha256: Some(split_digest),
        revision: 0,
        observed_at_ms,
        properties,
    };
    obj.validate()?;
    Ok(obj)
}

/// Project a `PredictionResearchMission` into the polymorphic `ObjectType::Campaign`
/// (`ResearchLane`, split-agnostic `M:DATA_DEV`) and `ObjectType::ResearchRun`
/// (`ContentAddressedArtifact`, split-marked) linked via `Campaign --Owns--> ResearchRun`
/// and `PredictionCohort --InputTo--> ResearchRun`.
pub fn project_prediction_loop_run(
    tenant: &str,
    mission: &PredictionResearchMission,
    cohort: &ObjectEnvelope,
    split: PredictionCohortSplit,
    observed_at_ms: i64,
) -> Result<PredictionOntologyBatch> {
    ensure!(!tenant.is_empty() && tenant.len() <= 128, "invalid tenant");
    ensure!(observed_at_ms >= 0, "negative observed_at_ms");
    cohort.validate()?;
    ensure!(
        cohort.object_type == ObjectType::PredictionCohort && cohort.tenant == tenant,
        "cohort envelope must be a same-tenant PredictionCohort"
    );

    let mission_sha = identity(mission)?;
    let run_digest = sha256(
        format!(
            "monday.prediction_loop_run.v1:{mission_sha}:{}:{}",
            cohort.rid.as_str(),
            split.as_str()
        )
        .as_bytes(),
    );
    let run_rid = Rid::new(ObjectType::ResearchRun, &run_digest)?;
    let campaign_rid = Rid::new(ObjectType::Campaign, &mission.mission_id)?;
    let campaign_markings = MarkingSet::single(MandatoryMarking::DataDev);
    let run_markings = MarkingSet::single(split.marking()).union(&cohort.markings);

    let campaign_obj = ObjectEnvelope {
        schema: SCHEMA_VERSION,
        rid: campaign_rid.clone(),
        object_type: ObjectType::Campaign,
        plane: Plane::Research,
        tenant: tenant.to_string(),
        interfaces: ObjectType::Campaign.interfaces().iter().copied().collect(),
        markings: campaign_markings.clone(),
        content_sha256: None,
        revision: 0,
        observed_at_ms,
        properties: json!({
            "market_family": "prediction",
            "mission_id": mission.mission_id,
            "lane": mission.lane,
            "objective": mission.objective,
            "horizon": mission.horizon,
            "symbols": mission.symbols,
        }),
    };
    campaign_obj.validate()?;

    let run_obj = ObjectEnvelope {
        schema: SCHEMA_VERSION,
        rid: run_rid.clone(),
        object_type: ObjectType::ResearchRun,
        plane: Plane::Research,
        tenant: tenant.to_string(),
        interfaces: ObjectType::ResearchRun
            .interfaces()
            .iter()
            .copied()
            .collect(),
        markings: run_markings.clone(),
        content_sha256: Some(run_digest),
        revision: 0,
        observed_at_ms,
        properties: json!({
            "market_family": "prediction",
            "schema_version": mission.schema_version,
            "mission_id": mission.mission_id,
            "lane": mission.lane,
            "target": mission.target,
            "symbols": mission.symbols,
            "horizon": mission.horizon,
            "data_snapshot_id": mission.data_snapshot_id,
            "time_cohort_boundary_ms": mission.time_cohort_boundary_ms,
            "max_candidates": mission.search_budget.max_candidates,
            "max_seconds": mission.search_budget.max_seconds,
            "split": split.as_str(),
        }),
    };
    run_obj.validate()?;

    let owns_link = LinkRecord {
        schema: SCHEMA_VERSION,
        from_rid: campaign_rid,
        link_type: LinkType::Owns,
        to_rid: run_rid.clone(),
        tenant: tenant.to_string(),
        markings: campaign_markings.union(&run_markings),
        created_at_ms: observed_at_ms,
    };
    owns_link.validate()?;

    let input_link = LinkRecord {
        schema: SCHEMA_VERSION,
        from_rid: cohort.rid.clone(),
        link_type: LinkType::InputTo,
        to_rid: run_rid,
        tenant: tenant.to_string(),
        markings: cohort.markings.union(&run_markings),
        created_at_ms: observed_at_ms,
    };
    input_link.validate()?;

    let batch = PredictionOntologyBatch {
        objects: vec![campaign_obj, run_obj],
        links: vec![owns_link, input_link],
    };
    batch.validate()?;
    Ok(batch)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prediction_loop::PredictionSearchBudget;
    use chrono::{TimeZone, Utc};
    use hft_ontology_schema::{InterfaceKind, PrincipalClearance, PrincipalRole};
    use ploy_market_data::polymarket_evidence::{
        PolymarketCatalogReceipt, PolymarketCatalogReceiptState, PolymarketCatalogVerifier,
        PolymarketEvidenceAvailability, PolymarketResearchTask,
    };
    use std::collections::BTreeSet;

    fn hash(c: char) -> String {
        c.to_string().repeat(64)
    }

    fn ready_receipt(
        market_id: &str,
        receipt_char: char,
        start_ms: i64,
        end_ms: i64,
    ) -> PolymarketCatalogReceipt {
        PolymarketCatalogReceipt {
            receipt_sha256: hash(receipt_char),
            market_id: market_id.to_owned(),
            content_sha256: hash('b'),
            manifest_sha256: hash('c'),
            qualification_sha256: hash('d'),
            success_sha256: Some(hash('e')),
            verifier: PolymarketCatalogVerifier::new(hash('f'), hash('a'), hash('b'), hash('c'))
                .unwrap(),
            event_start: Utc.timestamp_millis_opt(start_ms).single(),
            event_end: Utc.timestamp_millis_opt(end_ms).single(),
            up_token_id: Some(format!("{market_id}-up")),
            down_token_id: Some(format!("{market_id}-down")),
            sequence: None,
            coverage: None,
            trade_completion: None,
            availability: Some(PolymarketEvidenceAvailability {
                contract: None,
                books: None,
                references: None,
                trades: None,
                settlement: Utc.timestamp_millis_opt(end_ms).single(),
            }),
            state: PolymarketCatalogReceiptState::Ready,
            reasons: Vec::new(),
            supported_tasks: vec![PolymarketResearchTask::Btc5mBacktest],
        }
    }

    fn sample_partition() -> EventCohortPartition {
        let train = ready_receipt("pm-btc-train-01", '1', 1_000_000, 1_300_000);
        let holdout = ready_receipt("pm-btc-holdout-01", '2', 2_000_000, 2_300_000);
        EventCohortPartition::from_ready_entries([&train, &holdout], 1_500_000)
            .expect("valid sample event cohort partition")
    }

    fn sample_mission() -> PredictionResearchMission {
        PredictionResearchMission {
            schema_version: "prediction_research_mission.v2".into(),
            mission_id: "pm-btc-mcts-001".into(),
            lane: "btc_5m_settlement".into(),
            objective: "maximize_executable_settlement_pnl".into(),
            hypothesis_scope: "probability_blend_only".into(),
            mutable_scope: vec!["probability_blend".into()],
            data_snapshot_id: hash('a'),
            target: "full_depth_settlement_executable_pnl".into(),
            symbols: vec!["BTC".into()],
            horizon: "5m".into(),
            time_cohort_boundary_ms: 1_784_268_000_000,
            prompt_snapshot_id: hash('b'),
            search_policy_snapshot_id: hash('c'),
            search_budget: PredictionSearchBudget {
                max_candidates: 16,
                max_seconds: 600,
            },
        }
    }

    #[test]
    fn prediction_cohort_and_loop_run_share_ontology_interfaces_and_isolate_holdout() {
        let tenant = "tenant-pm";
        let partition = sample_partition();
        assert_eq!(partition.train_market_ids(), ["pm-btc-train-01"]);
        assert_eq!(partition.held_out_market_ids(), ["pm-btc-holdout-01"]);
        let mission = sample_mission();

        let dev_cohort =
            project_prediction_cohort(tenant, &partition, PredictionCohortSplit::Dev, 2_000)
                .unwrap();
        let holdout_cohort = project_prediction_cohort(
            tenant,
            &partition,
            PredictionCohortSplit::SealedHoldout,
            2_000,
        )
        .unwrap();

        // Polymorphic shared Interfaces match CEX CexDataView (`DatasetView`, `ContentAddressedArtifact`).
        assert!(dev_cohort.interfaces.contains(&InterfaceKind::DatasetView));
        assert!(dev_cohort
            .interfaces
            .contains(&InterfaceKind::ContentAddressedArtifact));
        assert_ne!(dev_cohort.rid, holdout_cohort.rid);
        // Dev cohort NEVER leaks held_out_market_ids.
        assert!(dev_cohort.properties.get("held_out_market_ids").is_none());
        assert_eq!(
            holdout_cohort.properties["held_out_market_ids"],
            json!(["pm-btc-holdout-01"])
        );

        let dev_run = project_prediction_loop_run(
            tenant,
            &mission,
            &dev_cohort,
            PredictionCohortSplit::Dev,
            2_001,
        )
        .unwrap();
        let holdout_run = project_prediction_loop_run(
            tenant,
            &mission,
            &holdout_cohort,
            PredictionCohortSplit::SealedHoldout,
            2_001,
        )
        .unwrap();

        assert!(dev_run.objects[0]
            .interfaces
            .contains(&InterfaceKind::ResearchLane));
        assert!(dev_run.objects[1]
            .interfaces
            .contains(&InterfaceKind::ContentAddressedArtifact));
        assert_eq!(dev_run.links[0].link_type, LinkType::Owns);
        assert_eq!(dev_run.links[0].from_rid, dev_run.objects[0].rid);
        assert_eq!(dev_run.links[0].to_rid, dev_run.objects[1].rid);
        assert_eq!(dev_run.links[1].link_type, LinkType::InputTo);
        assert_eq!(dev_run.links[1].from_rid, dev_cohort.rid);
        assert_eq!(dev_run.links[1].to_rid, dev_run.objects[1].rid);

        // Mandatory Marking enforcement: M:DATA_DEV ResearchAgent reads dev objects, blocked from holdout.
        let dev_agent = PrincipalClearance {
            principal_id: "pm-agent-1".into(),
            tenant: tenant.into(),
            role: PrincipalRole::ResearchAgent,
            cleared_markings: MarkingSet::single(MandatoryMarking::DataDev),
            allowed_actions: BTreeSet::new(),
        };
        // Campaign is split-agnostic (M:DATA_DEV) and identical across splits;
        // ResearchRun and both links inherit cohort/split mandatory markings.
        assert_eq!(dev_run.objects[0], holdout_run.objects[0]);
        assert!(dev_agent.can_read(&dev_cohort.markings));
        assert!(dev_agent.can_read(&dev_run.objects[0].markings));
        assert!(dev_agent.can_read(&dev_run.objects[1].markings));
        assert!(!dev_agent.can_read(&holdout_cohort.markings));
        assert!(dev_agent.can_read(&holdout_run.objects[0].markings));
        assert!(!dev_agent.can_read(&holdout_run.objects[1].markings));
        assert!(!dev_agent.can_read(&holdout_run.links[0].markings));
        assert!(!dev_agent.can_read(&holdout_run.links[1].markings));

        // Even if someone passes Split::Dev against a SealedHoldout cohort, run & link markings inherit holdout!
        let mixed = project_prediction_loop_run(
            tenant,
            &mission,
            &holdout_cohort,
            PredictionCohortSplit::Dev,
            2_002,
        )
        .unwrap();
        assert!(mixed.objects[1]
            .markings
            .contains(MandatoryMarking::DataSealedHoldout));
        assert!(!dev_agent.can_read(&mixed.objects[1].markings));
        assert!(!dev_agent.can_read(&mixed.links[0].markings));
        assert!(!dev_agent.can_read(&mixed.links[1].markings));
    }
}
