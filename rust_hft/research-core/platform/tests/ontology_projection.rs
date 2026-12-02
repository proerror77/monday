use hft_cex_research_input::data::{BlockRef, DataViewSpec, Exit, PublishedView, Split, Window};
use hft_research_platform::{
    build::{BuildArtifact, BuildSpec, BuiltExecutable},
    ontology::{
        projection::{
            project_build_artifact, project_experiment, project_published_view, project_run,
            project_runtime_twin_instance, project_session, project_session_snapshot, project_task,
            ObjectSearchFilter, OntologyStore, RuntimeTwinSnapshot,
        },
        schema::{
            ActionType, ExperienceRecord, InterfaceKind, LinkRecord, LinkType, MandatoryMarking,
            MarkingSet, ObjectEnvelope, ObjectType, Plane, PrincipalClearance, PrincipalRole, Rid,
            TraversalBounds, SCHEMA_VERSION,
        },
    },
    orchestrator::{State, Task},
    preparation::PREPARE_SQL,
    research::{CodingAgent, Experiment, Session, SessionSnapshot},
};
use hft_research_worker_contracts::{
    execution::{Backend, Profile},
    identity,
    research::Run,
    sha256,
    task::{Artifact, TaskKind, TaskSpec},
};
use serde_json::json;
use std::collections::BTreeMap;
use std::collections::BTreeSet;

fn hash(c: char) -> String {
    c.to_string().repeat(64)
}

fn commit(c: char) -> String {
    c.to_string().repeat(40)
}

fn make_published_view(split: Split) -> PublishedView {
    let spec = DataViewSpec {
        schema: 1,
        venue: "binance".into(),
        instrument: "SOLUSDT".into(),
        market: "usdm".into(),
        depth: 5,
        sources: vec![hash('a')],
        normalizer_sha256: hash('b'),
        feature_sql_sha256: sha256(PREPARE_SQL.as_bytes()),
        feature_names: vec!["mid".into(), "spread".into(), "imbalance".into()],
        window: Window {
            start_ns: 1_000,
            end_ns: 2_000,
        },
        lookback_ns: 100,
        horizons_ns: vec![30_000_000_000],
        label_tolerance_ns: 10,
        fit_cutoff_ns: 2_500,
        split,
    };
    PublishedView {
        prepared_id: hash('1'),
        spec,
        blocks: vec![BlockRef {
            sha256: hash('2'),
            bytes: 1024,
            rows: 100,
            decoded_bytes: 2048,
            exit: Exit::Training,
        }],
        producer_image: format!("registry.local/prepare@sha256:{}", hash('3')),
        source_receipt_sha256: hash('9'),
    }
}

fn make_build_artifact() -> BuildArtifact {
    let build = BuildSpec {
        schema: 2,
        workspace_manifest: "research-core/Cargo.toml".into(),
        code_commit: commit('a'),
        source_manifest_sha256: hash('b'),
        cargo_lock_sha256: hash('c'),
        toolchain_manifest_sha256: hash('d'),
        target: "x86_64-unknown-linux-gnu".into(),
        packages: vec!["hft-cex-research-worker".into()],
        binaries: vec!["monday-cex-worker".into()],
        features: vec!["scientific".into()],
        default_features: false,
        profile: "release".into(),
        profile_manifest_sha256: hash('e'),
        rustflags_sha256: hash('f'),
        native_environment_sha256: hash('1'),
        builder_image: format!("registry.local/builder@sha256:{}", hash('2')),
    };
    let build_id = build.id().expect("valid build spec");
    BuildArtifact {
        schema: 1,
        build,
        image: format!("registry.local/worker@sha256:{}", hash('3')),
        executables: vec![BuiltExecutable {
            name: "monday-cex-worker".into(),
            blob: Artifact {
                key: format!("research/builds/{build_id}/monday-cex-worker"),
                sha256: hash('4'),
                bytes: 4096,
            },
        }],
        release_receipt_sha256: hash('5'),
    }
}

