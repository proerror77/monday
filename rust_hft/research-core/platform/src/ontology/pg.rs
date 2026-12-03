//! Phase 2 PostgreSQL Object Storage V2 projection adapter (`control` feature).
//! Reads existing `research.*` tables strictly read-only and projects them into
//! tenant-scoped additive `ontology.*` tables with SQL-layer Mandatory Marking enforcement.
use crate::{
    build::BuildArtifact,
    identity,
    ontology::{
        actions::{
            ActionAuditRecord, ActionParams, ActionRequest, ActionStatus, ActionValidationVerdict,
            PendingProposal, ProposalStatus,
        },
        projection::{
            project_build_artifact, project_experience_record, project_experiment,
            project_published_view, project_run, project_runtime_twin_instance, project_session,
            project_session_snapshot, project_task, ObjectSearchFilter, ProjectedBatch,
            MAX_SEARCH_LIMIT,
        },
        schema::{
            ActionType, ExperienceRecord, InterfaceKind, LineageGraph, LinkRecord, LinkType,
            MandatoryMarking, MarkingSet, ObjectEnvelope, ObjectType, Plane, PrincipalClearance,
            PrincipalRole, Rid, TimeSeriesBinding, TraversalBounds, TraversalDirection,
            SCHEMA_VERSION,
        },
    },
    orchestrator::Task,
    postgres::Ledger,
    research::{Experiment, Session, SessionSnapshot},
};
use anyhow::{bail, ensure, Result};
use hft_cex_research_input::data::{PublishedView, Split};
use hft_research_worker_contracts::{research::Run, task::TaskKind};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx_core::{query::query, row::Row, transaction::Transaction};
use sqlx_postgres::{PgPool, Postgres};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
    future::Future,
    pin::Pin,
    sync::Arc,
};

pub const ONTOLOGY_PROJECTION_MIGRATION: &str = include_str!("../../sql/ontology_projection.sql");
pub const ONTOLOGY_ACTIONS_MIGRATION: &str = include_str!("../../sql/ontology_actions.sql");

pub type PauseFuture<'a> = Pin<Box<dyn Future<Output = Result<String>> + Send + 'a>>;

/// Controlled runtime de-escalation bridge for Phase 4 (`RequestRuntimePause` only).
/// `RequestRuntimeResume` intentionally has no in-band RPC because `hft_control.proto`
/// permanently omits `ResumeTrading`; resuming requires a newly signed DeploymentEnvelope
/// and governed process restart.
pub trait RuntimeControlBridge: Send + Sync {
    /// Dispatch an authenticated, idempotent pause request for `runtime_instance_rid`
    /// and return a 64-hex SHA-256 receipt digest proving runtime acknowledgement.
    fn pause_runtime<'a>(
        &'a self,
        runtime_instance_rid: &'a Rid,
        reason: &'a str,
        idempotency_key: &'a str,
    ) -> PauseFuture<'a>;
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectionSummary {
    pub objects_upserted: usize,
    pub links_upserted: usize,
    pub time_series_upserted: usize,
}

#[derive(Clone)]
pub struct OntologyLedger {
    pool: PgPool,
    runtime_bridge: Option<Arc<dyn RuntimeControlBridge>>,
}

impl OntologyLedger {
    pub fn new(pool: PgPool) -> Self {
        Self {
            pool,
            runtime_bridge: None,
        }
    }

    /// Share the canonical `Ledger` PostgreSQL pool without opening a second pool
    /// or mutating research authority / schema state.
    pub fn from_ledger(ledger: &Ledger) -> Self {
        Self {
            pool: ledger.pool.clone(),
            runtime_bridge: None,
        }
    }

