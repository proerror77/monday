#![cfg(all(feature = "control", feature = "publisher"))]

mod common;

use anyhow::{Context, Result};
use hft_cex_research_input::data::{BlockRef, DataViewSpec, Exit, PublishedView, Split, Window};
use hft_research_platform::{
    admission::sign as sign_native_admission,
    build::{BuildArtifact, BuildSpec, BuiltExecutable},
    execution::Acceptance,
    ontology::{
        actions::{ActionParams, ActionRequest, ActionStatus},
        gateway::{
            router as ontology_router, OntologyCapability, OntologyClient, OntologyFunction,
            OntologyGatewayConfig, OntologyMethod, OntologyToolRequest,
        },
        pg::{
            OntologyLedger, PauseFuture, RuntimeControlBridge, ONTOLOGY_ACTIONS_MIGRATION,
            ONTOLOGY_PROJECTION_MIGRATION,
        },
        projection::{
            project_build_artifact, project_experiment, project_published_view, project_run,
            project_task, ObjectSearchFilter, RuntimeTwinSnapshot,
        },
        schema::{
            ActionType, ExperienceRecord, InterfaceKind, MandatoryMarking, MarkingSet,
            ObjectEnvelope, ObjectType, Plane, PrincipalClearance, PrincipalRole, Rid,
            TraversalBounds, TraversalDirection, SCHEMA_VERSION,
        },
    },
    orchestrator::State as TaskState,
    postgres::{
        Ledger, BUILD_IMPORT_ADMISSION_MIGRATION, BUILD_RELEASE_MIGRATION, MIGRATION,
        NATIVE_ADMISSION_MIGRATION, NATIVE_CAMPAIGN_INPUTS_MIGRATION,
        NATIVE_REQUEST_REVOCATION_MIGRATION, SESSION_DELIVERY_MIGRATION,
    },
    preparation::PREPARE_SQL,
    research::Experiment,
};
use hft_research_worker_contracts::{
    admission::{NativeAdmission, NativeAdmissionTrust},
    execution::{Backend, Profile},
    identity,
    research::Run,
    sha256,
    task::{Admission, Artifact, TaskKind, TaskSpec},
};
use serde_json::json;
use sqlx_postgres::PgPoolOptions;
use std::collections::{BTreeMap, BTreeSet};

fn hash(c: char) -> String {
    c.to_string().repeat(64)
}

fn make_view(split: Split, prepared_char: char) -> PublishedView {
    PublishedView {
        prepared_id: hash(prepared_char),
        spec: DataViewSpec {
            schema: 1,
            venue: "binance".into(),
            instrument: "SOLUSDT".into(),
            market: "usdm".into(),
            depth: 5,
            sources: vec![hash('a')],
            normalizer_sha256: hash('b'),
            feature_sql_sha256: sha256(PREPARE_SQL.as_bytes()),
            feature_names: vec!["mid".into(), "spread".into()],
            window: Window {
                start_ns: 1_000,
                end_ns: 2_000,
            },
            lookback_ns: 100,
            horizons_ns: vec![30_000_000_000],
            label_tolerance_ns: 10,
            fit_cutoff_ns: 2_500,
            split,
        },
        blocks: vec![BlockRef {
            sha256: hash('2'),
            bytes: 512,
            rows: 50,
            decoded_bytes: 1024,
            exit: Exit::Training,
        }],
        producer_image: format!("registry.local/prepare@sha256:{}", hash('3')),
        source_receipt_sha256: hash('9'),
    }
}

fn research_agent(tenant: &str) -> PrincipalClearance {
    PrincipalClearance {
        principal_id: "codex-pg-agent".into(),
        tenant: tenant.into(),
        role: PrincipalRole::ResearchAgent,
        cleared_markings: MarkingSet::single(MandatoryMarking::DataDev),
        allowed_actions: BTreeSet::from([
            ActionType::ProposeCampaignFreeze,
            ActionType::ProposePromotion,
            ActionType::SubmitResearchRun,
        ]),
    }
}

fn verifier_principal(tenant: &str, with_holdout: bool) -> PrincipalClearance {
    let mut markings = vec![MandatoryMarking::DataDev];
    if with_holdout {
        markings.push(MandatoryMarking::DataSealedHoldout);
    }
    PrincipalClearance {
        principal_id: if with_holdout {
            "verifier-pg-sealed".into()
        } else {
            "verifier-pg-dev".into()
        },
        tenant: tenant.into(),
        role: PrincipalRole::DataVerifier,
        cleared_markings: MarkingSet::from_iter_markings(markings),
        allowed_actions: BTreeSet::from([ActionType::DistillExperienceRecord]),
    }
}

fn human_operator(tenant: &str) -> PrincipalClearance {
    PrincipalClearance {
        principal_id: "ops-pg-human".into(),
        tenant: tenant.into(),
        role: PrincipalRole::HumanOperator,
        cleared_markings: MarkingSet::from_iter_markings([
            MandatoryMarking::DataDev,
            MandatoryMarking::DataIndSelect,
            MandatoryMarking::DataSealedHoldout,
            MandatoryMarking::RuntimeObserve,
            MandatoryMarking::RuntimeDeescalate,
            MandatoryMarking::RuntimeResume,
            MandatoryMarking::OpsRelease,
        ]),
        allowed_actions: BTreeSet::from([
            ActionType::ProposeCampaignFreeze,
            ActionType::ProposePromotion,
            ActionType::SubmitResearchRun,
            ActionType::CancelComputeTask,
            ActionType::RecordGateVerdict,
            ActionType::RecordRuntimeTwinSnapshot,
            ActionType::RequestRuntimePause,
            ActionType::RequestRuntimeResume,
        ]),
    }
}