fn make_experiment() -> Experiment {
    let mut variant = BTreeMap::new();
    variant.insert("horizon_s".into(), "30".into());
    Experiment {
        schema: 1,
        hypothesis: "30s lagged OFI clears taker fee floor on SOLUSDT".into(),
        parent_experiment_sha256: None,
        variant,
    }
}

fn make_run(exp: &Experiment, build: &BuildArtifact, view: &PublishedView, seed: u64) -> Run {
    Run {
        schema: 1,
        experiment_sha256: exp.id().expect("exp id"),
        kind: TaskKind::Train,
        build_artifact_sha256: build.id().expect("build id"),
        configuration_sha256: hash('6'),
        command: vec!["/usr/local/bin/monday-cex-worker".into(), "--run".into()],
        code_commit: build.build.code_commit.clone(),
        source_manifest_sha256: build.build.source_manifest_sha256.clone(),
        image: build.image.clone(),
        data_manifest_sha256: identity(view).expect("published view manifest sha256"),
        seed,
        evaluator_sha256: hash('7'),
        evaluation_protocol_sha256: hash('8'),
        fit_identity_sha256: None,
    }
}

fn make_task(run: &Run) -> Task {
    let spec = TaskSpec {
        schema: 1,
        kind: run.kind,
        run_manifest_sha256: run.id().expect("run id"),
        view_manifest_sha256: run.data_manifest_sha256.clone(),
        source_sha256: run.source_manifest_sha256.clone(),
        image: run.image.clone(),
        command: run.command.clone(),
        profile: Profile {
            backend: Backend::AcsJob,
            cluster: "ack-tokyo".into(),
            namespace: "monday-research".into(),
            service_account: "worker".into(),
            architecture: "amd64".into(),
            cpu_millis: 2000,
            memory_mib: 4096,
            scratch_mib: 4096,
            gpu: 0,
            acceptance_sha256: hash('d'),
            prepared_pvc: None,
            worker_secret: None,
        },
        fit_identity_sha256: run.fit_identity_sha256.clone(),
        output_prefix: "research/outputs".into(),
        timeout_ms: 60_000,
        max_attempts: 2,
        worker_configuration: None,
    };
    Task::new(spec).expect("valid task")
}

fn agent_clearance(tenant: &str) -> PrincipalClearance {
    PrincipalClearance {
        principal_id: "codex-research-agent-1".into(),
        tenant: tenant.into(),
        role: PrincipalRole::ResearchAgent,
        cleared_markings: MarkingSet::single(MandatoryMarking::DataDev),
        allowed_actions: BTreeSet::from([ActionType::SubmitResearchRun]),
    }
}

fn verifier_clearance(tenant: &str) -> PrincipalClearance {
    PrincipalClearance {
        principal_id: "post-eval-verifier".into(),
        tenant: tenant.into(),
        role: PrincipalRole::DataVerifier,
        cleared_markings: MarkingSet::single(MandatoryMarking::DataDev),
        allowed_actions: BTreeSet::from([ActionType::DistillExperienceRecord]),
    }
}

fn operator_clearance(tenant: &str) -> PrincipalClearance {
    PrincipalClearance {
        principal_id: "human-ops-lead".into(),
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
            ActionType::FreezeCampaign,
            ActionType::RequestRuntimePause,
            ActionType::RequestRuntimeResume,
            ActionType::RecordGateVerdict,
        ]),
    }
}

#[test]
fn rid_validation_enforces_content_addressed_and_plane_invariants() {
    let valid = Rid::new(ObjectType::CexDataView, hash('a')).expect("valid rid");
    assert_eq!(
        valid.as_str(),
        format!("ri.monday.data.cex_data_view.{}", hash('a'))
    );
    let parsed = Rid::parse(valid.as_str()).expect("roundtrip parse");
    assert_eq!(parsed, valid);

    // Content-addressed types must reject short / non-hex identities.
    assert!(Rid::new(ObjectType::CexDataView, "not-a-sha256").is_err());
    // Mismatched plane prefix must fail.
    assert!(Rid::parse(&format!("ri.monday.runtime.cex_data_view.{}", hash('a'))).is_err());
    // Mutable RID rejects path traversal or uppercase characters.
    assert!(Rid::new(ObjectType::RuntimeInstance, "binance:acct-1:inst_01").is_ok());
    assert!(Rid::new(ObjectType::RuntimeInstance, "../escape").is_err());
    assert!(Rid::new(ObjectType::RuntimeInstance, "BINANCE:UPPER").is_err());
}