    /// Attach a verified runtime de-escalation bridge so `RequestRuntimePause`
    /// executes through the 2-phase recoverable `reserved -> applied` state machine.
    pub fn with_runtime_bridge(mut self, bridge: Arc<dyn RuntimeControlBridge>) -> Self {
        self.runtime_bridge = Some(bridge);
        self
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    async fn upsert_object_tx(
        tx: &mut Transaction<'_, Postgres>,
        obj: &ObjectEnvelope,
    ) -> Result<()> {
        obj.validate()?;
        let interfaces: Vec<String> = obj
            .interfaces
            .iter()
            .map(|i| i.as_str().to_string())
            .collect();
        let markings = obj.markings.as_pg_array();
        let allow_state_mutation =
            !obj.object_type.is_content_addressed() || obj.object_type == ObjectType::ComputeTask;
        let result = query(
            "INSERT INTO ontology.objects (tenant, rid, object_type, plane, interfaces, markings, content_sha256, revision, observed_at_ms, properties)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
             ON CONFLICT (tenant, rid) DO UPDATE SET
               revision = EXCLUDED.revision,
               observed_at_ms = EXCLUDED.observed_at_ms,
               properties = EXCLUDED.properties
             WHERE ontology.objects.markings = EXCLUDED.markings
               AND ontology.objects.content_sha256 IS NOT DISTINCT FROM EXCLUDED.content_sha256
               AND (
                 ($11::boolean AND EXCLUDED.revision > ontology.objects.revision)
                 OR (
                   EXCLUDED.revision = ontology.objects.revision
                   AND ontology.objects.properties = EXCLUDED.properties
                 )
               )",
        )
        .bind(&obj.tenant)
        .bind(obj.rid.as_str())
        .bind(obj.object_type.as_str())
        .bind(obj.plane.as_str())
        .bind(&interfaces)
        .bind(&markings)
        .bind(&obj.content_sha256)
        .bind(obj.revision)
        .bind(obj.observed_at_ms)
        .bind(&obj.properties)
        .bind(allow_state_mutation)
        .execute(&mut **tx)
        .await?;
        ensure!(
            result.rows_affected() == 1,
            "rejected stale or conflicting ontology object upsert for {}",
            obj.rid
        );
        Ok(())
    }

    async fn upsert_link_tx(tx: &mut Transaction<'_, Postgres>, link: &LinkRecord) -> Result<()> {
        link.validate()?;
        let markings = link.markings.as_pg_array();
        query(
            "INSERT INTO ontology.links (tenant, from_rid, link_type, to_rid, markings, created_at_ms)
             VALUES ($1, $2, $3, $4, $5, $6)
             ON CONFLICT (tenant, from_rid, link_type, to_rid) DO NOTHING",
        )
        .bind(&link.tenant)
        .bind(link.from_rid.as_str())
        .bind(link.link_type.as_str())
        .bind(link.to_rid.as_str())
        .bind(&markings)
        .bind(link.created_at_ms)
        .execute(&mut **tx)
        .await?;
        Ok(())
    }

    async fn upsert_ts_tx(
        tx: &mut Transaction<'_, Postgres>,
        tenant: &str,
        ts: &TimeSeriesBinding,
    ) -> Result<()> {
        ts.validate()?;
        query(
            "INSERT INTO ontology.time_series_bindings (tenant, rid, table_name, series_key, metric_names)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (tenant, rid) DO UPDATE SET
               table_name = EXCLUDED.table_name,
               series_key = EXCLUDED.series_key,
               metric_names = EXCLUDED.metric_names",
        )
        .bind(tenant)
        .bind(ts.rid.as_str())
        .bind(&ts.table_name)
        .bind(&ts.series_key)
        .bind(&ts.metric_names)
        .execute(&mut **tx)
        .await?;
        Ok(())
    }

    pub async fn apply_batch(
        &self,
        tenant: &str,
        batch: &ProjectedBatch,
    ) -> Result<ProjectionSummary> {
        ensure!(!tenant.is_empty() && tenant.len() <= 128, "invalid tenant");
        let mut tx = self.pool.begin().await?;
        for obj in &batch.objects {
            ensure!(obj.tenant == tenant, "batch object tenant mismatch");
            Self::upsert_object_tx(&mut tx, obj).await?;
        }
        for link in &batch.links {
            ensure!(link.tenant == tenant, "batch link tenant mismatch");
            Self::upsert_link_tx(&mut tx, link).await?;
        }
        for ts in &batch.time_series {
            Self::upsert_ts_tx(&mut tx, tenant, ts).await?;
        }
        tx.commit().await?;
        Ok(ProjectionSummary {
            objects_upserted: batch.objects.len(),
            links_upserted: batch.links.len(),
            time_series_upserted: batch.time_series.len(),
        })
    }

    /// Idempotently projects existing `research.*` rows for one tenant into `ontology.*`.
    /// Performs strictly read-only SELECTs on `research.*` and writes only `ontology.*`.
    pub async fn project_from_research_ledger(
        &self,
        tenant: &str,
        observed_at_ms: i64,
    ) -> Result<ProjectionSummary> {
        ensure!(
            !tenant.is_empty() && tenant.len() <= 128 && observed_at_ms >= 0,
            "invalid projection parameters"
        );
        let mut combined = ProjectedBatch::default();
        // Map authoritative published manifest_sha256 -> Split (NOT spec view_id).
        let mut published_view_splits: HashMap<String, Split> = HashMap::new();

        // 1. Published DataViews (shared across tenants, stored tenant-scoped)
        let view_rows = query(
            "SELECT view_id, manifest_sha256, manifest, source_receipt_sha256 FROM research.views",
        )
        .fetch_all(&self.pool)
        .await?;
        for row in view_rows {
            let stored_view_id: String = row.get("view_id");
            let stored_manifest_sha: String = row.get("manifest_sha256");
            let manifest: Value = row.get("manifest");
            let receipt_sha: String = row.get("source_receipt_sha256");
            let view: PublishedView = serde_json::from_value(manifest)?;
            ensure!(
                view.spec.id()? == stored_view_id && identity(&view)? == stored_manifest_sha,
                "research.views manifest_sha256/view_id digest mismatch"
            );
            published_view_splits.insert(stored_manifest_sha, view.spec.split);
            let batch = project_published_view(tenant, &view, &receipt_sha, observed_at_ms)?;
            combined.objects.extend(batch.objects);
            combined.links.extend(batch.links);
            combined.time_series.extend(batch.time_series);
        }

        // 2. BuildArtifacts (shared across tenants, stored tenant-scoped)
        let build_rows = query("SELECT document FROM research.build_artifacts")
            .fetch_all(&self.pool)
            .await?;
        for row in build_rows {
            let doc: Value = row.get("document");
            let artifact: BuildArtifact = serde_json::from_value(doc)?;
            combined
                .objects
                .push(project_build_artifact(tenant, &artifact, observed_at_ms)?);
        }

        // 3. Experiments
        let exp_rows = query("SELECT document FROM research.experiments WHERE tenant = $1")
            .bind(tenant)
            .fetch_all(&self.pool)
            .await?;
        for row in exp_rows {
            let doc: Value = row.get("document");
            let exp: Experiment = serde_json::from_value(doc)?;
            combined
                .objects
                .push(project_experiment(tenant, &exp, observed_at_ms)?);
        }

        // 4. Runs (fail-closed if a non-Prepare run references an unknown PublishedView)
        let run_rows = query("SELECT document FROM research.runs WHERE tenant = $1")
            .bind(tenant)
            .fetch_all(&self.pool)
            .await?;
        for row in run_rows {
            let doc: Value = row.get("document");
            let run: Run = serde_json::from_value(doc)?;
            let (split, has_published_view) =
                match published_view_splits.get(&run.data_manifest_sha256) {
                    Some(&split) => (split, true),
                    None if run.kind == TaskKind::Prepare => (Split::Train, false),
                    None => anyhow::bail!(
                        "non-prepare run {} references unpublished DataView manifest {}",
                        run.id()?,
                        run.data_manifest_sha256
                    ),
                };
            let mut batch = project_run(tenant, &run, split, observed_at_ms)?;
            if !has_published_view {
                batch.links.retain(|l| l.link_type != LinkType::InputTo);
            }
            combined.objects.extend(batch.objects);
            combined.links.extend(batch.links);
        }

        // 5. Tasks (fail-closed if a non-Prepare task references an unknown PublishedView)
        let task_rows = query("SELECT document, revision FROM research.tasks WHERE tenant = $1")
            .bind(tenant)
            .fetch_all(&self.pool)
            .await?;
        for row in task_rows {
            let doc: Value = row.get("document");
            let revision: i64 = row.get("revision");
            let task: Task = serde_json::from_value(doc)?;
            let (split, has_published_view) =
                match published_view_splits.get(&task.spec.view_manifest_sha256) {
                    Some(&split) => (split, true),
                    None if task.spec.kind == TaskKind::Prepare => (Split::Train, false),
                    None => anyhow::bail!(
                        "non-prepare task {} references unpublished DataView manifest {}",
                        task.id,
                        task.spec.view_manifest_sha256
                    ),
                };
            let mut batch = project_task(tenant, &task, split, revision, observed_at_ms)?;
            if !has_published_view {
                batch.links.retain(|l| l.link_type != LinkType::InputTo);
            }
            combined.objects.extend(batch.objects);
            combined.links.extend(batch.links);
        }

        // 6. Sessions & Snapshots
        let session_rows = query("SELECT document FROM research.sessions WHERE tenant = $1")
            .bind(tenant)
            .fetch_all(&self.pool)
            .await?;
        for row in session_rows {
            let doc: Value = row.get("document");
            let session: Session = serde_json::from_value(doc)?;
            let batch = project_session(tenant, &session, observed_at_ms)?;
            combined.objects.extend(batch.objects);
            combined.links.extend(batch.links);
        }

        let snap_rows = query(
            "SELECT ss.document FROM research.session_snapshots ss
             JOIN research.sessions s ON s.session_sha256 = ss.session_sha256
             WHERE s.tenant = $1
             ORDER BY ss.recorded_at ASC",
        )
        .bind(tenant)
        .fetch_all(&self.pool)
        .await?;
        for row in snap_rows {
            let doc: Value = row.get("document");
            let snap: SessionSnapshot = serde_json::from_value(doc)?;
            let batch = project_session_snapshot(tenant, &snap, observed_at_ms)?;
            combined.objects.extend(batch.objects);
            combined.links.extend(batch.links);
        }

        self.apply_batch(tenant, &combined).await
    }

    fn decode_object_row(row: &sqlx_postgres::PgRow) -> Result<ObjectEnvelope> {
        let rid_str: String = row.get("rid");
        let object_type_str: String = row.get("object_type");
        let plane_str: String = row.get("plane");
        let tenant: String = row.get("tenant");
        let interfaces_raw: Vec<String> = row.get("interfaces");
        let markings_raw: Vec<String> = row.get("markings");
        let content_sha256: Option<String> = row.get("content_sha256");
        let revision: i64 = row.get("revision");
        let observed_at_ms: i64 = row.get("observed_at_ms");
        let properties: Value = row.get("properties");

        let mut interfaces = BTreeSet::new();
        for item in interfaces_raw {
            interfaces.insert(InterfaceKind::parse(&item)?);
        }
        let mut markings = BTreeSet::new();
        for item in markings_raw {
            markings.insert(MandatoryMarking::parse(&item)?);
        }
        let env = ObjectEnvelope {
            schema: SCHEMA_VERSION,
            rid: Rid::parse(&rid_str)?,
            object_type: ObjectType::parse(&object_type_str)?,
            plane: Plane::parse(&plane_str)?,
            tenant,
            interfaces,
            markings: MarkingSet(markings),
            content_sha256,
            revision,
            observed_at_ms,
            properties,
        };
        env.validate()?;
        Ok(env)
    }

    fn decode_link_row(row: &sqlx_postgres::PgRow) -> Result<LinkRecord> {
        let from_str: String = row.get("from_rid");
        let link_type_str: String = row.get("link_type");
        let to_str: String = row.get("to_rid");
        let tenant: String = row.get("tenant");
        let markings_raw: Vec<String> = row.get("markings");
        let created_at_ms: i64 = row.get("created_at_ms");

        let mut markings = BTreeSet::new();
        for item in markings_raw {
            markings.insert(MandatoryMarking::parse(&item)?);
        }
        let link = LinkRecord {
            schema: SCHEMA_VERSION,
            from_rid: Rid::parse(&from_str)?,
            link_type: LinkType::parse(&link_type_str)?,
            to_rid: Rid::parse(&to_str)?,
            tenant,
            markings: MarkingSet(markings),
            created_at_ms,
        };
        link.validate()?;
        Ok(link)
    }

    /// SQL-enforced Mandatory Marking read (`markings <@ $cleared`).
    pub async fn get_object(
        &self,
        clearance: &PrincipalClearance,
        rid: &Rid,
    ) -> Result<Option<ObjectEnvelope>> {
        clearance.validate()?;
        let cleared = clearance.cleared_markings.as_pg_array();
        let row = query(
            "SELECT rid, object_type, plane, tenant, interfaces, markings, content_sha256, revision, observed_at_ms, properties
             FROM ontology.objects
             WHERE tenant = $1 AND rid = $2 AND markings <@ $3::text[]",
        )
        .bind(&clearance.tenant)
        .bind(rid.as_str())
        .bind(&cleared)
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref().map(Self::decode_object_row).transpose()
    }

    pub async fn search_objects(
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
        let cleared = clearance.cleared_markings.as_pg_array();
        let plane = filter.plane.map(|p| p.as_str().to_string());
        let object_type = filter.object_type.map(|t| t.as_str().to_string());
        let interface = filter.interface.map(|i| i.as_str().to_string());

        let rows = query(
            "SELECT rid, object_type, plane, tenant, interfaces, markings, content_sha256, revision, observed_at_ms, properties
             FROM ontology.objects
             WHERE tenant = $1
               AND markings <@ $2::text[]
               AND ($3::text IS NULL OR plane = $3)
               AND ($4::text IS NULL OR object_type = $4)
               AND ($5::text IS NULL OR $5 = ANY(interfaces))
             ORDER BY rid ASC
             LIMIT $6",
        )
        .bind(&clearance.tenant)
        .bind(&cleared)
        .bind(&plane)
        .bind(&object_type)
        .bind(&interface)
        .bind(limit as i64)
        .fetch_all(&self.pool)
        .await?;

        rows.iter().map(Self::decode_object_row).collect()
    }

    /// Bounded bidirectional/directed lineage trace with SQL-layer pagination cap
    /// (`LIMIT` tied to `bounds.max_nodes`) and pre-fetch budget checks so small
    /// `max_nodes` queries never load unbounded adjacency lists or perform
    /// extra `get_object` round-trips.
    pub async fn trace_full_lineage(
        &self,
        clearance: &PrincipalClearance,
        root: &Rid,
        direction: TraversalDirection,
        bounds: TraversalBounds,
    ) -> Result<LineageGraph> {
        clearance.validate()?;
        bounds.validate()?;
        let Some(root_obj) = self.get_object(clearance, root).await? else {
            return Ok(LineageGraph {
                root: root.clone(),
                objects: Vec::new(),
                links: Vec::new(),
                truncated: false,
            });
        };

        let cleared = clearance.cleared_markings.as_pg_array();
        let mut visited: BTreeMap<Rid, ObjectEnvelope> = BTreeMap::new();
        let mut links: BTreeMap<(Rid, LinkType, Rid), LinkRecord> = BTreeMap::new();
        let mut queue: VecDeque<(Rid, u8)> = VecDeque::new();
        let mut truncated = false;

        visited.insert(root_obj.rid.clone(), root_obj);
        queue.push_back((root.clone(), 0));

        // Fetch at most (max_nodes + 1) edges per hop so memory and DB round-trips
        // stay strictly bounded by traversal budget.
        let edge_fetch_limit = (bounds.max_nodes + 1) as i64;

        while let Some((current, depth)) = queue.pop_front() {
            if depth >= bounds.max_depth {
                continue;
            }
            let sql = match direction {
                TraversalDirection::Outbound => {
                    "SELECT from_rid, link_type, to_rid, tenant, markings, created_at_ms
                     FROM ontology.links
                     WHERE tenant = $1 AND from_rid = $2 AND markings <@ $3::text[]
                     ORDER BY from_rid ASC, link_type ASC, to_rid ASC
                     LIMIT $4"
                }
                TraversalDirection::Inbound => {
                    "SELECT from_rid, link_type, to_rid, tenant, markings, created_at_ms
                     FROM ontology.links
                     WHERE tenant = $1 AND to_rid = $2 AND markings <@ $3::text[]
                     ORDER BY from_rid ASC, link_type ASC, to_rid ASC
                     LIMIT $4"
                }
                TraversalDirection::Both => {
                    "SELECT from_rid, link_type, to_rid, tenant, markings, created_at_ms
                     FROM ontology.links
                     WHERE tenant = $1 AND (from_rid = $2 OR to_rid = $2) AND markings <@ $3::text[]
                     ORDER BY from_rid ASC, link_type ASC, to_rid ASC
                     LIMIT $4"
                }
            };
            let link_rows = query(sql)
                .bind(&clearance.tenant)
                .bind(current.as_str())
                .bind(&cleared)
                .bind(edge_fetch_limit)
                .fetch_all(&self.pool)
                .await?;

            if link_rows.len() > bounds.max_nodes {
                truncated = true;
            }

            for row in link_rows.iter().take(bounds.max_nodes) {
                let link = Self::decode_link_row(row)?;
                let next_rid = if link.from_rid == current {
                    link.to_rid.clone()
                } else {
                    link.from_rid.clone()
                };
                if !visited.contains_key(&next_rid) {
                    // Check node budget BEFORE issuing any additional database query.
                    if visited.len() >= bounds.max_nodes {
                        truncated = true;
                        continue;
                    }
                    let Some(next_obj) = self.get_object(clearance, &next_rid).await? else {
                        continue;
                    };
                    visited.insert(next_rid.clone(), next_obj);
                    queue.push_back((next_rid, depth + 1));
                }
                links.insert(
                    (link.from_rid.clone(), link.link_type, link.to_rid.clone()),
                    link,
                );
            }
        }

        Ok(LineageGraph {
            root: root.clone(),
            objects: visited.into_values().collect(),
            links: links.into_values().collect(),
            truncated,
        })
    }

    pub async fn record_experience(
        &self,
        clearance: &PrincipalClearance,
        record: &ExperienceRecord,
        observed_at_ms: i64,
    ) -> Result<Rid> {
        clearance.validate()?;
        record.validate()?;
        ensure!(
            clearance.can_apply_action(ActionType::DistillExperienceRecord, &record.markings),
            "principal {} is not authorized to distill ACO experience records",
            clearance.principal_id
        );
        let source = self
            .get_object(clearance, &record.source_evaluation_rid)
            .await?
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "source evaluation missing or unauthorized: {}",
                    record.source_evaluation_rid
                )
            })?;
        ensure!(
            source.markings == MarkingSet::single(MandatoryMarking::DataDev),
            "ACO experience records require strictly M:DATA_DEV source evaluations"
        );

        let batch = project_experience_record(&clearance.tenant, record, observed_at_ms)?;
        let exp_rid = batch.objects[0].rid.clone();
        let markings = record.markings.as_pg_array();
        let doc = serde_json::to_value(record)?;

        let mut tx = self.pool.begin().await?;
        for obj in &batch.objects {
            Self::upsert_object_tx(&mut tx, obj).await?;
        }
        for link in &batch.links {
            Self::upsert_link_tx(&mut tx, link).await?;
        }
        query(
            "INSERT INTO ontology.experience_records (tenant, experience_rid, market_family, failure_signature, source_evaluation_rid, dataset_sha256, protocol_sha256, markings, document)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
             ON CONFLICT (tenant, experience_rid) DO NOTHING",
        )
        .bind(&clearance.tenant)
        .bind(exp_rid.as_str())
        .bind(&record.market_family)
        .bind(&record.failure_signature)
        .bind(record.source_evaluation_rid.as_str())
        .bind(&record.dataset_sha256)
        .bind(&record.protocol_sha256)
        .bind(&markings)
        .bind(&doc)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(exp_rid)
    }

    pub async fn query_experience_bank(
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
        let cleared = clearance.cleared_markings.as_pg_array();
        let rows = query(
            "SELECT document
             FROM ontology.experience_records
             WHERE tenant = $1
               AND markings <@ $2::text[]
               AND ($3::text IS NULL OR market_family = $3)
               AND ($4::text IS NULL OR failure_signature = $4)
             ORDER BY experience_rid ASC
             LIMIT $5",
        )
        .bind(&clearance.tenant)
        .bind(&cleared)
        .bind(market_family)
        .bind(failure_signature)
        .bind(limit as i64)
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let doc: Value = row.get("document");
            let rec: ExperienceRecord = serde_json::from_value(doc)?;
            rec.validate()?;
            out.push(rec);
        }
        Ok(out)
    }

    pub async fn summarize_runtime_twin(
        &self,
        clearance: &PrincipalClearance,
        runtime_instance_rid: &Rid,
    ) -> Result<Option<Value>> {
        ensure!(
            runtime_instance_rid.object_type() == ObjectType::RuntimeInstance,
            "summarize_runtime_twin requires a runtime_instance RID"
        );
        let Some(instance) = self.get_object(clearance, runtime_instance_rid).await? else {
            return Ok(None);
        };
        let ts_row = query(
            "SELECT table_name, series_key, metric_names
             FROM ontology.time_series_bindings
             WHERE tenant = $1 AND rid = $2",
        )
        .bind(&clearance.tenant)
        .bind(runtime_instance_rid.as_str())
        .fetch_optional(&self.pool)
        .await?;
        let time_series = ts_row
            .map(|row| TimeSeriesBinding {
                rid: runtime_instance_rid.clone(),
                table_name: row.get("table_name"),
                series_key: row.get("series_key"),
                metric_names: row.get("metric_names"),
            })
            .transpose_validate()?;
        Ok(Some(json!({
            "instance": instance,
            "time_series": time_series,
        })))
    }

    pub async fn list_pending_proposals(
        &self,
        clearance: &PrincipalClearance,
    ) -> Result<Vec<PendingProposal>> {
        clearance.validate()?;
        let cleared = clearance.cleared_markings.as_pg_array();
        let rows = query(
            "SELECT proposal_id, action_type, proposer_principal_id, idempotency_key, target_rids, markings, status, proposal_sha256, created_at_ms, payload
             FROM ontology.pending_proposals
             WHERE tenant = $1 AND status = 'pending' AND markings <@ $2::text[]
             ORDER BY created_at_ms DESC, proposal_id ASC
             LIMIT 256",
        )
        .bind(&clearance.tenant)
        .bind(&cleared)
        .fetch_all(&self.pool)
        .await?;

        let mut out = Vec::new();
        for row in rows {
            let action_type_str: String = row.get("action_type");
            let action_type = ActionType::parse(&action_type_str)?;
            let markings_raw: Vec<String> = row.get("markings");
            let mut markings_set = BTreeSet::new();
            for item in markings_raw {
                markings_set.insert(MandatoryMarking::parse(&item)?);
            }
            let markings = MarkingSet(markings_set);
            if !clearance.can_read(&markings) {
                continue;
            }
            let target_raw: Vec<String> = row.get("target_rids");
            let mut target_rids = Vec::with_capacity(target_raw.len());
            let mut visible = true;
            for raw in target_raw {
                let rid = Rid::parse(&raw)?;
                if self.get_object(clearance, &rid).await?.is_none() {
                    visible = false;
                    break;
                }
                target_rids.push(rid);
            }
            if !visible {
                continue;
            }
            out.push(PendingProposal {
                schema: SCHEMA_VERSION,
                tenant: clearance.tenant.clone(),
                proposal_id: row.get("proposal_id"),
                action_type,
                proposer_principal_id: row.get("proposer_principal_id"),
                idempotency_key: row.get("idempotency_key"),
                target_rids,
                markings,
                status: ProposalStatus::Pending,
                proposal_sha256: row.get("proposal_sha256"),
                created_at_ms: row.get("created_at_ms"),
                payload: row.get("payload"),
            });
        }
        Ok(out)
    }

    async fn get_object_tx(
        tx: &mut Transaction<'_, Postgres>,
        clearance: &PrincipalClearance,
        rid: &Rid,
    ) -> Result<Option<ObjectEnvelope>> {
        clearance.validate()?;
        let cleared = clearance.cleared_markings.as_pg_array();
        let row = query(
            "SELECT rid, object_type, plane, tenant, interfaces, markings, content_sha256, revision, observed_at_ms, properties
             FROM ontology.objects
             WHERE tenant = $1 AND rid = $2 AND markings <@ $3::text[]",
        )
        .bind(&clearance.tenant)
        .bind(rid.as_str())
        .bind(&cleared)
        .fetch_optional(&mut **tx)
        .await?;
        row.as_ref().map(Self::decode_object_row).transpose()
    }

    async fn fetch_existing_audit(
        &self,
        tenant: &str,
        action_type: ActionType,
        idempotency_key: &str,
    ) -> Result<Option<ActionAuditRecord>> {
        let row = query(
            "SELECT action_id, principal_id, principal_role, params_sha256, status, markings, target_rids, affected_rids, receipt_sha256, created_at_ms, payload
             FROM ontology.action_audits
             WHERE tenant = $1 AND action_type = $2 AND idempotency_key = $3",
        )
        .bind(tenant)
        .bind(action_type.as_str())
        .bind(idempotency_key)
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let role_str: String = row.get("principal_role");
        let principal_role: PrincipalRole = serde_json::from_value(Value::String(role_str))?;
        let status_str: String = row.get("status");
        let status: ActionStatus = serde_json::from_value(Value::String(status_str))?;
        let markings_raw: Vec<String> = row.get("markings");
        let mut markings = BTreeSet::new();
        for item in markings_raw {
            markings.insert(MandatoryMarking::parse(&item)?);
        }
        let target_raw: Vec<String> = row.get("target_rids");
        let affected_raw: Vec<String> = row.get("affected_rids");
        let mut target_rids = Vec::with_capacity(target_raw.len());
        for raw in target_raw {
            target_rids.push(Rid::parse(&raw)?);
        }
        let mut affected_rids = Vec::with_capacity(affected_raw.len());
        for raw in affected_raw {
            affected_rids.push(Rid::parse(&raw)?);
        }
        Ok(Some(ActionAuditRecord {
            schema: SCHEMA_VERSION,
            tenant: tenant.to_string(),
            action_id: row.get("action_id"),
            action_type,
            principal_id: row.get("principal_id"),
            principal_role,
            idempotency_key: idempotency_key.to_string(),
            params_sha256: row.get("params_sha256"),
            status,
            markings: MarkingSet(markings),
            target_rids,
            affected_rids,
            receipt_sha256: row.get("receipt_sha256"),
            created_at_ms: row.get("created_at_ms"),
            payload: row.get("payload"),
        }))
    }

    fn verify_replay_match(
        clearance: &PrincipalClearance,
        existing: &ActionAuditRecord,
        params_sha256: &str,
    ) -> Result<()> {
        ensure!(
            existing.params_sha256 == params_sha256
                && existing.principal_id == clearance.principal_id
                && clearance.can_read(&existing.markings),
            "idempotency key conflict or unauthorized replay for action {}",
            existing.action_type.as_str()
        );
        Ok(())
    }

    async fn mark_audit_applied(&self, tenant: &str, action_id: &str) -> Result<()> {
        query(
            "UPDATE ontology.action_audits
             SET status = 'applied'
             WHERE tenant = $1 AND action_id = $2 AND status = 'reserved'",
        )
        .bind(tenant)
        .bind(action_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn mark_audit_applied_with_receipt(
        &self,
        tenant: &str,
        action_id: &str,
        receipt_sha256: &str,
    ) -> Result<bool> {
        ensure!(
            crate::valid_digest(receipt_sha256),
            "runtime pause bridge returned invalid receipt digest"
        );
        let res = query(
            "UPDATE ontology.action_audits
             SET status = 'applied', receipt_sha256 = $3
             WHERE tenant = $1 AND action_id = $2 AND status = 'reserved'",
        )
        .bind(tenant)
        .bind(action_id)
        .bind(receipt_sha256)
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected() == 1)
    }

    async fn check_action_preconditions(
        &self,
        clearance: &PrincipalClearance,
        request: &ActionRequest,
    ) -> Result<MarkingSet> {
        clearance.validate()?;
        request.validate()?;
        let action_type = request.params.action_type();
        let target_rids = request.params.target_rids();

        if let Some(existing) = self
            .fetch_existing_audit(&clearance.tenant, action_type, &request.idempotency_key)
            .await?
        {
            let params_sha = request.params_sha256()?;
            Self::verify_replay_match(clearance, &existing, &params_sha)?;
            // Verify caller still holds authorization and read clearance on all targets,
            // skipping expected_revisions so legitimate retries after a state transition succeed.
            let mut combined_markings = MarkingSet::default();
            for rid in &target_rids {
                let Some(obj) = self.get_object(clearance, rid).await? else {
                    bail!("target object missing or unauthorized");
                };
                combined_markings = combined_markings.union(&obj.markings);
            }
            if combined_markings.is_empty() {
                combined_markings = MarkingSet::from_iter_markings(
                    action_type.descriptor().required_markings.iter().copied(),
                );
            }
            ensure!(
                clearance.can_apply_action(action_type, &combined_markings),
                "principal {} is not authorized to replay action {}",
                clearance.principal_id,
                action_type.as_str()
            );
            if matches!(request.params, ActionParams::RequestRuntimeResume { .. }) {
                bail!(
                    "request_runtime_resume is permanently disabled over in-band RPC; issue a signed DeploymentEnvelope and restart"
                );
            }
            if existing.status == ActionStatus::Reserved
                && matches!(request.params, ActionParams::RequestRuntimePause { .. })
            {
                ensure!(
                    self.runtime_bridge.is_some(),
                    "runtime control bridge is not configured for request_runtime_pause"
                );
            }
            return Ok(combined_markings);
        }

        let mut combined_markings = MarkingSet::default();
        for rid in &target_rids {
            let Some(obj) = self.get_object(clearance, rid).await? else {
                bail!("target object missing or unauthorized");
            };
            combined_markings = combined_markings.union(&obj.markings);
        }

        for (rid, expected_rev) in &request.expected_revisions {
            let Some(obj) = self.get_object(clearance, rid).await? else {
                bail!("fenced object missing or unauthorized");
            };
            ensure!(
                obj.revision == *expected_rev,
                "optimistic revision mismatch for {}: expected {}, actual {}",
                rid,
                expected_rev,
                obj.revision
            );
            combined_markings = combined_markings.union(&obj.markings);
        }

        if combined_markings.is_empty() {
            combined_markings = MarkingSet::from_iter_markings(
                action_type.descriptor().required_markings.iter().copied(),
            );
        }

        ensure!(
            clearance.can_apply_action(action_type, &combined_markings),
            "principal {} is not authorized to apply action {}",
            clearance.principal_id,
            action_type.as_str()
        );

        match &request.params {
            ActionParams::DistillExperienceRecord { record } => {
                let Some(eval_obj) = self
                    .get_object(clearance, &record.source_evaluation_rid)
                    .await?
                else {
                    bail!("target object missing or unauthorized");
                };
                ensure!(
                    eval_obj.markings == MarkingSet::single(MandatoryMarking::DataDev)
                        && combined_markings == MarkingSet::single(MandatoryMarking::DataDev),
                    "ACO distillation requires strictly M:DATA_DEV evaluation and effective markings"
                );
            }
            ActionParams::ProposeCampaignFreeze { data_view_rid, .. } => {
                let Some(view_obj) = self.get_object(clearance, data_view_rid).await? else {
                    bail!("target object missing or unauthorized");
                };
                ensure!(
                    view_obj.markings == MarkingSet::single(MandatoryMarking::DataDev),
                    "campaign freeze proposal requires M:DATA_DEV view"
                );
            }
            ActionParams::RequestRuntimePause { .. } => {
                ensure!(
                    self.runtime_bridge.is_some(),
                    "runtime control bridge is not configured for request_runtime_pause"
                );
            }
            ActionParams::RequestRuntimeResume { .. } => {
                // `hft_control.proto` permanently omits `ResumeTrading`; runtime resume
                // requires a newly signed DeploymentEnvelope and governed process restart.
                bail!(
                    "request_runtime_resume is permanently disabled over in-band RPC; issue a signed DeploymentEnvelope and restart"
                );
            }
            _ => {}
        }

        Ok(combined_markings)
    }

    pub async fn validate_action(
        &self,
        clearance: &PrincipalClearance,
        request: &ActionRequest,
    ) -> ActionValidationVerdict {
        let action_type = request.params.action_type();
        let mode = request.params.execution_mode();
        let target_rids = request.params.target_rids();
        match self.check_action_preconditions(clearance, request).await {
            Ok(_) => ActionValidationVerdict {
                valid: true,
                action_type,
                mode,
                target_rids,
                rejection_reason: None,
            },
            Err(err) => ActionValidationVerdict {
                valid: false,
                action_type,
                mode,
                target_rids,
                rejection_reason: Some(err.to_string()),
            },
        }
    }

    async fn insert_audit_tx(
        tx: &mut Transaction<'_, Postgres>,
        audit: &ActionAuditRecord,
    ) -> Result<bool> {
        let markings = audit.markings.as_pg_array();
        let target_strs: Vec<String> = audit
            .target_rids
            .iter()
            .map(|r| r.as_str().to_string())
            .collect();
        let affected_strs: Vec<String> = audit
            .affected_rids
            .iter()
            .map(|r| r.as_str().to_string())
            .collect();
        let res = query(
            "INSERT INTO ontology.action_audits (tenant, action_id, action_type, principal_id, principal_role, idempotency_key, params_sha256, status, markings, target_rids, affected_rids, receipt_sha256, created_at_ms, payload)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)
             ON CONFLICT (tenant, action_type, idempotency_key) DO NOTHING",
        )
        .bind(&audit.tenant)
        .bind(&audit.action_id)
        .bind(audit.action_type.as_str())
        .bind(&audit.principal_id)
        .bind(audit.principal_role.as_str())
        .bind(&audit.idempotency_key)
        .bind(&audit.params_sha256)
        .bind(audit.status.as_str())
        .bind(&markings)
        .bind(&target_strs)
        .bind(&affected_strs)
        .bind(&audit.receipt_sha256)
        .bind(audit.created_at_ms)
        .bind(&audit.payload)
        .execute(&mut **tx)
        .await?;
        Ok(res.rows_affected() == 1)
    }

    async fn lock_expected_revisions_tx(
        tx: &mut Transaction<'_, Postgres>,
        clearance: &PrincipalClearance,
        expected_revisions: &BTreeMap<Rid, i64>,
    ) -> Result<()> {
        let cleared = clearance.cleared_markings.as_pg_array();
        for (rid, expected_rev) in expected_revisions {
            let row = query(
                "SELECT revision FROM ontology.objects
                 WHERE tenant = $1 AND rid = $2 AND markings <@ $3::text[]
                 FOR UPDATE",
            )
            .bind(&clearance.tenant)
            .bind(rid.as_str())
            .bind(&cleared)
            .fetch_optional(&mut **tx)
            .await?;
            let Some(row) = row else {
                bail!("fenced object missing or unauthorized");
            };
            let current_rev: i64 = row.get("revision");
            ensure!(
                current_rev == *expected_rev,
                "optimistic revision mismatch for {}: expected {}, actual {}",
                rid,
                expected_rev,
                current_rev
            );
        }
        Ok(())
    }

    /// Executes an Ontology Action against PostgreSQL, delegating compute submission
    /// and cancellation to the canonical `Ledger` so native PG admission and fencing
    /// are never bypassed. External `Ledger` side effects reserve their idempotency key
    /// atomically BEFORE invoking `Ledger::submit` / `Ledger::cancel`, and pure-ontology
    /// writes reuse a single transaction connection to prevent single-connection deadlocks.
    pub async fn apply_action(
        &self,
        research_ledger: &Ledger,
        clearance: &PrincipalClearance,
        request: &ActionRequest,
        now_ms: i64,
    ) -> Result<ActionAuditRecord> {
        ensure!(now_ms >= 0, "invalid negative timestamp");
        let effective_markings = self.check_action_preconditions(clearance, request).await?;

        let action_type = request.params.action_type();
        let params_sha256 = request.params_sha256()?;
        let existing_audit = self
            .fetch_existing_audit(&clearance.tenant, action_type, &request.idempotency_key)
            .await?;
        if let Some(existing) = &existing_audit {
            // Re-verify principal, params, AND effective markings on every lookup so an
            // interleaved write by another principal can never leak across clearances.
            Self::verify_replay_match(clearance, existing, &params_sha256)?;
            if existing.status != ActionStatus::Reserved {
                return Ok(existing.clone());
            }
        }

        let action_id = request.action_id(&clearance.tenant, &clearance.principal_id)?;
        let target_rids = request.params.target_rids();
        let audit_markings = effective_markings.union(&MarkingSet::from_iter_markings(
            action_type.descriptor().required_markings.iter().copied(),
        ));

        // External Ledger path: 2-phase recoverable state machine (`reserved` -> `applied`).
        // Atomically reserve the idempotency key with status='reserved' before external side
        // effects; only promote to 'applied' after `Ledger::submit` / `Ledger::cancel` succeeds.
        // Retrying a crashed/errored 'reserved' row recovers execution instead of returning fake success.
        match &request.params {
            ActionParams::SubmitResearchRun {
                request_sha256,
                run_rid,
                data_view_rid,
            } => {
                let spec = research_ledger
                    .approved_request(&clearance.tenant, request_sha256)
                    .await?;
                ensure!(
                    spec.run_manifest_sha256 == run_rid.identity()
                        && spec.view_manifest_sha256 == data_view_rid.identity(),
                    "approved request does not match declared run_rid/data_view_rid"
                );
                let mut audit = match existing_audit {
                    Some(reserved) => reserved,
                    None => {
                        let reserved = ActionAuditRecord {
                            schema: SCHEMA_VERSION,
                            tenant: clearance.tenant.clone(),
                            action_id,
                            action_type,
                            principal_id: clearance.principal_id.clone(),
                            principal_role: clearance.role,
                            idempotency_key: request.idempotency_key.clone(),
                            params_sha256: params_sha256.clone(),
                            status: ActionStatus::Reserved,
                            markings: audit_markings,
                            target_rids,
                            affected_rids: vec![Rid::new(ObjectType::ComputeTask, request_sha256)?],
                            receipt_sha256: Some(request_sha256.clone()),
                            created_at_ms: now_ms,
                            payload: serde_json::to_value(&request.params)?,
                        };
                        let mut tx = self.pool.begin().await?;
                        Self::lock_expected_revisions_tx(
                            &mut tx,
                            clearance,
                            &request.expected_revisions,
                        )
                        .await?;
                        let claimed = Self::insert_audit_tx(&mut tx, &reserved).await?;
                        if !claimed {
                            tx.rollback().await?;
                            let existing = self
                                .fetch_existing_audit(
                                    &clearance.tenant,
                                    action_type,
                                    &request.idempotency_key,
                                )
                                .await?
                                .ok_or_else(|| {
                                    anyhow::anyhow!("concurrent audit conflict disappeared")
                                })?;
                            Self::verify_replay_match(clearance, &existing, &params_sha256)?;
                            if existing.status != ActionStatus::Reserved {
                                return Ok(existing);
                            }
                            existing
                        } else {
                            tx.commit().await?;
                            reserved
                        }
                    }
                };
                let task_id = research_ledger
                    .submit(&clearance.tenant, &request.idempotency_key, spec)
                    .await?;
                ensure!(
                    task_id == *request_sha256,
                    "submitted task_id diverged from request_sha256"
                );
                self.mark_audit_applied(&clearance.tenant, &audit.action_id)
                    .await?;
                audit.status = ActionStatus::Applied;
                return Ok(audit);
            }
            ActionParams::CancelComputeTask { task_rid, .. } => {
                let mut audit = match existing_audit {
                    Some(reserved) => reserved,
                    None => {
                        let reserved = ActionAuditRecord {
                            schema: SCHEMA_VERSION,
                            tenant: clearance.tenant.clone(),
                            action_id,
                            action_type,
                            principal_id: clearance.principal_id.clone(),
                            principal_role: clearance.role,
                            idempotency_key: request.idempotency_key.clone(),
                            params_sha256: params_sha256.clone(),
                            status: ActionStatus::Reserved,
                            markings: audit_markings,
                            target_rids,
                            affected_rids: vec![task_rid.clone()],
                            receipt_sha256: None,
                            created_at_ms: now_ms,
                            payload: serde_json::to_value(&request.params)?,
                        };
                        let mut tx = self.pool.begin().await?;
                        Self::lock_expected_revisions_tx(
                            &mut tx,
                            clearance,
                            &request.expected_revisions,
                        )
                        .await?;
                        let claimed = Self::insert_audit_tx(&mut tx, &reserved).await?;
                        if !claimed {
                            tx.rollback().await?;
                            let existing = self
                                .fetch_existing_audit(
                                    &clearance.tenant,
                                    action_type,
                                    &request.idempotency_key,
                                )
                                .await?
                                .ok_or_else(|| {
                                    anyhow::anyhow!("concurrent audit conflict disappeared")
                                })?;
                            Self::verify_replay_match(clearance, &existing, &params_sha256)?;
                            if existing.status != ActionStatus::Reserved {
                                return Ok(existing);
                            }
                            existing
                        } else {
                            tx.commit().await?;
                            reserved
                        }
                    }
                };
                research_ledger.cancel(task_rid.identity()).await?;
                self.mark_audit_applied(&clearance.tenant, &audit.action_id)
                    .await?;
                audit.status = ActionStatus::Applied;
                return Ok(audit);
            }
            ActionParams::RequestRuntimePause {
                runtime_instance_rid,
                reason,
            } => {
                let bridge = self.runtime_bridge.as_ref().ok_or_else(|| {
                    anyhow::anyhow!(
                        "runtime control bridge is not configured for request_runtime_pause"
                    )
                })?;
                let mut audit = match existing_audit {
                    Some(reserved) => reserved,
                    None => {
                        let reserved = ActionAuditRecord {
                            schema: SCHEMA_VERSION,
                            tenant: clearance.tenant.clone(),
                            action_id,
                            action_type,
                            principal_id: clearance.principal_id.clone(),
                            principal_role: clearance.role,
                            idempotency_key: request.idempotency_key.clone(),
                            params_sha256: params_sha256.clone(),
                            status: ActionStatus::Reserved,
                            markings: audit_markings,
                            target_rids,
                            affected_rids: vec![runtime_instance_rid.clone()],
                            receipt_sha256: None,
                            created_at_ms: now_ms,
                            payload: serde_json::to_value(&request.params)?,
                        };
                        let mut tx = self.pool.begin().await?;
                        Self::lock_expected_revisions_tx(
                            &mut tx,
                            clearance,
                            &request.expected_revisions,
                        )
                        .await?;
                        let claimed = Self::insert_audit_tx(&mut tx, &reserved).await?;
                        if !claimed {
                            tx.rollback().await?;
                            let existing = self
                                .fetch_existing_audit(
                                    &clearance.tenant,
                                    action_type,
                                    &request.idempotency_key,
                                )
                                .await?
                                .ok_or_else(|| {
                                    anyhow::anyhow!("concurrent audit conflict disappeared")
                                })?;
                            Self::verify_replay_match(clearance, &existing, &params_sha256)?;
                            if existing.status != ActionStatus::Reserved {
                                return Ok(existing);
                            }
                            existing
                        } else {
                            tx.commit().await?;
                            reserved
                        }
                    }
                };
                let pause_receipt = bridge
                    .pause_runtime(runtime_instance_rid, reason, &request.idempotency_key)
                    .await?;
                let updated = self
                    .mark_audit_applied_with_receipt(
                        &clearance.tenant,
                        &audit.action_id,
                        &pause_receipt,
                    )
                    .await?;
                if !updated {
                    let persisted = self
                        .fetch_existing_audit(
                            &clearance.tenant,
                            action_type,
                            &request.idempotency_key,
                        )
                        .await?
                        .ok_or_else(|| anyhow::anyhow!("concurrent pause audit disappeared"))?;
                    Self::verify_replay_match(clearance, &persisted, &params_sha256)?;
                    return Ok(persisted);
                }
                audit.status = ActionStatus::Applied;
                audit.receipt_sha256 = Some(pause_receipt);
                return Ok(audit);
            }
            _ => {}
        }

        // Pure-ontology atomic transaction path (single connection; no nested pool acquisition).
        let mut affected_rids = Vec::new();
        let mut receipt_sha256 = None;
        let status;
        let mut tx = self.pool.begin().await?;
        Self::lock_expected_revisions_tx(&mut tx, clearance, &request.expected_revisions).await?;

        match &request.params {
            ActionParams::DistillExperienceRecord { record } => {
                ensure!(
                    audit_markings == MarkingSet::single(MandatoryMarking::DataDev),
                    "ACO distillation requires effective markings to be strictly M:DATA_DEV"
                );
                let batch = project_experience_record(&clearance.tenant, record, now_ms)?;
                let exp_rid = batch.objects[0].rid.clone();
                let markings = record.markings.as_pg_array();
                let doc = serde_json::to_value(record)?;
                for obj in &batch.objects {
                    Self::upsert_object_tx(&mut tx, obj).await?;
                }
                for link in &batch.links {
                    Self::upsert_link_tx(&mut tx, link).await?;
                }
                query(
                    "INSERT INTO ontology.experience_records (tenant, experience_rid, market_family, failure_signature, source_evaluation_rid, dataset_sha256, protocol_sha256, markings, document)
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
                     ON CONFLICT (tenant, experience_rid) DO NOTHING",
                )
                .bind(&clearance.tenant)
                .bind(exp_rid.as_str())
                .bind(&record.market_family)
                .bind(&record.failure_signature)
                .bind(record.source_evaluation_rid.as_str())
                .bind(&record.dataset_sha256)
                .bind(&record.protocol_sha256)
                .bind(&markings)
                .bind(&doc)
                .execute(&mut *tx)
                .await?;
                receipt_sha256 = Some(exp_rid.identity().to_string());
                affected_rids.push(exp_rid);
                status = ActionStatus::Settled;
            }
            ActionParams::RecordRuntimeTwinSnapshot { snapshot } => {
                let mut batch = project_runtime_twin_instance(&clearance.tenant, snapshot)?;
                for obj in &mut batch.objects {
                    obj.markings = obj.markings.union(&audit_markings);
                    affected_rids.push(obj.rid.clone());
                    Self::upsert_object_tx(&mut tx, obj).await?;
                }
                for link in &mut batch.links {
                    link.markings = link.markings.union(&audit_markings);
                    Self::upsert_link_tx(&mut tx, link).await?;
                }
                for ts in &batch.time_series {
                    Self::upsert_ts_tx(&mut tx, &clearance.tenant, ts).await?;
                }
                status = ActionStatus::Settled;
            }
            ActionParams::RecordGateVerdict {
                release_unit_rid,
                gate_verdict_sha256,
                passed,
                summary,
            } => {
                let gate_rid = Rid::new(ObjectType::GateVerdict, gate_verdict_sha256)?;
                let ops_marking = MarkingSet::single(MandatoryMarking::OpsRelease);
                // Reuse the open transaction connection to avoid single-connection pool deadlock.
                let rel_obj = Self::get_object_tx(&mut tx, clearance, release_unit_rid)
                    .await?
                    .ok_or_else(|| anyhow::anyhow!("target object missing or unauthorized"))?;
                let gate_markings = audit_markings.union(&rel_obj.markings).union(&ops_marking);
                let gate_obj = ObjectEnvelope {
                    schema: SCHEMA_VERSION,
                    rid: gate_rid.clone(),
                    object_type: ObjectType::GateVerdict,
                    plane: Plane::Operations,
                    tenant: clearance.tenant.clone(),
                    interfaces: BTreeSet::from([InterfaceKind::ContentAddressedArtifact]),
                    markings: gate_markings.clone(),
                    content_sha256: Some(gate_verdict_sha256.clone()),
                    revision: 0,
                    observed_at_ms: now_ms,
                    properties: json!({
                        "release_unit_rid": release_unit_rid.as_str(),
                        "gate_verdict_sha256": gate_verdict_sha256,
                        "passed": passed,
                        "summary": summary,
                    }),
                };
                let link = LinkRecord {
                    schema: SCHEMA_VERSION,
                    from_rid: release_unit_rid.clone(),
                    link_type: LinkType::CheckedBy,
                    to_rid: gate_rid.clone(),
                    tenant: clearance.tenant.clone(),
                    markings: gate_markings,
                    created_at_ms: now_ms,
                };
                Self::upsert_object_tx(&mut tx, &gate_obj).await?;
                Self::upsert_link_tx(&mut tx, &link).await?;
                receipt_sha256 = Some(gate_verdict_sha256.clone());
                affected_rids.push(gate_rid);
                status = ActionStatus::Settled;
            }
            ActionParams::ProposeCampaignFreeze { .. } | ActionParams::ProposePromotion { .. } => {
                let target_strs: Vec<String> =
                    target_rids.iter().map(|r| r.as_str().to_string()).collect();
                let prop_markings = audit_markings.as_pg_array();
                let payload = serde_json::to_value(&request.params)?;
                query(
                    "INSERT INTO ontology.pending_proposals (tenant, proposal_id, action_type, proposer_principal_id, idempotency_key, target_rids, markings, status, proposal_sha256, created_at_ms, payload)
                     VALUES ($1, $2, $3, $4, $5, $6, $7, 'pending', $8, $9, $10)
                     ON CONFLICT (tenant, action_type, idempotency_key) DO NOTHING",
                )
                .bind(&clearance.tenant)
                .bind(&action_id)
                .bind(action_type.as_str())
                .bind(&clearance.principal_id)
                .bind(&request.idempotency_key)
                .bind(&target_strs)
                .bind(&prop_markings)
                .bind(&params_sha256)
                .bind(now_ms)
                .bind(&payload)
                .execute(&mut *tx)
                .await?;
                receipt_sha256 = Some(params_sha256.clone());
                status = ActionStatus::PendingApproval;
            }
            ActionParams::RequestRuntimeResume { .. } => {
                bail!(
                    "request_runtime_resume is permanently disabled over in-band RPC; issue a signed DeploymentEnvelope and restart"
                );
            }
            ActionParams::SubmitResearchRun { .. }
            | ActionParams::CancelComputeTask { .. }
            | ActionParams::RequestRuntimePause { .. } => {
                unreachable!("handled in pre-reserved external dispatch path above");
            }
        }

        let audit = ActionAuditRecord {
            schema: SCHEMA_VERSION,
            tenant: clearance.tenant.clone(),
            action_id,
            action_type,
            principal_id: clearance.principal_id.clone(),
            principal_role: clearance.role,
            idempotency_key: request.idempotency_key.clone(),
            params_sha256: params_sha256.clone(),
            status,
            markings: audit_markings,
            target_rids,
            affected_rids,
            receipt_sha256,
            created_at_ms: now_ms,
            payload: serde_json::to_value(&request.params)?,
        };

        let inserted = Self::insert_audit_tx(&mut tx, &audit).await?;
        if inserted {
            tx.commit().await?;
            Ok(audit)
        } else {
            tx.rollback().await?;
            let existing = self
                .fetch_existing_audit(&clearance.tenant, action_type, &request.idempotency_key)
                .await?
                .ok_or_else(|| anyhow::anyhow!("concurrent audit conflict disappeared"))?;
            Self::verify_replay_match(clearance, &existing, &params_sha256)?;
            Ok(existing)
        }
    }
}

trait TransposeValidate {
    fn transpose_validate(self) -> Result<Option<TimeSeriesBinding>>;
}

impl TransposeValidate for Option<TimeSeriesBinding> {
    fn transpose_validate(self) -> Result<Option<TimeSeriesBinding>> {
        if let Some(ref ts) = self {
            ts.validate()?;
        }
        Ok(self)
    }
}