#[tokio::test]
#[ignore = "requires disposable MONDAY_TEST_DATABASE_URL ending /monday_foundation_ontology_test"]
async fn ontology_projection_actions_and_gateway_real_postgres_e2e() -> Result<()> {
    let url = std::env::var("MONDAY_TEST_DATABASE_URL")
        .context("MONDAY_TEST_DATABASE_URL is required")?;
    anyhow::ensure!(
        url.ends_with("/monday_foundation_ontology_test"),
        "refusing to run ontology PG integration test against non-disposable DB"
    );

    let pool = PgPoolOptions::new()
        .max_connections(4)
        .connect(&url)
        .await?;

    // 1. Apply canonical research migrations + additive ontology migrations.
    for sql in [
        MIGRATION,
        BUILD_RELEASE_MIGRATION,
        BUILD_IMPORT_ADMISSION_MIGRATION,
        SESSION_DELIVERY_MIGRATION,
        NATIVE_ADMISSION_MIGRATION,
        NATIVE_CAMPAIGN_INPUTS_MIGRATION,
        NATIVE_REQUEST_REVOCATION_MIGRATION,
        ONTOLOGY_PROJECTION_MIGRATION,
        ONTOLOGY_ACTIONS_MIGRATION,
    ] {
        sqlx_core::raw_sql::raw_sql(sql).execute(&pool).await?;
    }

    let ledger = Ledger::connect(&url).await?;
    let ontology = OntologyLedger::from_ledger(&ledger);
    let tenant = "tenant-pg-e2e";
    let peer_tenant = "tenant-pg-peer";

    // 2. Project multi-tenant dev + sealed-holdout CexDataViews and verify SQL CBAC isolation.
    let dev_view = make_view(Split::Train, '1');
    let holdout_view = make_view(Split::Holdout, '2');
    let dev_view_sha = identity(&dev_view)?;
    let holdout_view_sha = identity(&holdout_view)?;
    let dev_view_rid = Rid::new(ObjectType::CexDataView, &dev_view_sha)?;
    let holdout_view_rid = Rid::new(ObjectType::CexDataView, &holdout_view_sha)?;

    let dev_batch = project_published_view(tenant, &dev_view, &hash('9'), 1_000)?;
    let holdout_batch = project_published_view(tenant, &holdout_view, &hash('9'), 1_000)?;
    let peer_batch = project_published_view(peer_tenant, &dev_view, &hash('9'), 1_000)?;
    ontology.apply_batch(tenant, &dev_batch).await?;
    ontology.apply_batch(tenant, &holdout_batch).await?;
    // Same content-addressed RID in another tenant must coexist via composite (tenant, rid) PK.
    ontology.apply_batch(peer_tenant, &peer_batch).await?;

    let agent = research_agent(tenant);
    let peer_agent = research_agent(peer_tenant);
    let human = human_operator(tenant);

    // SQL `markings <@ $cleared` enforces holdout invisibility for ResearchAgent.
    assert!(ontology.get_object(&agent, &dev_view_rid).await?.is_some());
    assert!(ontology
        .get_object(&agent, &holdout_view_rid)
        .await?
        .is_none());
    assert!(ontology
        .get_object(&human, &holdout_view_rid)
        .await?
        .is_some());
    assert!(ontology
        .get_object(&peer_agent, &dev_view_rid)
        .await?
        .is_some());

    let agent_views = ontology
        .search_objects(
            &agent,
            &ObjectSearchFilter {
                object_type: Some(ObjectType::CexDataView),
                plane: None,
                interface: None,
                limit: Some(20),
            },
        )
        .await?;
    assert_eq!(agent_views.len(), 1);
    assert_eq!(agent_views[0].rid, dev_view_rid);

    // Immutable content-addressed CexDataView cannot be overwritten with different properties.
    let mut tampered_batch = dev_batch.clone();
    tampered_batch.objects[0].revision = 1;
    tampered_batch.objects[0].properties = json!({"tampered": true});
    assert!(ontology.apply_batch(tenant, &tampered_batch).await.is_err());

    // 3. DB-level CHECK constraint on ontology.experience_records blocks raw SQL holdout bypass.
    let dev_eval_rid = Rid::new(ObjectType::EvaluationRecord, hash('3'))?;
    let holdout_eval_rid = Rid::new(ObjectType::EvaluationRecord, hash('4'))?;
    ontology
        .apply_batch(
            tenant,
            &hft_research_platform::ontology::projection::ProjectedBatch {
                objects: vec![
                    ObjectEnvelope {
                        schema: SCHEMA_VERSION,
                        rid: dev_eval_rid.clone(),
                        object_type: ObjectType::EvaluationRecord,
                        plane: Plane::Research,
                        tenant: tenant.into(),
                        interfaces: BTreeSet::from([InterfaceKind::ContentAddressedArtifact]),
                        markings: MarkingSet::single(MandatoryMarking::DataDev),
                        content_sha256: Some(hash('3')),
                        revision: 0,
                        observed_at_ms: 1_010,
                        properties: json!({"dev_net_sharpe": 0.45}),
                    },
                    ObjectEnvelope {
                        schema: SCHEMA_VERSION,
                        rid: holdout_eval_rid.clone(),
                        object_type: ObjectType::EvaluationRecord,
                        plane: Plane::Research,
                        tenant: tenant.into(),
                        interfaces: BTreeSet::from([InterfaceKind::ContentAddressedArtifact]),
                        markings: MarkingSet::single(MandatoryMarking::DataSealedHoldout),
                        content_sha256: Some(hash('4')),
                        revision: 0,
                        observed_at_ms: 1_011,
                        properties: json!({"sealed_net_sharpe": 2.3}),
                    },
                ],
                links: vec![],
                time_series: vec![],
            },
        )
        .await?;

    // Insert parent ExperienceRecord into ontology.objects first so FK (tenant, experience_rid)
    // is satisfied and the rejection specifically proves the markings CHECK constraint (SQLSTATE 23514).
    let raw_exp_rid = Rid::new(ObjectType::ExperienceRecord, hash('e'))?;
    ontology
        .apply_batch(
            tenant,
            &hft_research_platform::ontology::projection::ProjectedBatch {
                objects: vec![ObjectEnvelope {
                    schema: SCHEMA_VERSION,
                    rid: raw_exp_rid.clone(),
                    object_type: ObjectType::ExperienceRecord,
                    plane: Plane::Research,
                    tenant: tenant.into(),
                    interfaces: BTreeSet::from([InterfaceKind::ContentAddressedArtifact]),
                    markings: MarkingSet::single(MandatoryMarking::DataDev),
                    content_sha256: Some(hash('e')),
                    revision: 0,
                    observed_at_ms: 1_012,
                    properties: json!({"market_family": "cex"}),
                }],
                links: vec![],
                time_series: vec![],
            },
        )
        .await?;
    let raw_sql_holdout_insert = sqlx_core::query::query(
        "INSERT INTO ontology.experience_records (tenant, experience_rid, market_family, failure_signature, source_evaluation_rid, dataset_sha256, protocol_sha256, markings, document)
         VALUES ($1, $2, 'cex', NULL, $3, $4, $5, ARRAY['M:DATA_SEALED_HOLDOUT'], '{}'::jsonb)",
    )
    .bind(tenant)
    .bind(raw_exp_rid.as_str())
    .bind(holdout_eval_rid.as_str())
    .bind(hash('a'))
    .bind(hash('b'))
    .execute(&pool)
    .await;
    let check_err = raw_sql_holdout_insert.expect_err(
        "PostgreSQL CHECK constraint must block non-M:DATA_DEV experience_records inserts",
    );
    let db_err = check_err
        .as_database_error()
        .expect("expected PostgreSQL database error for markings CHECK violation");
    assert_eq!(
        db_err.code().as_deref(),
        Some("23514"),
        "expected SQLSTATE 23514 check_violation, got: {db_err}"
    );
    assert!(
        db_err
            .constraint()
            .is_some_and(|name| name.contains("markings")),
        "expected markings CHECK constraint, got: {:?}",
        db_err.constraint()
    );

    // 4. DistillExperienceRecord: dev-only succeeds, sealed-fenced rejected by PG preconditions.
    let dev_verifier = verifier_principal(tenant, false);
    let sealed_verifier = verifier_principal(tenant, true);
    let tainted_distill = ActionRequest {
        schema: SCHEMA_VERSION,
        idempotency_key: "pg-aco-tainted".into(),
        expected_revisions: BTreeMap::from([(holdout_eval_rid.clone(), 0)]),
        params: ActionParams::DistillExperienceRecord {
            record: ExperienceRecord {
                schema: SCHEMA_VERSION,
                market_family: "cex".into(),
                condition: "tainted by sealed fence".into(),
                action_taken: "candidate-x".into(),
                outcome: "must be rejected".into(),
                failure_signature: Some("sealed_leak".into()),
                source_evaluation_rid: dev_eval_rid.clone(),
                dataset_sha256: hash('a'),
                protocol_sha256: hash('b'),
                markings: MarkingSet::single(MandatoryMarking::DataDev),
            },
        },
    };
    assert!(
        !ontology
            .validate_action(&sealed_verifier, &tainted_distill)
            .await
            .valid
    );
    assert!(ontology
        .apply_action(&ledger, &sealed_verifier, &tainted_distill, 1_015)
        .await
        .is_err());

    let clean_distill = ActionRequest {
        schema: SCHEMA_VERSION,
        idempotency_key: "pg-aco-clean".into(),
        expected_revisions: BTreeMap::from([(dev_eval_rid.clone(), 0)]),
        params: ActionParams::DistillExperienceRecord {
            record: ExperienceRecord {
                schema: SCHEMA_VERSION,
                market_family: "cex".into(),
                condition: "SOLUSDT 30s horizon".into(),
                action_taken: "lagged OFI + spread filter".into(),
                outcome: "cleared fee floor on dev fold".into(),
                failure_signature: None,
                source_evaluation_rid: dev_eval_rid,
                dataset_sha256: hash('a'),
                protocol_sha256: hash('b'),
                markings: MarkingSet::single(MandatoryMarking::DataDev),
            },
        },
    };
    let aco_audit = ontology
        .apply_action(&ledger, &dev_verifier, &clean_distill, 1_020)
        .await?;
    assert_eq!(aco_audit.status, ActionStatus::Settled);
    let exps = ontology
        .query_experience_bank(&agent, Some("cex"), None, 10)
        .await?;
    assert_eq!(exps.len(), 1);
    assert_eq!(exps[0].condition, "SOLUSDT 30s horizon");

    // 5. Single-connection pool proof (max_connections=1) + RecordGateVerdict effective Markings.
    let single_conn_pool = PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await?;
    let single_conn_ontology = OntologyLedger::new(single_conn_pool);

    let build_rid = Rid::new(ObjectType::BuildArtifact, hash('5'))?;
    ontology
        .apply_batch(
            tenant,
            &hft_research_platform::ontology::projection::ProjectedBatch {
                objects: vec![ObjectEnvelope {
                    schema: SCHEMA_VERSION,
                    rid: build_rid.clone(),
                    object_type: ObjectType::BuildArtifact,
                    plane: Plane::Research,
                    tenant: tenant.into(),
                    interfaces: BTreeSet::from([InterfaceKind::ContentAddressedArtifact]),
                    markings: MarkingSet::single(MandatoryMarking::DataDev),
                    content_sha256: Some(hash('5')),
                    revision: 0,
                    observed_at_ms: 1_025,
                    properties: json!({"git_sha": hash('5')}),
                }],
                links: vec![],
                time_series: vec![],
            },
        )
        .await?;

    let gate_sha = hash('6');
    let gate_rid = Rid::new(ObjectType::GateVerdict, &gate_sha)?;
    let gate_audit = single_conn_ontology
        .apply_action(
            &ledger,
            &human,
            &ActionRequest {
                schema: SCHEMA_VERSION,
                idempotency_key: "pg-gate-sealed-fence".into(),
                expected_revisions: BTreeMap::from([(holdout_eval_rid.clone(), 0)]),
                params: ActionParams::RecordGateVerdict {
                    release_unit_rid: build_rid.clone(),
                    gate_verdict_sha256: gate_sha,
                    passed: true,
                    summary: "gate passed with sealed holdout context".into(),
                },
            },
            1_030,
        )
        .await?;
    assert_eq!(gate_audit.status, ActionStatus::Settled);
    assert!(gate_audit
        .markings
        .contains(MandatoryMarking::DataSealedHoldout));

    let dev_ops_reader = PrincipalClearance {
        principal_id: "ops-pg-dev-only".into(),
        tenant: tenant.into(),
        role: PrincipalRole::HumanOperator,
        cleared_markings: MarkingSet::from_iter_markings([
            MandatoryMarking::DataDev,
            MandatoryMarking::OpsRelease,
        ]),
        allowed_actions: BTreeSet::new(),
    };
    assert!(ontology
        .get_object(&dev_ops_reader, &gate_rid)
        .await?
        .is_none());
    let dev_ops_lineage = ontology
        .trace_full_lineage(
            &dev_ops_reader,
            &build_rid,
            TraversalDirection::Outbound,
            TraversalBounds::default(),
        )
        .await?;
    assert!(dev_ops_lineage.links.is_empty());
    assert!(ontology.get_object(&human, &gate_rid).await?.is_some());

    // 6. RuntimeTwinSnapshot + sealed-fenced effective Marking propagation + fail-closed pause/resume.
    let rt_audit = ontology
        .apply_action(
            &ledger,
            &human,
            &ActionRequest {
                schema: SCHEMA_VERSION,
                idempotency_key: "pg-rt-snap-1".into(),
                expected_revisions: BTreeMap::new(),
                params: ActionParams::RecordRuntimeTwinSnapshot {
                    snapshot: RuntimeTwinSnapshot {
                        instance_id: "binance:shadow-pg:inst-01".into(),
                        deployment_envelope_id: None,
                        mode: "shadow".into(),
                        state: "active".into(),
                        policy_hash: hash('7'),
                        revision: 1,
                        observed_at_ms: 1_040,
                    },
                },
            },
            1_040,
        )
        .await?;
    assert_eq!(rt_audit.status, ActionStatus::Settled);
    let rt_rid = Rid::new(ObjectType::RuntimeInstance, "binance:shadow-pg:inst-01")?;
    let rt_summary = ontology.summarize_runtime_twin(&human, &rt_rid).await?;
    assert!(rt_summary.is_some());

    let pause_req = ActionRequest {
        schema: SCHEMA_VERSION,
        idempotency_key: "pg-pause-disabled".into(),
        expected_revisions: BTreeMap::from([(rt_rid.clone(), 1)]),
        params: ActionParams::RequestRuntimePause {
            runtime_instance_rid: rt_rid.clone(),
            reason: "should fail closed when no runtime bridge is attached".into(),
        },
    };
    assert!(!ontology.validate_action(&human, &pause_req).await.valid);
    assert!(ontology
        .apply_action(&ledger, &human, &pause_req, 1_045)
        .await
        .is_err());

    // Attach a verified Phase 4 RuntimeControlBridge: RequestRuntimePause runs through
    // 2-phase recoverable `reserved -> applied`, while RequestRuntimeResume stays permanently blocked.
    struct MockPauseBridge {
        fail_first: std::sync::atomic::AtomicBool,
        calls: std::sync::atomic::AtomicUsize,
        receipt: String,
    }
    impl RuntimeControlBridge for MockPauseBridge {
        fn pause_runtime<'a>(
            &'a self,
            _runtime_instance_rid: &'a Rid,
            _reason: &'a str,
            _idempotency_key: &'a str,
        ) -> PauseFuture<'a> {
            Box::pin(async move {
                self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if self
                    .fail_first
                    .swap(false, std::sync::atomic::Ordering::SeqCst)
                {
                    anyhow::bail!("transient gRPC pause outage");
                }
                Ok(self.receipt.clone())
            })
        }
    }
    let bridge = std::sync::Arc::new(MockPauseBridge {
        fail_first: std::sync::atomic::AtomicBool::new(true),
        calls: std::sync::atomic::AtomicUsize::new(0),
        receipt: hash('9'),
    });
    let bridged_ontology = ontology.clone().with_runtime_bridge(bridge.clone());

    // First attempt reserves audit then hits transient outage; retry recovers `reserved -> applied`.
    let bridged_pause_req = ActionRequest {
        schema: SCHEMA_VERSION,
        idempotency_key: "pg-pause-bridged-01".into(),
        expected_revisions: BTreeMap::from([(rt_rid.clone(), 1)]),
        params: ActionParams::RequestRuntimePause {
            runtime_instance_rid: rt_rid.clone(),
            reason: "sentinel drawdown breach".into(),
        },
    };
    assert!(
        bridged_ontology
            .validate_action(&human, &bridged_pause_req)
            .await
            .valid
    );
    assert!(bridged_ontology
        .apply_action(&ledger, &human, &bridged_pause_req, 1_046)
        .await
        .is_err());
    let paused_audit = bridged_ontology
        .apply_action(&ledger, &human, &bridged_pause_req, 1_047)
        .await?;
    assert_eq!(paused_audit.status, ActionStatus::Applied);
    assert_eq!(
        paused_audit.receipt_sha256.as_deref(),
        Some(hash('9').as_str())
    );
    assert_eq!(bridge.calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    // Idempotent replay returns exact Applied audit without invoking the bridge again.
    let paused_replay = bridged_ontology
        .apply_action(&ledger, &human, &bridged_pause_req, 1_048)
        .await?;
    assert_eq!(paused_replay, paused_audit);
    assert_eq!(bridge.calls.load(std::sync::atomic::Ordering::SeqCst), 2);

    // Concurrent pause race: if another caller promoted `reserved -> applied` with a winning
    // receipt while our bridge call was in flight, apply_action MUST return the persisted receipt.
    let race_req = ActionRequest {
        schema: SCHEMA_VERSION,
        idempotency_key: "pg-pause-concurrent-race".into(),
        expected_revisions: BTreeMap::from([(rt_rid.clone(), 1)]),
        params: ActionParams::RequestRuntimePause {
            runtime_instance_rid: rt_rid.clone(),
            reason: "concurrent pause race check".into(),
        },
    };
    let race_action_id = race_req.action_id(tenant, &human.principal_id)?;
    let race_params_sha = race_req.params_sha256()?;
    sqlx_core::query::query(
        "INSERT INTO ontology.action_audits (tenant, action_id, action_type, principal_id, principal_role, idempotency_key, params_sha256, status, markings, target_rids, affected_rids, receipt_sha256, created_at_ms, payload)
         VALUES ($1, $2, 'request_runtime_pause', $3, 'human_operator', $4, $5, 'reserved', ARRAY['M:RUNTIME_OBSERVE','M:RUNTIME_DEESCALATE'], $6, $6, NULL, 1048, $7)",
    )
    .bind(tenant)
    .bind(&race_action_id)
    .bind(&human.principal_id)
    .bind(&race_req.idempotency_key)
    .bind(&race_params_sha)
    .bind(vec![rt_rid.as_str().to_string()])
    .bind(serde_json::to_value(&race_req.params)?)
    .execute(&pool)
    .await?;

    struct RacingPauseBridge {
        pool: sqlx_postgres::PgPool,
        tenant: String,
        action_id: String,
        winning_receipt: String,
        losing_receipt: String,
    }
    impl RuntimeControlBridge for RacingPauseBridge {
        fn pause_runtime<'a>(
            &'a self,
            _runtime_instance_rid: &'a Rid,
            _reason: &'a str,
            _idempotency_key: &'a str,
        ) -> PauseFuture<'a> {
            Box::pin(async move {
                // Simulate a competing worker committing its winning receipt first.
                sqlx_core::query::query(
                    "UPDATE ontology.action_audits
                     SET status = 'applied', receipt_sha256 = $3
                     WHERE tenant = $1 AND action_id = $2 AND status = 'reserved'",
                )
                .bind(&self.tenant)
                .bind(&self.action_id)
                .bind(&self.winning_receipt)
                .execute(&self.pool)
                .await?;
                Ok(self.losing_receipt.clone())
            })
        }
    }
    let racing_ontology =
        ontology
            .clone()
            .with_runtime_bridge(std::sync::Arc::new(RacingPauseBridge {
                pool: pool.clone(),
                tenant: tenant.into(),
                action_id: race_action_id,
                winning_receipt: hash('1'),
                losing_receipt: hash('2'),
            }));
    let race_result = racing_ontology
        .apply_action(&ledger, &human, &race_req, 1_049)
        .await?;
    assert_eq!(race_result.status, ActionStatus::Applied);
    assert_eq!(
        race_result.receipt_sha256.as_deref(),
        Some(hash('1').as_str()),
        "losing concurrent pause caller must return the winning persisted receipt_sha256"
    );

    // RequestRuntimeResume remains permanently disabled even with a bridge attached.
    let resume_req = ActionRequest {
        schema: SCHEMA_VERSION,
        idempotency_key: "pg-resume-forbidden".into(),
        expected_revisions: BTreeMap::from([(rt_rid.clone(), 1)]),
        params: ActionParams::RequestRuntimeResume {
            runtime_instance_rid: rt_rid,
            approval_receipt_sha256: hash('d'),
            reason: "in-band resume is forbidden".into(),
        },
    };
    assert!(
        !bridged_ontology
            .validate_action(&human, &resume_req)
            .await
            .valid
    );
    assert!(bridged_ontology
        .apply_action(&ledger, &human, &resume_req, 1_049)
        .await
        .is_err());

    // RecordRuntimeTwinSnapshot accepts hft-live quotes_only + degraded telemetry states.
    let degraded_audit = ontology
        .apply_action(
            &ledger,
            &human,
            &ActionRequest {
                schema: SCHEMA_VERSION,
                idempotency_key: "pg-rt-snap-quotes-degraded".into(),
                expected_revisions: BTreeMap::new(),
                params: ActionParams::RecordRuntimeTwinSnapshot {
                    snapshot: RuntimeTwinSnapshot {
                        instance_id: "runtime:quotes_only:local".into(),
                        deployment_envelope_id: None,
                        mode: "quotes_only".into(),
                        state: "degraded".into(),
                        policy_hash: hash('7'),
                        revision: 1,
                        observed_at_ms: 1_049,
                    },
                },
            },
            1_049,
        )
        .await?;
    assert_eq!(degraded_audit.status, ActionStatus::Settled);

    // 7. Pending proposals SQL Marking isolation (dev vs sealed holdout target).
    let cand_rid = Rid::new(ObjectType::Candidate, hash('8'))?;
    ontology
        .apply_batch(
            tenant,
            &hft_research_platform::ontology::projection::ProjectedBatch {
                objects: vec![ObjectEnvelope {
                    schema: SCHEMA_VERSION,
                    rid: cand_rid.clone(),
                    object_type: ObjectType::Candidate,
                    plane: Plane::Research,
                    tenant: tenant.into(),
                    interfaces: BTreeSet::from([InterfaceKind::ContentAddressedArtifact]),
                    markings: MarkingSet::single(MandatoryMarking::DataDev),
                    content_sha256: Some(hash('8')),
                    revision: 0,
                    observed_at_ms: 1_050,
                    properties: json!({"formula": "ofi_lag30s"}),
                }],
                links: vec![],
                time_series: vec![],
            },
        )
        .await?;
    ontology
        .apply_action(
            &ledger,
            &human,
            &ActionRequest {
                schema: SCHEMA_VERSION,
                idempotency_key: "pg-promo-sealed".into(),
                expected_revisions: BTreeMap::new(),
                params: ActionParams::ProposePromotion {
                    candidate_rid: cand_rid,
                    evaluation_rid: holdout_eval_rid,
                    rationale: "sealed holdout sharpe 2.3".into(),
                },
            },
            1_055,
        )
        .await?;
    assert!(ontology.list_pending_proposals(&agent).await?.is_empty());
    assert_eq!(ontology.list_pending_proposals(&human).await?.len(), 1);

    // 8. External Ledger delegation: SubmitResearchRun + CancelComputeTask (including crash recovery
    //    from `status='reserved'` -> `status='applied'`).
    sqlx_core::query::query(
        "UPDATE research.authority SET mode='postgres',concurrency_limit=2,legacy_quiescence_sha256=$1,migration_receipt_sha256=$2",
    )
    .bind(hash('a'))
    .bind(hash('b'))
    .execute(&pool)
    .await?;
    sqlx_core::query::query(
        "INSERT INTO research.inputs(manifest_sha256,kind,document) VALUES($1,'prepared',$2)",
    )
    .bind(&dev_view_sha)
    .bind(serde_json::to_value(&dev_view)?)
    .execute(&pool)
    .await?;
    sqlx_core::query::query(
        "INSERT INTO research.views(view_id,manifest_sha256,manifest,source_receipt_sha256) VALUES($1,$2,$3,$4)",
    )
    .bind(dev_view.spec.id()?)
    .bind(&dev_view_sha)
    .bind(serde_json::to_value(&dev_view)?)
    .bind(&dev_view.source_receipt_sha256)
    .execute(&pool)
    .await?;

    let profile = Profile {
        backend: Backend::KubernetesJob,
        cluster: "fixture".into(),
        namespace: "research".into(),
        service_account: "worker".into(),
        architecture: "amd64".into(),
        cpu_millis: 1000,
        memory_mib: 128,
        scratch_mib: 64,
        gpu: 0,
        acceptance_sha256: hash('e'),
        prepared_pvc: None,
        worker_secret: None,
    };
    let acceptance = Acceptance {
        profile: profile.clone(),
        ready: true,
        process_tree_stop: true,
        immutable_prepared_mount: false,
        command_reattach: false,
        artifact_readback: true,
    };
    sqlx_core::query::query(
        "INSERT INTO research.backends(acceptance_sha256,acceptance,enabled) VALUES($1,$2,true)",
    )
    .bind(&profile.acceptance_sha256)
    .bind(serde_json::to_value(&acceptance)?)
    .execute(&pool)
    .await?;

    let experiment = Experiment {
        schema: 1,
        hypothesis: "pg e2e ontology submit".into(),
        parent_experiment_sha256: None,
        variant: BTreeMap::from([("horizon_s".into(), "30".into())]),
    };
    let experiment_sha = ledger.register_experiment(tenant, &experiment).await?;
    let exp_obj = project_experiment(tenant, &experiment, 1_060)?;
    let exp_rid = exp_obj.rid.clone();
    ontology
        .apply_batch(
            tenant,
            &hft_research_platform::ontology::projection::ProjectedBatch {
                objects: vec![exp_obj],
                links: vec![],
                time_series: vec![],
            },
        )
        .await?;

    let build = BuildSpec {
        schema: 2,
        workspace_manifest: "research-core/Cargo.toml".into(),
        code_commit: "a".repeat(40),
        source_manifest_sha256: hash('a'),
        cargo_lock_sha256: hash('a'),
        toolchain_manifest_sha256: hash('b'),
        target: "x86_64-unknown-linux-gnu".into(),
        packages: vec!["fixture".into()],
        binaries: vec!["fixture".into()],
        features: vec![],
        default_features: false,
        profile: "research".into(),
        profile_manifest_sha256: hash('c'),
        rustflags_sha256: hash('d'),
        native_environment_sha256: hash('e'),
        builder_image: format!("builder@sha256:{}", hash('f')),
    };
    let build_id = build.id()?;
    let unsigned_artifact = BuildArtifact {
        schema: 1,
        build,
        image: format!("fixture@sha256:{}", hash('b')),
        release_receipt_sha256: hash('a'),
        executables: vec![BuiltExecutable {
            name: "fixture".into(),
            blob: Artifact {
                key: format!("research/builds/{build_id}/fixture"),
                sha256: hash('b'),
                bytes: 16,
            },
        }],
    };
    let package = common::published::Package::new(unsigned_artifact).await?;
    let artifact = package.artifact.clone();
    ledger
        .set_build_import_admission(&package.admission)
        .await?;
    let artifact_id = package.import(&ledger).await?;
    let build_obj = project_build_artifact(tenant, &artifact, 1_061)?;
    ontology
        .apply_batch(
            tenant,
            &hft_research_platform::ontology::projection::ProjectedBatch {
                objects: vec![build_obj],
                links: vec![],
                time_series: vec![],
            },
        )
        .await?;

    let mut spec = TaskSpec {
        schema: 1,
        kind: TaskKind::Train,
        run_manifest_sha256: hash('a'),
        view_manifest_sha256: dev_view_sha.clone(),
        source_sha256: artifact.build.source_manifest_sha256.clone(),
        image: artifact.image.clone(),
        command: vec!["/usr/local/bin/fixture".into(), "ontology-pg-e2e".into()],
        profile,
        timeout_ms: 10_000,
        max_attempts: 2,
        output_prefix: "research/fixture".into(),
        fit_identity_sha256: None,
        worker_configuration: None,
    };
    let run = Run {
        schema: 1,
        experiment_sha256: experiment_sha,
        kind: spec.kind,
        build_artifact_sha256: artifact_id,
        configuration_sha256: hash('a'),
        command: spec.command.clone(),
        code_commit: "a".repeat(40),
        source_manifest_sha256: spec.source_sha256.clone(),
        image: spec.image.clone(),
        data_manifest_sha256: spec.view_manifest_sha256.clone(),
        seed: 42,
        evaluator_sha256: hash('c'),
        evaluation_protocol_sha256: hash('d'),
        fit_identity_sha256: None,
    };
    let run_sha = ledger.register_run(tenant, &run).await?;
    spec.run_manifest_sha256 = run_sha.clone();
    let request_sha = spec.id()?;

    let now_pg: i64 = sqlx_core::query_scalar::query_scalar(
        "SELECT floor(extract(epoch FROM clock_timestamp())*1000)::bigint",
    )
    .fetch_one(&pool)
    .await?;
    let admission = Admission {
        schema: 1,
        request_sha256: request_sha.clone(),
        task_spec: spec.clone(),
        resource_reservation_receipt_sha256: hash('a'),
        scientific_grant_receipt_sha256: hash('b'),
        release_admission_receipt_sha256: artifact.release_receipt_sha256.clone(),
        max_attempts: spec.max_attempts,
    };
    let evidence = NativeAdmission {
        schema: "monday.native_scientific_admission.v1".into(),
        tenant: tenant.into(),
        native_request_sha256: run.configuration_sha256.clone(),
        run: run.clone(),
        operation_sha256: request_sha.clone(),
        family_id: "ontology-pg-e2e-budget".into(),
        root_grant_sha256: hash('b'),
        approval_sha256: hash('c'),
        transfer_receipt_sha256: hash('d'),
        declared_trials: 1,
        reserved_job_seconds: (((spec.timeout_ms + 999) / 1000) as u64)
            * u64::from(spec.max_attempts),
        reserved_llm_tokens: 0,
        issued_ms: now_pg,
        expires_ms: now_pg + 3_600_000,
        admission,
    };
    let signing_key = ed25519_dalek::SigningKey::from_bytes(&[77; 32]);
    let signed_native = sign_native_admission(evidence, "ontology-pg-issuer".into(), &signing_key)?;
    let pub_hex: String = signing_key
        .verifying_key()
        .as_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let trust = NativeAdmissionTrust {
        schema: "monday.native_reservation_trust.v1".into(),
        native_reservation_keys: BTreeMap::from([("ontology-pg-issuer".into(), pub_hex)]),
    };
    let verified_native = trust.verify(&signed_native)?;
    ledger.register_native_admission(&verified_native).await?;

    let run_batch = project_run(tenant, &run, Split::Train, 1_062)?;
    let run_rid = Rid::new(ObjectType::ResearchRun, &run_sha)?;
    ontology.apply_batch(tenant, &run_batch).await?;

    let submit_req = ActionRequest {
        schema: SCHEMA_VERSION,
        idempotency_key: "pg-submit-run-01".into(),
        expected_revisions: BTreeMap::from([(run_rid.clone(), 0)]),
        params: ActionParams::SubmitResearchRun {
            request_sha256: request_sha.clone(),
            run_rid: run_rid.clone(),
            data_view_rid: dev_view_rid.clone(),
        },
    };
    let submit_audit = ontology
        .apply_action(&ledger, &agent, &submit_req, 1_065)
        .await?;
    assert_eq!(submit_audit.status, ActionStatus::Applied);
    assert_eq!(
        submit_audit.receipt_sha256.as_deref(),
        Some(request_sha.as_str())
    );
    let submitted_task = ledger.read(&request_sha).await?;
    assert_eq!(submitted_task.id, request_sha);
    assert_eq!(submitted_task.state, TaskState::Queued);
    // Idempotent replay returns exact same Applied audit.
    let submit_replay = ontology
        .apply_action(&ledger, &agent, &submit_req, 1_066)
        .await?;
    assert_eq!(submit_replay, submit_audit);

    // Project ComputeTask and test crash-recovery from pre-existing `reserved` CancelComputeTask audit.
    let task_batch = project_task(tenant, &submitted_task, Split::Train, 1, 1_067)?;
    let task_rid = Rid::new(ObjectType::ComputeTask, &request_sha)?;
    let task_rev = task_batch.objects[0].revision;
    ontology.apply_batch(tenant, &task_batch).await?;

    let cancel_req = ActionRequest {
        schema: SCHEMA_VERSION,
        idempotency_key: "pg-cancel-crash-recover".into(),
        expected_revisions: BTreeMap::from([(task_rid.clone(), task_rev)]),
        params: ActionParams::CancelComputeTask {
            task_rid: task_rid.clone(),
            reason: "recovering after simulated crash before Ledger::cancel".into(),
        },
    };
    let cancel_action_id = cancel_req.action_id(tenant, &human.principal_id)?;
    let cancel_params_sha = cancel_req.params_sha256()?;
    sqlx_core::query::query(
        "INSERT INTO ontology.action_audits (tenant, action_id, action_type, principal_id, principal_role, idempotency_key, params_sha256, status, markings, target_rids, affected_rids, receipt_sha256, created_at_ms, payload)
         VALUES ($1, $2, 'cancel_compute_task', $3, 'human_operator', $4, $5, 'reserved', ARRAY['M:DATA_DEV'], $6, $6, NULL, 1068, $7)",
    )
    .bind(tenant)
    .bind(&cancel_action_id)
    .bind(&human.principal_id)
    .bind(&cancel_req.idempotency_key)
    .bind(&cancel_params_sha)
    .bind(vec![task_rid.as_str().to_string()])
    .bind(serde_json::to_value(&cancel_req.params)?)
    .execute(&pool)
    .await?;

    // Retrying the reserved CancelComputeTask resumes Ledger::cancel and promotes status -> applied.
    let cancel_audit = ontology
        .apply_action(&ledger, &human, &cancel_req, 1_069)
        .await?;
    assert_eq!(cancel_audit.status, ActionStatus::Applied);
    assert_eq!(ledger.read(&request_sha).await?.state, TaskState::Cancelled);

    // 9. Full loopback HTTP `/ontology` Gateway + `OntologyClient::from_file` E2E against real PG.
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir()?;
    let private_dir = tmp.path().canonicalize()?;
    std::fs::set_permissions(&private_dir, std::fs::Permissions::from_mode(0o700))?;

    let agent_token = "ontology-pg-agent-token-0123456789abcdef";
    let human_token = "ontology-pg-human-token-0123456789abcdef";
    let agent_token_path = private_dir.join("agent.token");
    let human_token_path = private_dir.join("human.token");
    std::fs::write(&agent_token_path, agent_token)?;
    std::fs::set_permissions(&agent_token_path, std::fs::Permissions::from_mode(0o600))?;
    std::fs::write(&human_token_path, human_token)?;
    std::fs::set_permissions(&human_token_path, std::fs::Permissions::from_mode(0o600))?;

    let now_u64 = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_millis() as u64;
    let caps_path = private_dir.join("ontology-capabilities.json");
    let agent_cap = OntologyCapability {
        token_sha256: sha256(agent_token.as_bytes()),
        not_before_ms: now_u64.saturating_sub(60_000),
        expires_ms: now_u64 + 600_000,
        clearance: agent.clone(),
        allowed_methods: BTreeSet::from([
            OntologyMethod::SchemaDescribe,
            OntologyMethod::ObjectGet,
            OntologyMethod::ObjectSearch,
            OntologyMethod::LinkTraverse,
            OntologyMethod::FunctionCall,
            OntologyMethod::ActionValidate,
            OntologyMethod::ActionApply,
        ]),
    };
    let human_cap = OntologyCapability {
        token_sha256: sha256(human_token.as_bytes()),
        not_before_ms: now_u64.saturating_sub(60_000),
        expires_ms: now_u64 + 600_000,
        clearance: human.clone(),
        allowed_methods: BTreeSet::from([
            OntologyMethod::SchemaDescribe,
            OntologyMethod::FunctionCall,
        ]),
    };
    std::fs::write(
        &caps_path,
        serde_json::to_vec(&vec![agent_cap, human_cap.clone()])?,
    )?;
    std::fs::set_permissions(&caps_path, std::fs::Permissions::from_mode(0o600))?;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let gw_config = OntologyGatewayConfig {
        bind: addr.to_string(),
        capabilities_file: caps_path.clone(),
    };
    let app = ontology_router(gw_config, ontology.clone(), ledger.clone());
    let server = tokio::spawn(async move { axum::serve(listener, app).await });

    let endpoint = format!("http://{addr}/ontology");
    let tls = hft_research_worker_io::transport::TlsConfig::default();
    let agent_client = OntologyClient::from_file(&endpoint, agent_token_path, &tls)?;
    let human_client = OntologyClient::from_file(&endpoint, human_token_path, &tls)?;

    // SchemaDescribe over HTTP trims out Runtime/Operations/Governance for ResearchAgent.
    let agent_schema = agent_client
        .execute(&OntologyToolRequest::SchemaDescribe)
        .await?;
    assert!(agent_schema["object_types"]
        .as_array()
        .unwrap()
        .iter()
        .all(|t| matches!(t["plane"].as_str(), Some("data") | Some("research"))));

    // ObjectGet over HTTP redacts holdout view for ResearchAgent.
    let holdout_resp = agent_client
        .execute(&OntologyToolRequest::ObjectGet {
            rid: holdout_view_rid,
        })
        .await?;
    assert!(holdout_resp["object"].is_null());

    // FunctionCall(QueryExperienceBank) returns dev-only experience over HTTP.
    let exp_resp = agent_client
        .execute(&OntologyToolRequest::FunctionCall {
            function: OntologyFunction::QueryExperienceBank {
                market_family: Some("cex".into()),
                failure_signature: None,
                limit: Some(10),
            },
        })
        .await?;
    assert_eq!(exp_resp["experiences"].as_array().unwrap().len(), 1);

    // ActionApply(ProposeCampaignFreeze) over HTTP persists PendingProposal in real PG.
    let freeze_resp = agent_client
        .execute(&OntologyToolRequest::ActionApply {
            request: ActionRequest {
                schema: SCHEMA_VERSION,
                idempotency_key: "pg-http-freeze-01".into(),
                expected_revisions: BTreeMap::from([(exp_rid, 0)]),
                params: ActionParams::ProposeCampaignFreeze {
                    campaign_id: "camp-pg-http-01".into(),
                    experiment_rid: Rid::new(ObjectType::Experiment, experiment.id()?)?,
                    data_view_rid: dev_view_rid,
                    budget_trials: 16,
                    rationale: "HTTP gateway E2E freeze proposal".into(),
                },
            },
        })
        .await?;
    assert_eq!(freeze_resp["status"].as_str(), Some("pending_approval"));

    // Agent sees only its dev proposal; Human sees both dev + sealed promotion proposals.
    let agent_props = agent_client
        .execute(&OntologyToolRequest::FunctionCall {
            function: OntologyFunction::ListPendingProposals,
        })
        .await?;
    assert_eq!(agent_props["proposals"].as_array().unwrap().len(), 1);
    let human_props = human_client
        .execute(&OntologyToolRequest::FunctionCall {
            function: OntologyFunction::ListPendingProposals,
        })
        .await?;
    assert_eq!(human_props["proposals"].as_array().unwrap().len(), 2);

    // Live revocation without restart: remove agent capability -> HTTP 401 immediately.
    std::fs::write(&caps_path, serde_json::to_vec(&vec![human_cap])?)?;
    std::fs::set_permissions(&caps_path, std::fs::Permissions::from_mode(0o600))?;
    let revoked_err = agent_client
        .execute(&OntologyToolRequest::SchemaDescribe)
        .await
        .unwrap_err();
    assert!(
        revoked_err.to_string().contains("401"),
        "expected HTTP 401 after broker revocation, got: {revoked_err}"
    );

    server.abort();
    Ok(())
}
