use hft_cex_research_input::data::{BlockRef, DataViewSpec, Exit, PublishedView, Split, Window};
use hft_research_platform::{
    ontology::{
        actions::{
            ActionEngine, ActionExecutionMode, ActionParams, ActionRequest, ActionStatus,
            ProposalStatus,
        },
        gateway::{
            dispatch_in_memory, OntologyCapability, OntologyFunction, OntologyMethod,
            OntologyToolRequest,
        },
        projection::{
            project_experiment, project_published_view, ObjectSearchFilter, OntologyStore,
            RuntimeTwinSnapshot,
        },
        schema::{
            ActionType, ExperienceRecord, InterfaceKind, MandatoryMarking, MarkingSet,
            ObjectEnvelope, ObjectType, Plane, PrincipalClearance, PrincipalRole, Rid,
            TraversalBounds, TraversalDirection, SCHEMA_VERSION,
        },
    },
    preparation::PREPARE_SQL,
    research::Experiment,
};
use hft_research_worker_contracts::{identity, sha256};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};

fn hash(c: char) -> String {
    c.to_string().repeat(64)
}

fn make_view(split: Split) -> PublishedView {
    PublishedView {
        prepared_id: hash('1'),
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

fn make_experiment() -> Experiment {
    Experiment {
        schema: 1,
        hypothesis: "OFI imbalance clears fee floor on 30s horizon".into(),
        parent_experiment_sha256: None,
        variant: BTreeMap::from([("horizon_s".into(), "30".into())]),
    }
}

fn research_agent(tenant: &str) -> PrincipalClearance {
    PrincipalClearance {
        principal_id: "codex-agent-1".into(),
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

fn verifier_principal(tenant: &str) -> PrincipalClearance {
    PrincipalClearance {
        principal_id: "verifier-1".into(),
        tenant: tenant.into(),
        role: PrincipalRole::DataVerifier,
        cleared_markings: MarkingSet::single(MandatoryMarking::DataDev),
        allowed_actions: BTreeSet::from([ActionType::DistillExperienceRecord]),
    }
}

fn twin_exporter(tenant: &str) -> PrincipalClearance {
    PrincipalClearance {
        principal_id: "hft-live-twin-exporter".into(),
        tenant: tenant.into(),
        role: PrincipalRole::RuntimeTwinExporter,
        cleared_markings: MarkingSet::single(MandatoryMarking::RuntimeObserve),
        allowed_actions: BTreeSet::from([ActionType::RecordRuntimeTwinSnapshot]),
    }
}

fn sentinel_principal(tenant: &str) -> PrincipalClearance {
    PrincipalClearance {
        principal_id: "risk-sentinel-1".into(),
        tenant: tenant.into(),
        role: PrincipalRole::Sentinel,
        cleared_markings: MarkingSet::from_iter_markings([
            MandatoryMarking::RuntimeObserve,
            MandatoryMarking::RuntimeDeescalate,
        ]),
        allowed_actions: BTreeSet::from([
            ActionType::RequestRuntimePause,
            ActionType::TriggerEmergencyCancel,
        ]),
    }
}

fn human_operator(tenant: &str) -> PrincipalClearance {
    PrincipalClearance {
        principal_id: "ops-human-1".into(),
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
            ActionType::RequestRuntimePause,
            ActionType::RequestRuntimeResume,
            ActionType::RecordGateVerdict,
            ActionType::RecordRuntimeTwinSnapshot,
        ]),
    }
}

#[test]
fn kinetic_actions_enforce_idempotency_fencing_and_pending_proposals() {
    let tenant = "tenant-alpha";
    let mut store = OntologyStore::new();
    let mut engine = ActionEngine::new();

    let dev_view = make_view(Split::Train);
    let holdout_view = make_view(Split::Holdout);
    let exp = make_experiment();
    store
        .apply_batch(project_published_view(tenant, &dev_view, &hash('9'), 1000).unwrap())
        .unwrap();
    store
        .apply_batch(project_published_view(tenant, &holdout_view, &hash('9'), 1000).unwrap())
        .unwrap();
    store
        .upsert_object(project_experiment(tenant, &exp, 1001).unwrap())
        .unwrap();

    let exp_rid = Rid::new(ObjectType::Experiment, exp.id().unwrap()).unwrap();
    let dev_view_rid = Rid::new(ObjectType::CexDataView, identity(&dev_view).unwrap()).unwrap();
    let holdout_view_rid =
        Rid::new(ObjectType::CexDataView, identity(&holdout_view).unwrap()).unwrap();

    let agent = research_agent(tenant);

    // 1. Proposing a freeze against a holdout view fails closed without leaking existence.
    let bad_req = ActionRequest {
        schema: SCHEMA_VERSION,
        idempotency_key: "prop-holdout-1".into(),
        expected_revisions: BTreeMap::new(),
        params: ActionParams::ProposeCampaignFreeze {
            campaign_id: "camp-holdout".into(),
            experiment_rid: exp_rid.clone(),
            data_view_rid: holdout_view_rid,
            budget_trials: 16,
            rationale: "attempt to touch holdout".into(),
        },
    };
    let verdict = engine.validate_action(&store, &agent, &bad_req);
    assert!(!verdict.valid);
    assert_eq!(
        verdict.rejection_reason.as_deref(),
        Some("target object missing or unauthorized")
    );
    assert!(engine
        .apply_action(&mut store, &agent, &bad_req, 1010)
        .is_err());

    // 2. Valid dev proposal dry-run creates zero side effects, then apply records PendingProposal.
    let good_req = ActionRequest {
        schema: SCHEMA_VERSION,
        idempotency_key: "prop-dev-1".into(),
        expected_revisions: BTreeMap::from([(exp_rid.clone(), 0)]),
        params: ActionParams::ProposeCampaignFreeze {
            campaign_id: "camp-dev-01".into(),
            experiment_rid: exp_rid.clone(),
            data_view_rid: dev_view_rid.clone(),
            budget_trials: 32,
            rationale: "30s lagged OFI ablation".into(),
        },
    };
    let ok_verdict = engine.validate_action(&store, &agent, &good_req);
    assert!(ok_verdict.valid);
    assert_eq!(ok_verdict.mode, ActionExecutionMode::PendingApproval);
    assert!(engine
        .list_pending_proposals(&store, &agent)
        .unwrap()
        .is_empty());

    let audit = engine
        .apply_action(&mut store, &agent, &good_req, 1020)
        .unwrap();
    assert_eq!(audit.status, ActionStatus::PendingApproval);
    let proposals = engine.list_pending_proposals(&store, &agent).unwrap();
    assert_eq!(proposals.len(), 1);
    assert_eq!(proposals[0].status, ProposalStatus::Pending);

    // 3. Idempotent replay returns exact same audit; conflicting params fail closed.
    let replayed = engine
        .apply_action(&mut store, &agent, &good_req, 1025)
        .unwrap();
    assert_eq!(replayed, audit);

    let mut conflicting = good_req.clone();
    conflicting.params = ActionParams::ProposeCampaignFreeze {
        campaign_id: "camp-dev-01".into(),
        experiment_rid: exp_rid,
        data_view_rid: dev_view_rid,
        budget_trials: 99,
        rationale: "tampered budget on same idempotency key".into(),
    };
    assert!(engine
        .apply_action(&mut store, &agent, &conflicting, 1026)
        .is_err());

    // 4. Revoked principal cannot replay prior idempotency key.
    let mut revoked_agent = agent.clone();
    revoked_agent
        .allowed_actions
        .remove(&ActionType::ProposeCampaignFreeze);
    assert!(engine
        .apply_action(&mut store, &revoked_agent, &good_req, 1030)
        .is_err());

    // 5. Optimistic revision fencing + legitimate retry after state transition.
    let exporter = twin_exporter(tenant);
    let snap1 = ActionRequest {
        schema: SCHEMA_VERSION,
        idempotency_key: "twin-snap-1".into(),
        expected_revisions: BTreeMap::new(),
        params: ActionParams::RecordRuntimeTwinSnapshot {
            snapshot: RuntimeTwinSnapshot {
                instance_id: "binance:paper-1:inst-01".into(),
                deployment_envelope_id: None,
                mode: "paper".into(),
                state: "active".into(),
                policy_hash: hash('a'),
                revision: 1,
                observed_at_ms: 2000,
            },
        },
    };
    let a1 = engine
        .apply_action(&mut store, &exporter, &snap1, 2000)
        .unwrap();
    assert_eq!(a1.status, ActionStatus::Settled);
    let rt_rid = Rid::new(ObjectType::RuntimeInstance, "binance:paper-1:inst-01").unwrap();

    // Update revision 1 -> 2 fenced on expected_revisions { rt_rid: 1 }.
    let snap2 = ActionRequest {
        schema: SCHEMA_VERSION,
        idempotency_key: "twin-snap-2".into(),
        expected_revisions: BTreeMap::from([(rt_rid.clone(), 1)]),
        params: ActionParams::RecordRuntimeTwinSnapshot {
            snapshot: RuntimeTwinSnapshot {
                instance_id: "binance:paper-1:inst-01".into(),
                deployment_envelope_id: None,
                mode: "paper".into(),
                state: "paused".into(),
                policy_hash: hash('a'),
                revision: 2,
                observed_at_ms: 2005,
            },
        },
    };
    let a2 = engine
        .apply_action(&mut store, &exporter, &snap2, 2005)
        .unwrap();
    // Legitimate retry of snap2 after rt_rid moved to revision 2 MUST succeed idempotently.
    let a2_retry = engine
        .apply_action(&mut store, &exporter, &snap2, 2006)
        .unwrap();
    assert_eq!(a2_retry, a2);

    // New action with stale fence (expected 1 when actual is 2) MUST fail closed.
    let mut stale_fence = snap2;
    stale_fence.idempotency_key = "twin-snap-3".into();
    assert!(engine
        .apply_action(&mut store, &exporter, &stale_fence, 2007)
        .is_err());
}

#[test]
fn runtime_control_and_ops_actions_enforce_strict_role_separation() {
    let tenant = "tenant-alpha";
    let mut store = OntologyStore::new();
    let mut engine = ActionEngine::new();

    let exporter = twin_exporter(tenant);
    let sentinel = sentinel_principal(tenant);
    let human = human_operator(tenant);
    let agent = research_agent(tenant);

    // Seed RuntimeInstance and ReleaseUnit.
    engine
        .apply_action(
            &mut store,
            &exporter,
            &ActionRequest {
                schema: SCHEMA_VERSION,
                idempotency_key: "twin-init".into(),
                expected_revisions: BTreeMap::new(),
                params: ActionParams::RecordRuntimeTwinSnapshot {
                    snapshot: RuntimeTwinSnapshot {
                        instance_id: "binance:shadow-1:inst-02".into(),
                        deployment_envelope_id: None,
                        mode: "shadow".into(),
                        state: "active".into(),
                        policy_hash: hash('b'),
                        revision: 1,
                        observed_at_ms: 3000,
                    },
                },
            },
            3000,
        )
        .unwrap();
    let rt_rid = Rid::new(ObjectType::RuntimeInstance, "binance:shadow-1:inst-02").unwrap();

    let rel_rid = Rid::new(ObjectType::ReleaseUnit, hash('c')).unwrap();
    store
        .upsert_object(ObjectEnvelope {
            schema: SCHEMA_VERSION,
            rid: rel_rid.clone(),
            object_type: ObjectType::ReleaseUnit,
            plane: Plane::Operations,
            tenant: tenant.into(),
            interfaces: BTreeSet::from([InterfaceKind::ContentAddressedArtifact]),
            markings: MarkingSet::single(MandatoryMarking::OpsRelease),
            content_sha256: Some(hash('c')),
            revision: 0,
            observed_at_ms: 3001,
            properties: json!({"oci_digest": hash('c')}),
        })
        .unwrap();

    // Sentinel can pause, NEVER resume.
    let pause_req = ActionRequest {
        schema: SCHEMA_VERSION,
        idempotency_key: "pause-01".into(),
        expected_revisions: BTreeMap::from([(rt_rid.clone(), 1)]),
        params: ActionParams::RequestRuntimePause {
            runtime_instance_rid: rt_rid.clone(),
            reason: "reconciliation drift detected".into(),
        },
    };
    let pause_audit = engine
        .apply_action(&mut store, &sentinel, &pause_req, 3010)
        .unwrap();
    assert_eq!(pause_audit.status, ActionStatus::Reserved);

    let resume_req = ActionRequest {
        schema: SCHEMA_VERSION,
        idempotency_key: "resume-01".into(),
        expected_revisions: BTreeMap::from([(rt_rid.clone(), 1)]),
        params: ActionParams::RequestRuntimeResume {
            runtime_instance_rid: rt_rid.clone(),
            approval_receipt_sha256: hash('d'),
            reason: "dual-signed post-incident resume".into(),
        },
    };
    assert!(engine
        .apply_action(&mut store, &sentinel, &resume_req, 3011)
        .is_err());
    assert!(engine
        .apply_action(&mut store, &agent, &resume_req, 3012)
        .is_err());
    let resume_audit = engine
        .apply_action(&mut store, &human, &resume_req, 3013)
        .unwrap();
    assert_eq!(resume_audit.status, ActionStatus::Reserved);

    // HumanOperator records GateVerdict; ResearchAgent cannot read Ops/Runtime audits.
    let gate_req = ActionRequest {
        schema: SCHEMA_VERSION,
        idempotency_key: "gate-01".into(),
        expected_revisions: BTreeMap::new(),
        params: ActionParams::RecordGateVerdict {
            release_unit_rid: rel_rid,
            gate_verdict_sha256: hash('e'),
            passed: true,
            summary: "shadow soak gate passed".into(),
        },
    };
    let gate_audit = engine
        .apply_action(&mut store, &human, &gate_req, 3020)
        .unwrap();
    assert_eq!(gate_audit.status, ActionStatus::Settled);

    // HumanOperator proposes promotion against a sealed-holdout EvaluationRecord;
    // ResearchAgent MUST NOT see this audit or proposal (effective target marking redaction).
    let cand_rid = Rid::new(ObjectType::Candidate, hash('1')).unwrap();
    let holdout_eval_rid = Rid::new(ObjectType::EvaluationRecord, hash('2')).unwrap();
    store
        .upsert_object(ObjectEnvelope {
            schema: SCHEMA_VERSION,
            rid: cand_rid.clone(),
            object_type: ObjectType::Candidate,
            plane: Plane::Research,
            tenant: tenant.into(),
            interfaces: BTreeSet::from([InterfaceKind::ContentAddressedArtifact]),
            markings: MarkingSet::single(MandatoryMarking::DataDev),
            content_sha256: Some(hash('1')),
            revision: 0,
            observed_at_ms: 3021,
            properties: json!({"formula": "ofi_lag60s"}),
        })
        .unwrap();
    store
        .upsert_object(ObjectEnvelope {
            schema: SCHEMA_VERSION,
            rid: holdout_eval_rid.clone(),
            object_type: ObjectType::EvaluationRecord,
            plane: Plane::Research,
            tenant: tenant.into(),
            interfaces: BTreeSet::from([InterfaceKind::ContentAddressedArtifact]),
            markings: MarkingSet::single(MandatoryMarking::DataSealedHoldout),
            content_sha256: Some(hash('2')),
            revision: 0,
            observed_at_ms: 3022,
            properties: json!({"sealed_net_sharpe": 2.1}),
        })
        .unwrap();
    let holdout_promo = engine
        .apply_action(
            &mut store,
            &human,
            &ActionRequest {
                schema: SCHEMA_VERSION,
                idempotency_key: "promo-holdout-01".into(),
                expected_revisions: BTreeMap::new(),
                params: ActionParams::ProposePromotion {
                    candidate_rid: cand_rid,
                    evaluation_rid: holdout_eval_rid.clone(),
                    rationale: "sealed holdout sharpe 2.1 passes final gate".into(),
                },
            },
            3023,
        )
        .unwrap();
    assert!(holdout_promo
        .markings
        .contains(MandatoryMarking::DataSealedHoldout));

    // ResearchAgent's audit & proposal views exclude Ops, Runtime, AND holdout-targeted actions.
    assert!(engine.list_audits(&store, &agent).unwrap().is_empty());
    assert!(engine
        .list_pending_proposals(&store, &agent)
        .unwrap()
        .is_empty());
    assert!(engine.list_audits(&store, &human).unwrap().len() >= 4);
    assert_eq!(
        engine.list_pending_proposals(&store, &human).unwrap().len(),
        1
    );

    // 1. Sealed-fenced ACO distillation MUST be rejected even when source evaluation is M:DATA_DEV.
    let dev_eval_rid = Rid::new(ObjectType::EvaluationRecord, hash('3')).unwrap();
    store
        .upsert_object(ObjectEnvelope {
            schema: SCHEMA_VERSION,
            rid: dev_eval_rid.clone(),
            object_type: ObjectType::EvaluationRecord,
            plane: Plane::Research,
            tenant: tenant.into(),
            interfaces: BTreeSet::from([InterfaceKind::ContentAddressedArtifact]),
            markings: MarkingSet::single(MandatoryMarking::DataDev),
            content_sha256: Some(hash('3')),
            revision: 0,
            observed_at_ms: 3024,
            properties: json!({"dev_net_sharpe": 0.4}),
        })
        .unwrap();
    let sealed_verifier = PrincipalClearance {
        principal_id: "verifier-sealed-1".into(),
        tenant: tenant.into(),
        role: PrincipalRole::DataVerifier,
        cleared_markings: MarkingSet::from_iter_markings([
            MandatoryMarking::DataDev,
            MandatoryMarking::DataSealedHoldout,
        ]),
        allowed_actions: BTreeSet::from([ActionType::DistillExperienceRecord]),
    };
    let tainted_distill_req = ActionRequest {
        schema: SCHEMA_VERSION,
        idempotency_key: "aco-tainted-fence-01".into(),
        expected_revisions: BTreeMap::from([(holdout_eval_rid.clone(), 0)]),
        params: ActionParams::DistillExperienceRecord {
            record: ExperienceRecord {
                schema: SCHEMA_VERSION,
                market_family: "cex".into(),
                condition: "dev eval with sealed fence".into(),
                action_taken: "candidate-a".into(),
                outcome: "sealed sharpe 2.1 leaked in text".into(),
                failure_signature: None,
                source_evaluation_rid: dev_eval_rid,
                dataset_sha256: hash('a'),
                protocol_sha256: hash('b'),
                markings: MarkingSet::single(MandatoryMarking::DataDev),
            },
        },
    };
    assert!(
        !engine
            .validate_action(&store, &sealed_verifier, &tainted_distill_req)
            .valid
    );
    assert!(engine
        .apply_action(&mut store, &sealed_verifier, &tainted_distill_req, 3025)
        .is_err());
    assert!(store
        .query_experience_bank(&agent, Some("cex"), None, 10)
        .unwrap()
        .is_empty());

    // 2. RecordGateVerdict on a M:DATA_DEV BuildArtifact fenced on a sealed object MUST propagate
    //    the full effective MarkingSet (including M:DATA_SEALED_HOLDOUT) onto GateVerdict + link.
    let build_rid = Rid::new(ObjectType::BuildArtifact, hash('4')).unwrap();
    store
        .upsert_object(ObjectEnvelope {
            schema: SCHEMA_VERSION,
            rid: build_rid.clone(),
            object_type: ObjectType::BuildArtifact,
            plane: Plane::Research,
            tenant: tenant.into(),
            interfaces: BTreeSet::from([InterfaceKind::ContentAddressedArtifact]),
            markings: MarkingSet::single(MandatoryMarking::DataDev),
            content_sha256: Some(hash('4')),
            revision: 0,
            observed_at_ms: 3026,
            properties: json!({"git_sha": hash('4')}),
        })
        .unwrap();
    let sealed_gate_sha = hash('5');
    let sealed_gate_rid = Rid::new(ObjectType::GateVerdict, &sealed_gate_sha).unwrap();
    let sealed_gate_audit = engine
        .apply_action(
            &mut store,
            &human,
            &ActionRequest {
                schema: SCHEMA_VERSION,
                idempotency_key: "gate-sealed-fence-01".into(),
                expected_revisions: BTreeMap::from([(holdout_eval_rid.clone(), 0)]),
                params: ActionParams::RecordGateVerdict {
                    release_unit_rid: build_rid.clone(),
                    gate_verdict_sha256: sealed_gate_sha,
                    passed: true,
                    summary: "passed with sealed holdout sharpe 2.1".into(),
                },
            },
            3027,
        )
        .unwrap();
    assert!(sealed_gate_audit
        .markings
        .contains(MandatoryMarking::DataSealedHoldout));

    let dev_ops_reader = PrincipalClearance {
        principal_id: "ops-dev-only-1".into(),
        tenant: tenant.into(),
        role: PrincipalRole::HumanOperator,
        cleared_markings: MarkingSet::from_iter_markings([
            MandatoryMarking::DataDev,
            MandatoryMarking::OpsRelease,
        ]),
        allowed_actions: BTreeSet::new(),
    };
    assert!(store
        .get_object(&dev_ops_reader, &sealed_gate_rid)
        .unwrap()
        .is_none());
    let dev_ops_gate_search = store
        .search_objects(
            &dev_ops_reader,
            &ObjectSearchFilter {
                object_type: Some(ObjectType::GateVerdict),
                plane: None,
                interface: None,
                limit: Some(20),
            },
        )
        .unwrap();
    assert!(dev_ops_gate_search.iter().all(|o| o.rid != sealed_gate_rid));
    let dev_ops_links = store
        .traverse_links(
            &dev_ops_reader,
            &build_rid,
            TraversalDirection::Outbound,
            TraversalBounds::default(),
        )
        .unwrap();
    assert!(dev_ops_links.links.is_empty());
    assert!(store
        .get_object(&human, &sealed_gate_rid)
        .unwrap()
        .is_some());

    // 3. RecordRuntimeTwinSnapshot fenced on a sealed object propagates effective markings too.
    let sealed_twin_audit = engine
        .apply_action(
            &mut store,
            &human,
            &ActionRequest {
                schema: SCHEMA_VERSION,
                idempotency_key: "twin-sealed-fence-01".into(),
                expected_revisions: BTreeMap::from([(holdout_eval_rid, 0)]),
                params: ActionParams::RecordRuntimeTwinSnapshot {
                    snapshot: RuntimeTwinSnapshot {
                        instance_id: "binance:shadow-1:sealed-fenced".into(),
                        deployment_envelope_id: None,
                        mode: "shadow".into(),
                        state: "active".into(),
                        policy_hash: hash('6'),
                        revision: 1,
                        observed_at_ms: 3028,
                    },
                },
            },
            3028,
        )
        .unwrap();
    assert!(sealed_twin_audit
        .markings
        .contains(MandatoryMarking::DataSealedHoldout));
    let sealed_twin_rid = Rid::new(
        ObjectType::RuntimeInstance,
        "binance:shadow-1:sealed-fenced",
    )
    .unwrap();
    assert!(store
        .get_object(&exporter, &sealed_twin_rid)
        .unwrap()
        .is_none());
    assert!(store
        .get_object(&human, &sealed_twin_rid)
        .unwrap()
        .is_some());
}

#[test]
fn ontology_agent_gateway_end_to_end_closed_loop_and_marking_trimming() {
    let tenant = "tenant-alpha";
    let mut store = OntologyStore::new();
    let mut engine = ActionEngine::new();

    // Seed Data, Research, ACO Experience, and Runtime Twin.
    let dev_view = make_view(Split::Train);
    let holdout_view = make_view(Split::Holdout);
    let exp = make_experiment();
    store
        .apply_batch(project_published_view(tenant, &dev_view, &hash('9'), 4000).unwrap())
        .unwrap();
    store
        .apply_batch(project_published_view(tenant, &holdout_view, &hash('9'), 4000).unwrap())
        .unwrap();
    store
        .upsert_object(project_experiment(tenant, &exp, 4001).unwrap())
        .unwrap();

    let eval_rid = Rid::new(ObjectType::EvaluationRecord, hash('f')).unwrap();
    store
        .upsert_object(ObjectEnvelope {
            schema: SCHEMA_VERSION,
            rid: eval_rid.clone(),
            object_type: ObjectType::EvaluationRecord,
            plane: Plane::Research,
            tenant: tenant.into(),
            interfaces: BTreeSet::from([InterfaceKind::ContentAddressedArtifact]),
            markings: MarkingSet::single(MandatoryMarking::DataDev),
            content_sha256: Some(hash('f')),
            revision: 0,
            observed_at_ms: 4002,
            properties: json!({"net_sharpe": -0.3}),
        })
        .unwrap();

    // Verifier distills an ACO ExperienceRecord via Kinetic Action.
    let verifier = verifier_principal(tenant);
    engine
        .apply_action(
            &mut store,
            &verifier,
            &ActionRequest {
                schema: SCHEMA_VERSION,
                idempotency_key: "aco-1".into(),
                expected_revisions: BTreeMap::new(),
                params: ActionParams::DistillExperienceRecord {
                    record: ExperienceRecord {
                        schema: SCHEMA_VERSION,
                        market_family: "cex".into(),
                        condition: "SOLUSDT 5s horizon".into(),
                        action_taken: "static snapshot AST".into(),
                        outcome: "zero net trades".into(),
                        failure_signature: Some("zero_trade_cost_floor".into()),
                        source_evaluation_rid: eval_rid,
                        dataset_sha256: hash('a'),
                        protocol_sha256: hash('b'),
                        markings: MarkingSet::single(MandatoryMarking::DataDev),
                    },
                },
            },
            4003,
        )
        .unwrap();

    // Exporter writes a RuntimeInstance twin.
    engine
        .apply_action(
            &mut store,
            &twin_exporter(tenant),
            &ActionRequest {
                schema: SCHEMA_VERSION,
                idempotency_key: "twin-gw-1".into(),
                expected_revisions: BTreeMap::new(),
                params: ActionParams::RecordRuntimeTwinSnapshot {
                    snapshot: RuntimeTwinSnapshot {
                        instance_id: "binance:paper-1:inst-gw".into(),
                        deployment_envelope_id: None,
                        mode: "paper".into(),
                        state: "active".into(),
                        policy_hash: hash('7'),
                        revision: 1,
                        observed_at_ms: 4004,
                    },
                },
            },
            4004,
        )
        .unwrap();

    let agent_cap = OntologyCapability {
        token_sha256: sha256(b"agent-token-012345678901234567890123"),
        not_before_ms: 4000,
        expires_ms: 10_000,
        clearance: research_agent(tenant),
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
        token_sha256: sha256(b"human-token-012345678901234567890123"),
        not_before_ms: 4000,
        expires_ms: 10_000,
        clearance: human_operator(tenant),
        allowed_methods: BTreeSet::from([
            OntologyMethod::SchemaDescribe,
            OntologyMethod::FunctionCall,
        ]),
    };

    // 1. Schema describe trims out Runtime/Operations/Governance types for ResearchAgent.
    let schema = dispatch_in_memory(
        &mut store,
        &mut engine,
        &agent_cap,
        OntologyToolRequest::SchemaDescribe,
        5000,
    )
    .unwrap();
    let obj_types = schema["object_types"].as_array().unwrap();
    assert!(obj_types
        .iter()
        .all(|t| { matches!(t["plane"].as_str(), Some("data") | Some("research")) }));

    // 2. Agent queries ACO experience bank via FunctionCall.
    let aco_resp = dispatch_in_memory(
        &mut store,
        &mut engine,
        &agent_cap,
        OntologyToolRequest::FunctionCall {
            function: OntologyFunction::QueryExperienceBank {
                market_family: Some("cex".into()),
                failure_signature: Some("zero_trade_cost_floor".into()),
                limit: Some(10),
            },
        },
        5001,
    )
    .unwrap();
    assert_eq!(aco_resp["experiences"].as_array().unwrap().len(), 1);

    // 3. Agent calling SummarizeRuntimeTwin receives null (no existence leak),
    // while HumanOperator with M:RUNTIME_OBSERVE receives the full twin + TSP.
    let rt_rid = Rid::new(ObjectType::RuntimeInstance, "binance:paper-1:inst-gw").unwrap();
    let agent_rt = dispatch_in_memory(
        &mut store,
        &mut engine,
        &agent_cap,
        OntologyToolRequest::FunctionCall {
            function: OntologyFunction::SummarizeRuntimeTwin {
                runtime_instance_rid: rt_rid.clone(),
            },
        },
        5002,
    )
    .unwrap();
    assert!(agent_rt["runtime_twin"].is_null());

    let human_rt = dispatch_in_memory(
        &mut store,
        &mut engine,
        &human_cap,
        OntologyToolRequest::FunctionCall {
            function: OntologyFunction::SummarizeRuntimeTwin {
                runtime_instance_rid: rt_rid,
            },
        },
        5003,
    )
    .unwrap();
    assert!(human_rt["runtime_twin"]["instance"].is_object());
    assert!(human_rt["runtime_twin"]["time_series"].is_object());

    // 4. Agent searches DatasetView (sees only dev view), traverses links, validates & applies proposal.
    let views = dispatch_in_memory(
        &mut store,
        &mut engine,
        &agent_cap,
        OntologyToolRequest::ObjectSearch {
            filter: ObjectSearchFilter {
                interface: Some(InterfaceKind::DatasetView),
                ..Default::default()
            },
        },
        5004,
    )
    .unwrap();
    assert_eq!(views["objects"].as_array().unwrap().len(), 1);

    let dev_view_rid = Rid::new(ObjectType::CexDataView, identity(&dev_view).unwrap()).unwrap();
    let exp_rid = Rid::new(ObjectType::Experiment, exp.id().unwrap()).unwrap();
    let traversal = dispatch_in_memory(
        &mut store,
        &mut engine,
        &agent_cap,
        OntologyToolRequest::LinkTraverse {
            start_rid: dev_view_rid.clone(),
            direction: TraversalDirection::Inbound,
            bounds: TraversalBounds::default(),
        },
        5005,
    )
    .unwrap();
    assert_eq!(traversal["objects"].as_array().unwrap().len(), 2);

    let prop_req = ActionRequest {
        schema: SCHEMA_VERSION,
        idempotency_key: "gw-prop-1".into(),
        expected_revisions: BTreeMap::new(),
        params: ActionParams::ProposeCampaignFreeze {
            campaign_id: "camp-gw-01".into(),
            experiment_rid: exp_rid,
            data_view_rid: dev_view_rid,
            budget_trials: 24,
            rationale: "follow-up after zero_trade_cost_floor".into(),
        },
    };
    let applied = dispatch_in_memory(
        &mut store,
        &mut engine,
        &agent_cap,
        OntologyToolRequest::ActionApply { request: prop_req },
        5006,
    )
    .unwrap();
    assert_eq!(applied["status"], "pending_approval");

    let pending = dispatch_in_memory(
        &mut store,
        &mut engine,
        &agent_cap,
        OntologyToolRequest::FunctionCall {
            function: OntologyFunction::ListPendingProposals,
        },
        5007,
    )
    .unwrap();
    assert_eq!(pending["proposals"].as_array().unwrap().len(), 1);

    // 5. Expired capability fails closed.
    assert!(dispatch_in_memory(
        &mut store,
        &mut engine,
        &agent_cap,
        OntologyToolRequest::SchemaDescribe,
        10_000,
    )
    .is_err());
}

#[cfg(feature = "control")]
#[test]
fn ontology_gateway_http_broker_capability_and_actions_sql_contract() -> anyhow::Result<()> {
    use axum::http::HeaderMap;
    use hft_research_platform::ontology::{
        gateway::{authorize_http, OntologyGatewayConfig},
        pg::ONTOLOGY_ACTIONS_MIGRATION,
    };
    use std::os::unix::fs::PermissionsExt;

    // 1. Verify offline additive SQL contract for Phase 3 actions & proposals.
    assert!(
        ONTOLOGY_ACTIONS_MIGRATION.contains("CREATE TABLE IF NOT EXISTS ontology.action_audits")
    );
    assert!(ONTOLOGY_ACTIONS_MIGRATION
        .contains("CREATE TABLE IF NOT EXISTS ontology.pending_proposals"));
    assert!(ONTOLOGY_ACTIONS_MIGRATION.contains("UNIQUE (tenant, action_type, idempotency_key)"));
    assert!(!ONTOLOGY_ACTIONS_MIGRATION.contains("ALTER TABLE research."));
    assert!(!ONTOLOGY_ACTIONS_MIGRATION.contains("UPDATE research."));

    // 2. Verify private broker capability file enforcement (permissions, TTL, revocation, symlink).
    let temp = tempfile::tempdir()?;
    let parent = temp.path().canonicalize()?;
    std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o700))?;
    let cap_path = parent.join("ontology-capabilities.json");

    let token = "ontology-bearer-token-0123456789abcdef";
    let cap = OntologyCapability {
        token_sha256: sha256(token.as_bytes()),
        not_before_ms: 1000,
        expires_ms: 2000,
        clearance: research_agent("tenant-alpha"),
        allowed_methods: BTreeSet::from([OntologyMethod::SchemaDescribe]),
    };
    std::fs::write(&cap_path, serde_json::to_vec(&vec![cap])?)?;
    std::fs::set_permissions(&cap_path, std::fs::Permissions::from_mode(0o600))?;

    let config = OntologyGatewayConfig {
        bind: "127.0.0.1:8089".into(),
        capabilities_file: cap_path.clone(),
    };
    config.validate()?;

    // Non-loopback bind MUST fail closed.
    assert!(OntologyGatewayConfig {
        bind: "0.0.0.0:8089".into(),
        capabilities_file: cap_path.clone(),
    }
    .validate()
    .is_err());

    let mut headers = HeaderMap::new();
    headers.insert("Authorization", format!("Bearer {token}").parse()?);

    assert!(authorize_http(
        &config,
        &headers,
        &OntologyToolRequest::SchemaDescribe,
        1500
    )
    .is_ok());
    // Out-of-window fails closed.
    assert!(authorize_http(&config, &headers, &OntologyToolRequest::SchemaDescribe, 999).is_err());
    assert!(authorize_http(
        &config,
        &headers,
        &OntologyToolRequest::SchemaDescribe,
        2000
    )
    .is_err());
    // Ungranted method fails closed.
    assert!(authorize_http(
        &config,
        &headers,
        &OntologyToolRequest::ObjectSearch {
            filter: ObjectSearchFilter::default()
        },
        1500
    )
    .is_err());

    // Symlink capability file MUST fail closed (O_NOFOLLOW).
    let target = parent.join("other.json");
    std::fs::write(&target, b"[]")?;
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600))?;
    std::fs::remove_file(&cap_path)?;
    std::os::unix::fs::symlink(&target, &cap_path)?;
    assert!(authorize_http(
        &config,
        &headers,
        &OntologyToolRequest::SchemaDescribe,
        1500
    )
    .is_err());

    // 3. Verify OntologyClient endpoint/token validation and ServiceConfig wiring compatibility.
    use hft_research_platform::ontology::gateway::OntologyClient;
    assert!(OntologyClient::new("http://127.0.0.1:8089/ontology", token.into()).is_ok());
    assert!(OntologyClient::new("http://[::1]:8089/ontology", token.into()).is_ok());
    assert!(OntologyClient::new("https://ontology.internal/ontology", token.into()).is_ok());
    // Non-loopback HTTP, wrong path, query/fragment, and short tokens MUST fail closed.
    assert!(OntologyClient::new("http://10.0.0.5:8089/ontology", token.into()).is_err());
    assert!(OntologyClient::new("http://127.0.0.1:8089/research", token.into()).is_err());
    assert!(OntologyClient::new("http://127.0.0.1:8089/ontology?x=1", token.into()).is_err());
    assert!(OntologyClient::new("http://127.0.0.1:8089/ontology", "short".into()).is_err());

    let base_service_cfg = json!({
        "owner": "orchestrator-1",
        "cluster": "ack-dev",
        "kubernetes_endpoint": "https://k8s.local",
        "kubernetes_ca_file": "/etc/monday/ca.crt",
        "kubernetes_token_file": "/etc/monday/token",
        "artifact_gateway": "https://artifacts.local/",
        "artifact_token_file": "/etc/monday/artifact.token",
        "build_oss": {
            "bucket": "monday-builds",
            "region": "cn-hongkong",
            "endpoint": "https://oss-cn-hongkong-internal.aliyuncs.com"
        },
        "build_oss_session_file": "/etc/monday/oss-session.json",
        "lease_ms": 120000,
        "agent_api": {
            "bind": "127.0.0.1:8081",
            "capabilities_file": "/etc/monday/agent-caps.json"
        }
    });
    let parsed_without_gw: hft_research_platform::service::ServiceConfig =
        serde_json::from_value(base_service_cfg.clone())?;
    assert!(parsed_without_gw.ontology_gateway.is_none());

    let mut cfg_with_gw = base_service_cfg;
    cfg_with_gw["ontology_gateway"] = json!({
        "bind": "127.0.0.1:8082",
        "capabilities_file": cap_path
    });
    let parsed_with_gw: hft_research_platform::service::ServiceConfig =
        serde_json::from_value(cfg_with_gw)?;
    assert!(parsed_with_gw.ontology_gateway.is_some());

    Ok(())
}
