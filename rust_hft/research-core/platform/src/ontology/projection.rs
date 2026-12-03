//! Phase 2 pure-Rust Semantic Layer projectors, Marking-enforced in-memory
//! `OntologyStore`, and read-only Functions on Objects (FoO).
use crate::{
    build::BuildArtifact,
    identity,
    ontology::schema::{
        ActionType, ExperienceRecord, InterfaceKind, LineageGraph, LinkRecord, LinkType,
        MandatoryMarking, MarkingSet, ObjectEnvelope, ObjectType, Plane, PrincipalClearance, Rid,
        TimeSeriesBinding, TraversalBounds, TraversalDirection, SCHEMA_VERSION,
    },
    orchestrator::Task,
    research::{Experiment, Session, SessionSnapshot},
    valid_digest,
};
use anyhow::{ensure, Result};
use hft_cex_research_input::data::{PublishedView, Split};
use hft_research_worker_contracts::research::Run;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

pub const MAX_SEARCH_LIMIT: usize = 256;

/// Maps dataset split boundaries directly to Mandatory Security Markings.
pub const fn split_marking(split: Split) -> MandatoryMarking {
    match split {
        Split::Train => MandatoryMarking::DataDev,
        Split::Validation => MandatoryMarking::DataIndSelect,
        Split::Holdout => MandatoryMarking::DataSealedHoldout,
    }
}

#[derive(Debug, Clone, Default)]
pub struct ProjectedBatch {
    pub objects: Vec<ObjectEnvelope>,
    pub links: Vec<LinkRecord>,
    pub time_series: Vec<TimeSeriesBinding>,
}

fn build_envelope(
    rid: Rid,
    tenant: &str,
    markings: MarkingSet,
    content_sha256: Option<String>,
    revision: i64,
    observed_at_ms: i64,
    properties: Value,
) -> Result<ObjectEnvelope> {
    let object_type = rid.object_type();
    let envelope = ObjectEnvelope {
        schema: SCHEMA_VERSION,
        rid,
        object_type,
        plane: object_type.plane(),
        tenant: tenant.to_string(),
        interfaces: object_type.interfaces().iter().copied().collect(),
        markings,
        content_sha256,
        revision,
        observed_at_ms,
        properties,
    };
    envelope.validate()?;
    Ok(envelope)
}

fn build_link(
    from_rid: Rid,
    link_type: LinkType,
    to_rid: Rid,
    tenant: &str,
    from_markings: &MarkingSet,
    to_markings: &MarkingSet,
    created_at_ms: i64,
) -> Result<LinkRecord> {
    let link = LinkRecord {
        schema: SCHEMA_VERSION,
        from_rid,
        link_type,
        to_rid,
        tenant: tenant.to_string(),
        markings: from_markings.union(to_markings),
        created_at_ms,
    };
    link.validate()?;
    Ok(link)
}

pub fn project_published_view(
    tenant: &str,
    view: &PublishedView,
    source_receipt_sha256: &str,
    observed_at_ms: i64,
) -> Result<ProjectedBatch> {
    let spec_id = view.spec.id()?;
    let manifest_sha256 = identity(view)?;
    ensure!(
        valid_digest(&view.prepared_id),
        "invalid prepared_id physical ClickHouse generation"
    );
    ensure!(
        valid_digest(source_receipt_sha256) && view.source_receipt_sha256 == source_receipt_sha256,
        "source_receipt_sha256 mismatch for PublishedView projection"
    );
    let view_marking = MarkingSet::single(split_marking(view.spec.split));
    let receipt_marking = MarkingSet::single(MandatoryMarking::DataDev);

    let receipt_rid = Rid::new(ObjectType::VerificationReceipt, source_receipt_sha256)?;
    // Bind CexDataView RID to canonical manifest_sha256 = identity(view), matching
    // research.views.manifest_sha256, Run.data_manifest_sha256, and TaskSpec.view_manifest_sha256.
    let view_rid = Rid::new(ObjectType::CexDataView, &manifest_sha256)?;

    let receipt_obj = build_envelope(
        receipt_rid.clone(),
        tenant,
        receipt_marking.clone(),
        Some(source_receipt_sha256.to_string()),
        0,
        observed_at_ms,
        json!({
            "receipt_sha256": source_receipt_sha256,
            "venue": view.spec.venue,
            "instrument": view.spec.instrument,
            "market": view.spec.market,
        }),
    )?;

    let view_obj = build_envelope(
        view_rid.clone(),
        tenant,
        view_marking.clone(),
        Some(manifest_sha256.clone()),
        0,
        observed_at_ms,
        json!({
            "view_id": spec_id,
            "manifest_sha256": manifest_sha256,
            "published_view": view,
        }),
    )?;

    let link = build_link(
        receipt_rid,
        LinkType::Materializes,
        view_rid.clone(),
        tenant,
        &receipt_marking,
        &view_marking,
        observed_at_ms,
    )?;

    // Bind ClickHouse `research.prepared_features.view_id` directly to the physical
    // generation (`view.prepared_id`) used by `clickhouse.rs::query`.
    let ts = TimeSeriesBinding {
        rid: view_rid,
        table_name: "research.prepared_features".to_string(),
        series_key: view.prepared_id.clone(),
        metric_names: view.spec.feature_names.clone(),
    };
    ts.validate()?;

    Ok(ProjectedBatch {
        objects: vec![receipt_obj, view_obj],
        links: vec![link],
        time_series: vec![ts],
    })
}

