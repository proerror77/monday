//! Phase 2 PostgreSQL Object Storage V2 projection adapter (`control` feature).
//! Reads existing `research.*` tables strictly read-only and projects them into
//! additive `ontology.*` tables with SQL-layer Mandatory Marking enforcement.
use crate::{
    build::BuildArtifact,
    ontology::{
        projection::{
            project_build_artifact, project_experience_record, project_experiment,
            project_published_view, project_run, project_session, project_session_snapshot,
            project_task, ObjectSearchFilter, ProjectedBatch, MAX_SEARCH_LIMIT,
        },
        schema::{
            ActionType, ExperienceRecord, InterfaceKind, LineageGraph, LinkRecord, LinkType,
            MandatoryMarking, MarkingSet, ObjectEnvelope, ObjectType, Plane, PrincipalClearance,
            Rid, TimeSeriesBinding, TraversalBounds, TraversalDirection, SCHEMA_VERSION,
        },
    },
    orchestrator::Task,
    research::{Experiment, Session, SessionSnapshot},
};
use anyhow::{ensure, Result};
use hft_cex_research_input::data::{PublishedView, Split};
use hft_research_worker_contracts::research::Run;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx_core::{query::query, row::Row, transaction::Transaction};
use sqlx_postgres::{PgPool, Postgres};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

pub const ONTOLOGY_PROJECTION_MIGRATION: &str = include_str!("../../sql/ontology_projection.sql");

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectionSummary {
    pub objects_upserted: usize,
    pub links_upserted: usize,
    pub time_series_upserted: usize,
}

#[derive(Clone)]
pub struct OntologyLedger {
    pool: PgPool,
}