#[test]
fn principal_clearance_enforces_hard_trust_domain_boundaries() {
    assert!(agent_clearance("alpha").validate().is_ok());

    // ResearchAgent MUST fail closed if configured with holdout, gov signing, or runtime control.
    for forbidden in [
        MandatoryMarking::DataSealedHoldout,
        MandatoryMarking::GovSigning,
        MandatoryMarking::RuntimeDeescalate,
        MandatoryMarking::RuntimeResume,
        MandatoryMarking::OpsRelease,
    ] {
        let mut bad = agent_clearance("alpha");
        bad.cleared_markings.0.insert(forbidden);
        assert!(
            bad.validate().is_err(),
            "ResearchAgent must reject forbidden marking {}",
            forbidden.as_str()
        );
        assert!(!bad.can_read(&MarkingSet::single(MandatoryMarking::DataDev)));
    }

    // ResearchAgent MUST fail closed if granted governance or ACO-distillation actions.
    let mut bad_action = agent_clearance("alpha");
    bad_action
        .allowed_actions
        .insert(ActionType::DistillExperienceRecord);
    assert!(bad_action.validate().is_err());

    // Sentinel may de-escalate (pause/cancel) but NEVER resume.
    let sentinel = PrincipalClearance {
        principal_id: "risk-sentinel".into(),
        tenant: "alpha".into(),
        role: PrincipalRole::Sentinel,
        cleared_markings: MarkingSet::from_iter_markings([
            MandatoryMarking::RuntimeObserve,
            MandatoryMarking::RuntimeDeescalate,
        ]),
        allowed_actions: BTreeSet::from([
            ActionType::RequestRuntimePause,
            ActionType::TriggerEmergencyCancel,
        ]),
    };
    assert!(sentinel.validate().is_ok());
    assert!(sentinel.can_apply_action(
        ActionType::RequestRuntimePause,
        &MarkingSet::single(MandatoryMarking::RuntimeObserve),
    ));
    assert!(!sentinel.can_apply_action(
        ActionType::RequestRuntimeResume,
        &MarkingSet::single(MandatoryMarking::RuntimeObserve),
    ));
}