pub fn project_build_artifact(
    tenant: &str,
    artifact: &BuildArtifact,
    observed_at_ms: i64,
) -> Result<ObjectEnvelope> {
    let artifact_id = artifact.id()?;
    let rid = Rid::new(ObjectType::BuildArtifact, &artifact_id)?;
    build_envelope(
        rid,
        tenant,
        MarkingSet::single(MandatoryMarking::DataDev),
        Some(artifact_id),
        0,
        observed_at_ms,
        serde_json::to_value(artifact)?,
    )
}

pub fn project_experiment(
    tenant: &str,
    experiment: &Experiment,
    observed_at_ms: i64,
) -> Result<ObjectEnvelope> {
    let exp_id = experiment.id()?;
    let rid = Rid::new(ObjectType::Experiment, &exp_id)?;
    build_envelope(
        rid,
        tenant,
        MarkingSet::single(MandatoryMarking::DataDev),
        Some(exp_id),
        0,
        observed_at_ms,
        serde_json::to_value(experiment)?,
    )
}

pub fn project_run(
    tenant: &str,
    run: &Run,
    view_split: Split,
    observed_at_ms: i64,
) -> Result<ProjectedBatch> {
    let run_id = run.id()?;
    let run_marking = MarkingSet::single(split_marking(view_split));
    let dev_marking = MarkingSet::single(MandatoryMarking::DataDev);

    let run_rid = Rid::new(ObjectType::ResearchRun, &run_id)?;
    let exp_rid = Rid::new(ObjectType::Experiment, &run.experiment_sha256)?;
    let build_rid = Rid::new(ObjectType::BuildArtifact, &run.build_artifact_sha256)?;
    let view_rid = Rid::new(ObjectType::CexDataView, &run.data_manifest_sha256)?;

    let run_obj = build_envelope(
        run_rid.clone(),
        tenant,
        run_marking.clone(),
        Some(run_id),
        0,
        observed_at_ms,
        serde_json::to_value(run)?,
    )?;

    let links = vec![
        build_link(
            exp_rid,
            LinkType::Owns,
            run_rid.clone(),
            tenant,
            &dev_marking,
            &run_marking,
            observed_at_ms,
        )?,
        build_link(
            build_rid,
            LinkType::ExecutesIn,
            run_rid.clone(),
            tenant,
            &dev_marking,
            &run_marking,
            observed_at_ms,
        )?,
        build_link(
            view_rid,
            LinkType::InputTo,
            run_rid,
            tenant,
            &run_marking,
            &run_marking,
            observed_at_ms,
        )?,
    ];

    Ok(ProjectedBatch {
        objects: vec![run_obj],
        links,
        time_series: Vec::new(),
    })
}

pub fn project_task(
    tenant: &str,
    task: &Task,
    view_split: Split,
    revision: i64,
    observed_at_ms: i64,
) -> Result<ProjectedBatch> {
    ensure!(valid_digest(&task.id), "invalid task id");
    let marking = MarkingSet::single(split_marking(view_split));
    let task_rid = Rid::new(ObjectType::ComputeTask, &task.id)?;
    let run_rid = Rid::new(ObjectType::ResearchRun, &task.spec.run_manifest_sha256)?;
    let view_rid = Rid::new(ObjectType::CexDataView, &task.spec.view_manifest_sha256)?;

    let task_obj = build_envelope(
        task_rid.clone(),
        tenant,
        marking.clone(),
        Some(task.id.clone()),
        revision,
        observed_at_ms,
        serde_json::to_value(task)?,
    )?;

    let links = vec![
        build_link(
            run_rid,
            LinkType::DispatchedAs,
            task_rid.clone(),
            tenant,
            &marking,
            &marking,
            observed_at_ms,
        )?,
        build_link(
            view_rid,
            LinkType::InputTo,
            task_rid,
            tenant,
            &marking,
            &marking,
            observed_at_ms,
        )?,
    ];

    Ok(ProjectedBatch {
        objects: vec![task_obj],
        links,
        time_series: Vec::new(),
    })
}