impl OntologyLedger {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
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
        query(
            "INSERT INTO ontology.objects (rid, object_type, plane, tenant, interfaces, markings, content_sha256, revision, observed_at_ms, properties)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
             ON CONFLICT (rid) DO UPDATE SET
               revision = EXCLUDED.revision,
               observed_at_ms = EXCLUDED.observed_at_ms,
               properties = EXCLUDED.properties
             WHERE ontology.objects.tenant = EXCLUDED.tenant
               AND ontology.objects.markings = EXCLUDED.markings
               AND ontology.objects.content_sha256 IS NOT DISTINCT FROM EXCLUDED.content_sha256
               AND EXCLUDED.revision >= ontology.objects.revision",
        )
        .bind(obj.rid.as_str())
        .bind(obj.object_type.as_str())
        .bind(obj.plane.as_str())
        .bind(&obj.tenant)
        .bind(&interfaces)
        .bind(&markings)
        .bind(&obj.content_sha256)
        .bind(obj.revision)
        .bind(obj.observed_at_ms)
        .bind(&obj.properties)
        .execute(&mut **tx)
        .await?;
        Ok(())
    }

    async fn upsert_link_tx(tx: &mut Transaction<'_, Postgres>, link: &LinkRecord) -> Result<()> {
        link.validate()?;
        let markings = link.markings.as_pg_array();
        query(
            "INSERT INTO ontology.links (from_rid, link_type, to_rid, tenant, markings, created_at_ms)
             VALUES ($1, $2, $3, $4, $5, $6)
             ON CONFLICT (from_rid, link_type, to_rid) DO NOTHING",
        )
        .bind(link.from_rid.as_str())
        .bind(link.link_type.as_str())
        .bind(link.to_rid.as_str())
        .bind(&link.tenant)
        .bind(&markings)
        .bind(link.created_at_ms)
        .execute(&mut **tx)
        .await?;
        Ok(())
    }

    async fn upsert_ts_tx(
        tx: &mut Transaction<'_, Postgres>,
        ts: &TimeSeriesBinding,
    ) -> Result<()> {
        ts.validate()?;
        query(
            "INSERT INTO ontology.time_series_bindings (rid, table_name, series_key, metric_names)
             VALUES ($1, $2, $3, $4)
             ON CONFLICT (rid) DO UPDATE SET
               table_name = EXCLUDED.table_name,
               series_key = EXCLUDED.series_key,
               metric_names = EXCLUDED.metric_names",
        )
        .bind(ts.rid.as_str())
        .bind(&ts.table_name)
        .bind(&ts.series_key)
        .bind(&ts.metric_names)
        .execute(&mut **tx)
        .await?;
        Ok(())
    }

    pub async fn apply_batch(&self, batch: &ProjectedBatch) -> Result<ProjectionSummary> {
        let mut tx = self.pool.begin().await?;
        for obj in &batch.objects {
            Self::upsert_object_tx(&mut tx, obj).await?;
        }
        for link in &batch.links {
            Self::upsert_link_tx(&mut tx, link).await?;
        }
        for ts in &batch.time_series {
            Self::upsert_ts_tx(&mut tx, ts).await?;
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
        let mut view_splits: HashMap<String, Split> = HashMap::new();

        // 1. Published DataViews
        let view_rows = query("SELECT manifest, source_receipt_sha256 FROM research.views")
            .fetch_all(&self.pool)
            .await?;
        for row in view_rows {
            let manifest: Value = row.get("manifest");
            let receipt_sha: String = row.get("source_receipt_sha256");
            let view: PublishedView = serde_json::from_value(manifest)?;
            let view_id = view.spec.id()?;
            view_splits.insert(view_id, view.spec.split);
            let batch = project_published_view(tenant, &view, &receipt_sha, observed_at_ms)?;
            combined.objects.extend(batch.objects);
            combined.links.extend(batch.links);
            combined.time_series.extend(batch.time_series);
        }

        // 2. BuildArtifacts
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

        // 4. Runs
        let run_rows = query("SELECT document FROM research.runs WHERE tenant = $1")
            .bind(tenant)
            .fetch_all(&self.pool)
            .await?;
        for row in run_rows {
            let doc: Value = row.get("document");
            let run: Run = serde_json::from_value(doc)?;
            let published_split = view_splits.get(&run.data_manifest_sha256).copied();
            let split = published_split.unwrap_or(Split::Train);
            let mut batch = project_run(tenant, &run, split, observed_at_ms)?;
            if published_split.is_none() {
                // Prepare runs reference an unpublished plan rather than a published CexDataView.
                batch.links.retain(|l| l.link_type != LinkType::InputTo);
            }
            combined.objects.extend(batch.objects);
            combined.links.extend(batch.links);
        }

        // 5. Tasks
        let task_rows = query("SELECT document, revision FROM research.tasks WHERE tenant = $1")
            .bind(tenant)
            .fetch_all(&self.pool)
            .await?;
        for row in task_rows {
            let doc: Value = row.get("document");
            let revision: i64 = row.get("revision");
            let task: Task = serde_json::from_value(doc)?;
            let published_split = view_splits.get(&task.spec.view_manifest_sha256).copied();
            let split = published_split.unwrap_or(Split::Train);
            let mut batch = project_task(tenant, &task, split, revision, observed_at_ms)?;
            if published_split.is_none() {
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

        self.apply_batch(&combined).await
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
             WHERE rid = $1 AND tenant = $2 AND markings <@ $3::text[]",
        )
        .bind(rid.as_str())
        .bind(&clearance.tenant)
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

        while let Some((current, depth)) = queue.pop_front() {
            if depth >= bounds.max_depth {
                continue;
            }
            let sql = match direction {
                TraversalDirection::Outbound => {
                    "SELECT from_rid, link_type, to_rid, tenant, markings, created_at_ms
                     FROM ontology.links
                     WHERE tenant = $1 AND from_rid = $2 AND markings <@ $3::text[]"
                }
                TraversalDirection::Inbound => {
                    "SELECT from_rid, link_type, to_rid, tenant, markings, created_at_ms
                     FROM ontology.links
                     WHERE tenant = $1 AND to_rid = $2 AND markings <@ $3::text[]"
                }
                TraversalDirection::Both => {
                    "SELECT from_rid, link_type, to_rid, tenant, markings, created_at_ms
                     FROM ontology.links
                     WHERE tenant = $1 AND (from_rid = $2 OR to_rid = $2) AND markings <@ $3::text[]"
                }
            };
            let link_rows = query(sql)
                .bind(&clearance.tenant)
                .bind(current.as_str())
                .bind(&cleared)
                .fetch_all(&self.pool)
                .await?;

            for row in &link_rows {
                let link = Self::decode_link_row(row)?;
                let next_rid = if link.from_rid == current {
                    link.to_rid.clone()
                } else {
                    link.from_rid.clone()
                };
                if !visited.contains_key(&next_rid) {
                    let Some(next_obj) = self.get_object(clearance, &next_rid).await? else {
                        continue;
                    };
                    if visited.len() >= bounds.max_nodes {
                        truncated = true;
                        continue;
                    }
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
            "INSERT INTO ontology.experience_records (experience_rid, tenant, market_family, failure_signature, source_evaluation_rid, dataset_sha256, protocol_sha256, markings, document)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
             ON CONFLICT (experience_rid) DO NOTHING",
        )
        .bind(exp_rid.as_str())
        .bind(&clearance.tenant)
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
}