#[test]
fn end_to_end_five_plane_lineage_and_holdout_marking_isolation() {
    let tenant = "tenant-alpha";
    let mut store = OntologyStore::new();

    // 1. Data Plane: Dev view + Sealed Holdout view
    let dev_view = make_published_view(Split::Train);
    let holdout_view = make_published_view(Split::Holdout);
    store
        .apply_batch(project_published_view(tenant, &dev_view, &hash('9'), 1000).unwrap())
        .unwrap();
    store
        .apply_batch(project_published_view(tenant, &holdout_view, &hash('9'), 1000).unwrap())
        .unwrap();

    // 2. Research Plane: Build, Experiment, Dev Run + Task, Holdout Run + Task, Session + Snapshots
    let build = make_build_artifact();
    let exp = make_experiment();
    store
        .upsert_object(project_build_artifact(tenant, &build, 1001).unwrap())
        .unwrap();
    store
        .upsert_object(project_experiment(tenant, &exp, 1002).unwrap())
        .unwrap();

    let dev_run = make_run(&exp, &build, &dev_view, 7);
    let holdout_run = make_run(&exp, &build, &holdout_view, 99);
    store
        .apply_batch(project_run(tenant, &dev_run, Split::Train, 1003).unwrap())
        .unwrap();
    store
        .apply_batch(project_run(tenant, &holdout_run, Split::Holdout, 1004).unwrap())
        .unwrap();

    let dev_task = make_task(&dev_run);
    let holdout_task = make_task(&holdout_run);
    store
        .apply_batch(project_task(tenant, &dev_task, Split::Train, 1, 1005).unwrap())
        .unwrap();
    store
        .apply_batch(project_task(tenant, &holdout_task, Split::Holdout, 1, 1006).unwrap())
        .unwrap();

    let session = Session {
        schema: 1,
        experiment_sha256: exp.id().unwrap(),
        provider: CodingAgent::CodexAppServer,
        provider_version: "0.159.2".into(),
        provider_thread_id: "thread-01".into(),
        provider_binary_sha256: hash('a'),
        capability_policy_receipt_sha256: hash('b'),
    };
    store
        .apply_batch(project_session(tenant, &session, 1007).unwrap())
        .unwrap();
    let snap1 = SessionSnapshot {
        session_sha256: session.id().unwrap(),
        parent_snapshot_sha256: None,
        code_commit: commit('a'),
        workspace_manifest_sha256: hash('c'),
        transcript_manifest_sha256: hash('d'),
        native_state_manifest_sha256: hash('e'),
    };
    store
        .apply_batch(project_session_snapshot(tenant, &snap1, 1008).unwrap())
        .unwrap();

    // 3. Governance + Runtime Twin + Operations objects
    let env_rid = Rid::new(ObjectType::DeploymentEnvelope, "dep-paper-001").unwrap();
    store
        .upsert_object(ObjectEnvelope {
            schema: SCHEMA_VERSION,
            rid: env_rid.clone(),
            object_type: ObjectType::DeploymentEnvelope,
            plane: Plane::Governance,
            tenant: tenant.into(),
            interfaces: BTreeSet::new(),
            markings: MarkingSet::single(MandatoryMarking::RuntimeObserve),
            content_sha256: Some(hash('f')),
            revision: 1,
            observed_at_ms: 1009,
            properties: json!({"mode": "paper", "signed": true}),
        })
        .unwrap();
    store
        .apply_batch(
            project_runtime_twin_instance(
                tenant,
                &RuntimeTwinSnapshot {
                    instance_id: "binance:paper-1:inst-01".into(),
                    deployment_envelope_id: Some("dep-paper-001".into()),
                    mode: "paper".into(),
                    state: "active".into(),
                    policy_hash: hash('1'),
                    revision: 1,
                    observed_at_ms: 1010,
                },
            )
            .unwrap(),
        )
        .unwrap();
    let gate_rid = Rid::new(ObjectType::GateVerdict, hash('8')).unwrap();
    store
        .upsert_object(ObjectEnvelope {
            schema: SCHEMA_VERSION,
            rid: gate_rid.clone(),
            object_type: ObjectType::GateVerdict,
            plane: Plane::Operations,
            tenant: tenant.into(),
            interfaces: BTreeSet::from([InterfaceKind::ContentAddressedArtifact]),
            markings: MarkingSet::single(MandatoryMarking::OpsRelease),
            content_sha256: Some(hash('8')),
            revision: 0,
            observed_at_ms: 1011,
            properties: json!({"verdict": "passed"}),
        })
        .unwrap();

    // All five planes are represented in the unified Ontology store.
    assert_eq!(store.all_planes_present().len(), 5);

    let agent = agent_clearance(tenant);
    let operator = operator_clearance(tenant);
    let other_tenant_op = operator_clearance("tenant-other");

    let exp_rid = Rid::new(ObjectType::Experiment, exp.id().unwrap()).unwrap();
    let holdout_manifest_sha = identity(&holdout_view).unwrap();
    assert_ne!(holdout_manifest_sha, holdout_view.spec.id().unwrap());
    let holdout_view_rid = Rid::new(ObjectType::CexDataView, holdout_manifest_sha).unwrap();
    let holdout_run_rid = Rid::new(ObjectType::ResearchRun, holdout_run.id().unwrap()).unwrap();
    let rt_rid = Rid::new(ObjectType::RuntimeInstance, "binance:paper-1:inst-01").unwrap();

    // Security check 1: ResearchAgent gets None on holdout / runtime / ops objects (no existence leak).
    assert!(store
        .get_object(&agent, &holdout_view_rid)
        .unwrap()
        .is_none());
    assert!(store
        .get_object(&agent, &holdout_run_rid)
        .unwrap()
        .is_none());
    assert!(store.get_object(&agent, &rt_rid).unwrap().is_none());
    assert!(store.get_object(&agent, &gate_rid).unwrap().is_none());

    // Security check 2: Cross-tenant isolation holds even for full-clearance HumanOperator.
    assert!(store
        .get_object(&other_tenant_op, &exp_rid)
        .unwrap()
        .is_none());
    assert!(store
        .search_objects(&other_tenant_op, &ObjectSearchFilter::default())
        .unwrap()
        .is_empty());

    // Security check 3: Bidirectional lineage trace from Experiment for ResearchAgent
    // returns dev objects ONLY and leaks ZERO holdout nodes or edges.
    let agent_graph = store
        .trace_full_lineage(&agent, &exp_rid, TraversalBounds::default())
        .unwrap();
    assert!(!agent_graph.truncated);
    assert!(agent_graph.objects.iter().all(|o| {
        !o.markings.contains(MandatoryMarking::DataSealedHoldout)
            && !o.markings.contains(MandatoryMarking::RuntimeObserve)
            && !o.markings.contains(MandatoryMarking::OpsRelease)
    }));
    assert!(agent_graph
        .links
        .iter()
        .all(|l| !l.markings.contains(MandatoryMarking::DataSealedHoldout)));
    assert!(agent_graph
        .objects
        .iter()
        .any(|o| o.object_type == ObjectType::ComputeTask && o.rid.identity() == dev_task.id));
    assert!(!agent_graph
        .objects
        .iter()
        .any(|o| o.rid == holdout_run_rid || o.rid == holdout_view_rid));

    // HumanOperator with full clearance sees BOTH dev & holdout lineage AND runtime twin TSP.
    let op_graph = store
        .trace_full_lineage(&operator, &exp_rid, TraversalBounds::default())
        .unwrap();
    assert!(op_graph.objects.iter().any(|o| o.rid == holdout_run_rid));
    assert!(op_graph.objects.iter().any(|o| o.rid == holdout_view_rid));

    let rt_ts = store.time_series_binding(&operator, &rt_rid).unwrap();
    assert!(rt_ts.is_some());
    assert!(store
        .time_series_binding(&agent, &rt_rid)
        .unwrap()
        .is_none());
    let dev_view_rid = Rid::new(ObjectType::CexDataView, identity(&dev_view).unwrap()).unwrap();
    let dev_view_ts = store
        .time_series_binding(&agent, &dev_view_rid)
        .unwrap()
        .expect("dev view ClickHouse time-series binding");
    assert_eq!(dev_view_ts.table_name, "research.prepared_features");
    assert_eq!(dev_view_ts.series_key, dev_view.prepared_id);

    // Interface search returns CexDataView filtered by markings.
    let agent_views = store
        .search_objects(
            &agent,
            &ObjectSearchFilter {
                interface: Some(InterfaceKind::DatasetView),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(agent_views.len(), 1);
    let op_views = store
        .search_objects(
            &operator,
            &ObjectSearchFilter {
                interface: Some(InterfaceKind::DatasetView),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(op_views.len(), 2);
}

#[test]
fn aco_experience_bank_rejects_holdout_and_unauthorized_writers() {
    let tenant = "tenant-alpha";
    let mut store = OntologyStore::new();

    let dev_eval_rid = Rid::new(ObjectType::EvaluationRecord, hash('a')).unwrap();
    let holdout_eval_rid = Rid::new(ObjectType::EvaluationRecord, hash('b')).unwrap();
    for (rid, marking) in [
        (&dev_eval_rid, MandatoryMarking::DataDev),
        (&holdout_eval_rid, MandatoryMarking::DataSealedHoldout),
    ] {
        store
            .upsert_object(ObjectEnvelope {
                schema: SCHEMA_VERSION,
                rid: rid.clone(),
                object_type: ObjectType::EvaluationRecord,
                plane: Plane::Research,
                tenant: tenant.into(),
                interfaces: BTreeSet::from([InterfaceKind::ContentAddressedArtifact]),
                markings: MarkingSet::single(marking),
                content_sha256: Some(rid.identity().to_string()),
                revision: 0,
                observed_at_ms: 2000,
                properties: json!({"trades": 0}),
            })
            .unwrap();
    }

    let valid_aco = ExperienceRecord {
        schema: SCHEMA_VERSION,
        market_family: "cex".into(),
        condition: "SOLUSDT 1Hz horizon=5s taker_fee=4bps".into(),
        action_taken: "shallow AST mutation over static top5".into(),
        outcome: "zero trades after cost floor".into(),
        failure_signature: Some("zero_trade_cost_floor".into()),
        source_evaluation_rid: dev_eval_rid.clone(),
        dataset_sha256: hash('c'),
        protocol_sha256: hash('d'),
        markings: MarkingSet::single(MandatoryMarking::DataDev),
    };

    let agent = agent_clearance(tenant);
    let verifier = verifier_clearance(tenant);

    // ResearchAgent cannot insert ACO records directly.
    assert!(store
        .record_experience(&agent, valid_aco.clone(), 2001)
        .is_err());

    // Distilling from a sealed holdout evaluation MUST fail closed.
    let mut holdout_source_aco = valid_aco.clone();
    holdout_source_aco.source_evaluation_rid = holdout_eval_rid;
    assert!(store
        .record_experience(&verifier, holdout_source_aco, 2002)
        .is_err());

    // Tagging an ACO record with DataSealedHoldout MUST fail schema validation.
    let mut tainted_aco = valid_aco.clone();
    tainted_aco.markings = MarkingSet::single(MandatoryMarking::DataSealedHoldout);
    assert!(tainted_aco.validate().is_err());

    // Valid post-verdict verifier distillation succeeds and is readable by ResearchAgent.
    let exp_rid = store.record_experience(&verifier, valid_aco, 2003).unwrap();
    assert_eq!(exp_rid.object_type(), ObjectType::ExperienceRecord);

    let hits = store
        .query_experience_bank(&agent, Some("cex"), Some("zero_trade_cost_floor"), 10)
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].source_evaluation_rid, dev_eval_rid);
}

#[test]
fn traversal_bounds_immutability_and_link_marking_superset_enforced() {
    assert!(TraversalBounds {
        max_depth: 5,
        max_nodes: 10
    }
    .validate()
    .is_err());
    assert!(TraversalBounds {
        max_depth: 2,
        max_nodes: 300
    }
    .validate()
    .is_err());

    let tenant = "tenant-alpha";
    let mut store = OntologyStore::new();
    let exp = make_experiment();
    let exp_obj = project_experiment(tenant, &exp, 100).unwrap();
    let exp_rid = exp_obj.rid.clone();
    store.upsert_object(exp_obj.clone()).unwrap();

    // Mutating markings on an immutable content-addressed object MUST fail.
    let mut mutated = exp_obj;
    mutated.markings = MarkingSet::single(MandatoryMarking::DataSealedHoldout);
    assert!(store.upsert_object(mutated).is_err());

    // Link markings MUST cover both source and target markings (no marking laundering).
    let holdout_run_rid = Rid::new(ObjectType::ResearchRun, hash('e')).unwrap();
    store
        .upsert_object(ObjectEnvelope {
            schema: SCHEMA_VERSION,
            rid: holdout_run_rid.clone(),
            object_type: ObjectType::ResearchRun,
            plane: Plane::Research,
            tenant: tenant.into(),
            interfaces: BTreeSet::from([InterfaceKind::ContentAddressedArtifact]),
            markings: MarkingSet::single(MandatoryMarking::DataSealedHoldout),
            content_sha256: Some(hash('e')),
            revision: 0,
            observed_at_ms: 101,
            properties: json!({"seed": 1}),
        })
        .unwrap();

    let laundered_link = LinkRecord {
        schema: SCHEMA_VERSION,
        from_rid: exp_rid,
        link_type: LinkType::Owns,
        to_rid: holdout_run_rid,
        tenant: tenant.into(),
        markings: MarkingSet::single(MandatoryMarking::DataDev),
        created_at_ms: 102,
    };
    assert!(store.upsert_link(laundered_link).is_err());
}

#[test]
fn multi_tenant_shared_artifacts_and_compute_task_monotonic_revision_enforced() {
    let mut store = OntologyStore::new();
    let shared_view = make_published_view(Split::Train);
    let shared_build = make_build_artifact();
    let exp = make_experiment();
    let run = make_run(&exp, &shared_build, &shared_view, 11);

    // Project the SAME shared PublishedView & BuildArtifact into TWO tenants independently.
    for tenant in ["tenant-a", "tenant-b"] {
        store
            .apply_batch(project_published_view(tenant, &shared_view, &hash('9'), 3000).unwrap())
            .unwrap();
        store
            .upsert_object(project_build_artifact(tenant, &shared_build, 3001).unwrap())
            .unwrap();
        store
            .upsert_object(project_experiment(tenant, &exp, 3002).unwrap())
            .unwrap();
        store
            .apply_batch(project_run(tenant, &run, Split::Train, 3003).unwrap())
            .unwrap();
    }

    let view_rid = Rid::new(ObjectType::CexDataView, identity(&shared_view).unwrap()).unwrap();
    let build_rid = Rid::new(ObjectType::BuildArtifact, shared_build.id().unwrap()).unwrap();

    // Both tenants can read their own projected shared artifacts without colliding.
    for tenant in ["tenant-a", "tenant-b"] {
        let agent = agent_clearance(tenant);
        assert!(store.get_object(&agent, &view_rid).unwrap().is_some());
        assert!(store.get_object(&agent, &build_rid).unwrap().is_some());
        let graph = store
            .trace_full_lineage(
                &agent,
                &build_rid,
                TraversalBounds {
                    max_depth: 2,
                    max_nodes: 1,
                },
            )
            .unwrap();
        assert_eq!(graph.objects.len(), 1);
        assert!(graph.truncated);
    }

    // ComputeTask must enforce monotonic revision so out-of-order replays cannot roll back state.
    let mut task_v2 = make_task(&run);
    task_v2.state = State::Succeeded;
    task_v2.attempt = 2;
    store
        .apply_batch(project_task("tenant-a", &task_v2, Split::Train, 2, 3010).unwrap())
        .unwrap();

    let mut stale_task_v1 = make_task(&run);
    stale_task_v1.state = State::Queued;
    stale_task_v1.attempt = 1;
    assert!(
        store
            .apply_batch(project_task("tenant-a", &stale_task_v1, Split::Train, 1, 3011).unwrap())
            .is_err(),
        "stale ComputeTask revision must be rejected"
    );

    // Same revision with identical payload is idempotent; conflicting payload at same revision fails.
    assert!(store
        .apply_batch(project_task("tenant-a", &task_v2, Split::Train, 2, 3012).unwrap())
        .is_ok());
    let mut conflicting_v2 = task_v2.clone();
    conflicting_v2.state = State::Failed;
    assert!(store
        .apply_batch(project_task("tenant-a", &conflicting_v2, Split::Train, 2, 3013).unwrap())
        .is_err());
}

#[cfg(feature = "control")]
#[test]
fn pg_migration_sql_preserves_additive_isolation_and_dev_only_aco_constraint() {
    let sql = hft_research_platform::ontology::pg::ONTOLOGY_PROJECTION_MIGRATION;
    assert!(sql.contains("CREATE SCHEMA IF NOT EXISTS ontology;"));
    assert!(sql.contains("CREATE TABLE IF NOT EXISTS ontology.objects"));
    assert!(sql.contains("PRIMARY KEY (tenant, rid)"));
    assert!(sql.contains("CREATE TABLE IF NOT EXISTS ontology.links"));
    assert!(sql.contains("FOREIGN KEY (tenant, from_rid) REFERENCES ontology.objects(tenant, rid)"));
    assert!(sql.contains("CREATE TABLE IF NOT EXISTS ontology.time_series_bindings"));
    assert!(sql.contains("CREATE TABLE IF NOT EXISTS ontology.experience_records"));
    assert!(sql.contains("CHECK (markings = ARRAY['M:DATA_DEV'])"));
    // Offline additive migration must NEVER touch research.* authority or existing tables.
    assert!(!sql.contains("ALTER TABLE research."));
    assert!(!sql.contains("UPDATE research."));
    assert!(!sql.contains("DELETE FROM research."));
}