pub fn project_session(
    tenant: &str,
    session: &Session,
    observed_at_ms: i64,
) -> Result<ProjectedBatch> {
    let session_id = session.id()?;
    let dev = MarkingSet::single(MandatoryMarking::DataDev);
    let session_rid = Rid::new(ObjectType::AgentSession, &session_id)?;
    let exp_rid = Rid::new(ObjectType::Experiment, &session.experiment_sha256)?;

    let obj = build_envelope(
        session_rid.clone(),
        tenant,
        dev.clone(),
        Some(session_id),
        0,
        observed_at_ms,
        serde_json::to_value(session)?,
    )?;
    let link = build_link(
        exp_rid,
        LinkType::Owns,
        session_rid,
        tenant,
        &dev,
        &dev,
        observed_at_ms,
    )?;
    Ok(ProjectedBatch {
        objects: vec![obj],
        links: vec![link],
        time_series: Vec::new(),
    })
}

pub fn project_session_snapshot(
    tenant: &str,
    snapshot: &SessionSnapshot,
    observed_at_ms: i64,
) -> Result<ProjectedBatch> {
    let snapshot_id = snapshot.id()?;
    let dev = MarkingSet::single(MandatoryMarking::DataDev);
    let snapshot_rid = Rid::new(ObjectType::SessionSnapshot, &snapshot_id)?;
    let session_rid = Rid::new(ObjectType::AgentSession, &snapshot.session_sha256)?;

    let obj = build_envelope(
        snapshot_rid.clone(),
        tenant,
        dev.clone(),
        Some(snapshot_id),
        0,
        observed_at_ms,
        serde_json::to_value(snapshot)?,
    )?;

    let mut links = vec![build_link(
        session_rid,
        LinkType::HasSnapshot,
        snapshot_rid.clone(),
        tenant,
        &dev,
        &dev,
        observed_at_ms,
    )?];

    if let Some(parent_sha) = &snapshot.parent_snapshot_sha256 {
        let parent_rid = Rid::new(ObjectType::SessionSnapshot, parent_sha)?;
        links.push(build_link(
            snapshot_rid,
            LinkType::ParentSnapshot,
            parent_rid,
            tenant,
            &dev,
            &dev,
            observed_at_ms,
        )?);
    }

    Ok(ProjectedBatch {
        objects: vec![obj],
        links,
        time_series: Vec::new(),
    })
}

pub fn project_experience_record(
    tenant: &str,
    record: &ExperienceRecord,
    observed_at_ms: i64,
) -> Result<ProjectedBatch> {
    let exp_id = record.id()?;
    let dev = MarkingSet::single(MandatoryMarking::DataDev);
    let exp_rid = Rid::new(ObjectType::ExperienceRecord, &exp_id)?;

    let obj = build_envelope(
        exp_rid.clone(),
        tenant,
        dev.clone(),
        Some(exp_id),
        0,
        observed_at_ms,
        serde_json::to_value(record)?,
    )?;
    let link = build_link(
        record.source_evaluation_rid.clone(),
        LinkType::DistillsInto,
        exp_rid,
        tenant,
        &dev,
        &dev,
        observed_at_ms,
    )?;
    Ok(ProjectedBatch {
        objects: vec![obj],
        links: vec![link],
        time_series: Vec::new(),
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeTwinSnapshot {
    pub instance_id: String,
    pub deployment_envelope_id: Option<String>,
    pub mode: String,
    pub state: String,
    pub policy_hash: String,
    pub revision: i64,
    pub observed_at_ms: i64,
}

/// Read-only Runtime Digital Twin projection (Phase 4 contract preview; carries M:RUNTIME_OBSERVE).
pub fn project_runtime_twin_instance(
    tenant: &str,
    snapshot: &RuntimeTwinSnapshot,
) -> Result<ProjectedBatch> {
    ensure!(
        matches!(
            snapshot.mode.as_str(),
            "quotes_only" | "paper" | "shadow" | "live_small"
        ) && matches!(
            snapshot.state.as_str(),
            "active" | "degraded" | "paused" | "emergency"
        ) && valid_digest(&snapshot.policy_hash),
        "invalid runtime twin snapshot metadata"
    );
    let obs = MarkingSet::single(MandatoryMarking::RuntimeObserve);
    let rt_rid = Rid::new(ObjectType::RuntimeInstance, &snapshot.instance_id)?;
    let obj = build_envelope(
        rt_rid.clone(),
        tenant,
        obs.clone(),
        None,
        snapshot.revision,
        snapshot.observed_at_ms,
        json!({
            "instance_id": snapshot.instance_id,
            "mode": snapshot.mode,
            "state": snapshot.state,
            "policy_hash": snapshot.policy_hash,
            "live_small_fail_closed": true,
        }),
    )?;

    let mut links = Vec::new();
    if let Some(envelope_id) = &snapshot.deployment_envelope_id {
        let env_rid = Rid::new(ObjectType::DeploymentEnvelope, envelope_id)?;
        links.push(build_link(
            env_rid,
            LinkType::Activates,
            rt_rid.clone(),
            tenant,
            &obs,
            &obs,
            snapshot.observed_at_ms,
        )?);
    }

    let ts = TimeSeriesBinding {
        rid: rt_rid,
        table_name: "runtime.attribution_metrics".to_string(),
        series_key: snapshot.instance_id.clone(),
        metric_names: vec![
            "net_pnl".into(),
            "slippage_bps".into(),
            "order_latency_us".into(),
        ],
    };
    ts.validate()?;

    Ok(ProjectedBatch {
        objects: vec![obj],
        links,
        time_series: vec![ts],
    })
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObjectSearchFilter {
    pub plane: Option<Plane>,
    pub object_type: Option<ObjectType>,
    pub interface: Option<InterfaceKind>,
    pub limit: Option<usize>,
}

/// In-memory Marking-enforced Semantic Graph Engine for Phase 2 verification
/// and deterministic offline Functions on Objects (FoO).
/// Storage is tenant-scoped so shared content-addressed artifacts can be
/// projected independently per tenant without cross-tenant interference.
#[derive(Debug, Default)]
pub struct OntologyStore {
    objects: BTreeMap<(String, Rid), ObjectEnvelope>,
    links: BTreeMap<(String, Rid, LinkType, Rid), LinkRecord>,
    time_series: BTreeMap<(String, Rid), TimeSeriesBinding>,
    experiences: BTreeMap<(String, Rid), ExperienceRecord>,
}

impl OntologyStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn apply_batch(&mut self, batch: ProjectedBatch) -> Result<()> {
        let batch_tenant = batch.objects.first().map(|o| o.tenant.clone());
        for obj in batch.objects {
            self.upsert_object(obj)?;
        }
        for link in batch.links {
            self.upsert_link(link)?;
        }
        for ts in batch.time_series {
            let tenant = batch_tenant.as_deref().ok_or_else(|| {
                anyhow::anyhow!("time-series batch requires a tenant-scoped object")
            })?;
            self.register_time_series(tenant, ts)?;
        }
        Ok(())
    }

    pub fn upsert_object(&mut self, obj: ObjectEnvelope) -> Result<()> {
        obj.validate()?;
        let key = (obj.tenant.clone(), obj.rid.clone());
        if let Some(existing) = self.objects.get(&key) {
            // Enforce monotonic revision across ALL object types (including state-tracked
            // content-keyed projections such as ComputeTask).
            ensure!(
                obj.revision >= existing.revision,
                "stale revision {} < {} for {}",
                obj.revision,
                existing.revision,
                obj.rid
            );
            if obj.object_type.is_content_addressed() {
                ensure!(
                    existing.content_sha256 == obj.content_sha256
                        && existing.markings == obj.markings,
                    "cannot mutate immutable content-addressed ontology object {}",
                    obj.rid
                );
                if obj.object_type != ObjectType::ComputeTask {
                    ensure!(
                        existing.properties == obj.properties,
                        "cannot mutate properties of immutable object {}",
                        obj.rid
                    );
                } else if obj.revision == existing.revision {
                    ensure!(
                        existing.properties == obj.properties,
                        "conflicting ComputeTask payload at same revision {} for {}",
                        obj.revision,
                        obj.rid
                    );
                }
            }
        }
        self.objects.insert(key, obj);
        Ok(())
    }

    pub fn upsert_link(&mut self, link: LinkRecord) -> Result<()> {
        link.validate()?;
        let from = self
            .objects
            .get(&(link.tenant.clone(), link.from_rid.clone()))
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "link source object does not exist in tenant {}: {}",
                    link.tenant,
                    link.from_rid
                )
            })?;
        let to = self
            .objects
            .get(&(link.tenant.clone(), link.to_rid.clone()))
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "link target object does not exist in tenant {}: {}",
                    link.tenant,
                    link.to_rid
                )
            })?;
        // Mandatory Marking propagation: link markings must cover both endpoints.
        ensure!(
            from.markings.is_subset_of(&link.markings) && to.markings.is_subset_of(&link.markings),
            "link markings must be a superset of both source and target markings"
        );
        self.links.insert(
            (
                link.tenant.clone(),
                link.from_rid.clone(),
                link.link_type,
                link.to_rid.clone(),
            ),
            link,
        );
        Ok(())
    }

    pub fn register_time_series(&mut self, tenant: &str, binding: TimeSeriesBinding) -> Result<()> {
        binding.validate()?;
        let key = (tenant.to_string(), binding.rid.clone());
        ensure!(
            self.objects.contains_key(&key),
            "time-series binding target object missing in tenant {tenant}: {}",
            binding.rid
        );
        self.time_series.insert(key, binding);
        Ok(())
    }

    pub fn record_experience(
        &mut self,
        clearance: &PrincipalClearance,
        record: ExperienceRecord,
        observed_at_ms: i64,
    ) -> Result<Rid> {
        clearance.validate()?;
        record.validate()?;
        ensure!(
            clearance.can_apply_action(ActionType::DistillExperienceRecord, &record.markings),
            "principal {} is not authorized to distill ACO experience records",
            clearance.principal_id
        );
        let source_eval = self
            .objects
            .get(&(
                clearance.tenant.clone(),
                record.source_evaluation_rid.clone(),
            ))
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "source evaluation object missing: {}",
                    record.source_evaluation_rid
                )
            })?;
        ensure!(
            source_eval.markings == MarkingSet::single(MandatoryMarking::DataDev),
            "ACO experience can only be distilled from M:DATA_DEV evaluations in the same tenant"
        );
        let batch = project_experience_record(&clearance.tenant, &record, observed_at_ms)?;
        let exp_rid = batch.objects[0].rid.clone();
        self.apply_batch(batch)?;
        self.experiences
            .insert((clearance.tenant.clone(), exp_rid.clone()), record);
        Ok(exp_rid)
    }

    pub fn get_object(
        &self,
        clearance: &PrincipalClearance,
        rid: &Rid,
    ) -> Result<Option<ObjectEnvelope>> {
        clearance.validate()?;
        let Some(obj) = self.objects.get(&(clearance.tenant.clone(), rid.clone())) else {
            return Ok(None);
        };
        if !clearance.can_read(&obj.markings) {
            return Ok(None);
        }
        Ok(Some(obj.clone()))
    }

    pub fn search_objects(
        &self,
        clearance: &PrincipalClearance,
        filter: &ObjectSearchFilter,
    ) -> Result<Vec<ObjectEnvelope>> {
        clearance.validate()?;
        let limit = filter.limit.unwrap_or(64);
        ensure!(
            (1..=MAX_SEARCH_LIMIT).contains(&limit),
            "search limit must be in 1..={MAX_SEARCH_LIMIT}"
        );
        let mut results = Vec::new();
        for ((tenant, _), obj) in &self.objects {
            if tenant != &clearance.tenant || !clearance.can_read(&obj.markings) {
                continue;
            }
            if filter.plane.is_some_and(|p| obj.plane != p) {
                continue;
            }
            if filter.object_type.is_some_and(|t| obj.object_type != t) {
                continue;
            }
            if filter
                .interface
                .is_some_and(|i| !obj.interfaces.contains(&i))
            {
                continue;
            }
            results.push(obj.clone());
            if results.len() >= limit {
                break;
            }
        }
        Ok(results)
    }

    pub fn traverse_links(
        &self,
        clearance: &PrincipalClearance,
        start: &Rid,
        direction: TraversalDirection,
        bounds: TraversalBounds,
    ) -> Result<LineageGraph> {
        clearance.validate()?;
        bounds.validate()?;

        let Some(root_obj) = self.get_object(clearance, start)? else {
            return Ok(LineageGraph {
                root: start.clone(),
                objects: Vec::new(),
                links: Vec::new(),
                truncated: false,
            });
        };

        let mut visited: BTreeMap<Rid, ObjectEnvelope> = BTreeMap::new();
        let mut collected_links: BTreeMap<(Rid, LinkType, Rid), LinkRecord> = BTreeMap::new();
        let mut queue: VecDeque<(Rid, u8)> = VecDeque::new();
        let mut truncated = false;

        visited.insert(root_obj.rid.clone(), root_obj);
        queue.push_back((start.clone(), 0));

        while let Some((current, depth)) = queue.pop_front() {
            if depth >= bounds.max_depth {
                continue;
            }
            for ((tenant, _, _, _), link) in &self.links {
                if tenant != &clearance.tenant {
                    continue;
                }
                let next_rid = match direction {
                    TraversalDirection::Outbound if link.from_rid == current => &link.to_rid,
                    TraversalDirection::Inbound if link.to_rid == current => &link.from_rid,
                    TraversalDirection::Both if link.from_rid == current => &link.to_rid,
                    TraversalDirection::Both if link.to_rid == current => &link.from_rid,
                    _ => continue,
                };
                if !visited.contains_key(next_rid) && visited.len() >= bounds.max_nodes {
                    if clearance.can_read(&link.markings) {
                        truncated = true;
                    }
                    continue;
                }
                let Some(next_obj) = self
                    .objects
                    .get(&(clearance.tenant.clone(), next_rid.clone()))
                else {
                    continue;
                };
                if !clearance.can_traverse(&link.markings, &next_obj.markings) {
                    continue;
                }
                if !visited.contains_key(next_rid) {
                    visited.insert(next_rid.clone(), next_obj.clone());
                    queue.push_back((next_rid.clone(), depth + 1));
                }
                collected_links.insert(
                    (link.from_rid.clone(), link.link_type, link.to_rid.clone()),
                    link.clone(),
                );
            }
        }

        Ok(LineageGraph {
            root: start.clone(),
            objects: visited.into_values().collect(),
            links: collected_links.into_values().collect(),
            truncated,
        })
    }

    /// Function on Objects (FoO): bidirectional bounded lineage trace filtered by Markings.
    pub fn trace_full_lineage(
        &self,
        clearance: &PrincipalClearance,
        rid: &Rid,
        bounds: TraversalBounds,
    ) -> Result<LineageGraph> {
        self.traverse_links(clearance, rid, TraversalDirection::Both, bounds)
    }

    /// Function on Objects (FoO): query structured ACO Experience Bank (`M:DATA_DEV` only).
    pub fn query_experience_bank(
        &self,
        clearance: &PrincipalClearance,
        market_family: Option<&str>,
        failure_signature: Option<&str>,
        limit: usize,
    ) -> Result<Vec<ExperienceRecord>> {
        clearance.validate()?;
        ensure!(
            (1..=MAX_SEARCH_LIMIT).contains(&limit),
            "experience query limit must be in 1..={MAX_SEARCH_LIMIT}"
        );
        if !clearance.can_read(&MarkingSet::single(MandatoryMarking::DataDev)) {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        for ((tenant, rid), rec) in &self.experiences {
            if tenant != &clearance.tenant {
                continue;
            }
            let Some(obj) = self.objects.get(&(tenant.clone(), rid.clone())) else {
                continue;
            };
            if !clearance.can_read(&obj.markings) {
                continue;
            }
            if market_family.is_some_and(|mf| rec.market_family != mf) {
                continue;
            }
            if failure_signature.is_some_and(|fs| rec.failure_signature.as_deref() != Some(fs)) {
                continue;
            }
            out.push(rec.clone());
            if out.len() >= limit {
                break;
            }
        }
        Ok(out)
    }

    pub fn time_series_binding(
        &self,
        clearance: &PrincipalClearance,
        rid: &Rid,
    ) -> Result<Option<TimeSeriesBinding>> {
        if self.get_object(clearance, rid)?.is_none() {
            return Ok(None);
        }
        Ok(self
            .time_series
            .get(&(clearance.tenant.clone(), rid.clone()))
            .cloned())
    }

    pub fn object_count(&self) -> usize {
        self.objects.len()
    }

    pub fn link_count(&self) -> usize {
        self.links.len()
    }

    pub fn all_planes_present(&self) -> BTreeSet<Plane> {
        self.objects.values().map(|o| o.plane).collect()
    }
}
