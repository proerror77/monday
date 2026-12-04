use super::*;
use crate::{
    data_mission, governance, mission, mission_campaign, mission_dispatch, mission_metrics,
};
use alpha_store::AlphaStore;
use clap::{Parser, Subcommand};
use hft_cex_research_input::preparation::{verify_prepared_inputs, PreparationArgs};

#[derive(Debug, Parser)]
#[command(
    name = "alpha-harness",
    version = BUILD_SOURCE_REVISION,
    about = "Governed CEX Campaign research control plane"
)]
pub struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    Mission {
        #[command(subcommand)]
        command: MissionCommand,
    },
    Data {
        #[command(subcommand)]
        command: DataCommand,
    },
    Candidate {
        #[command(subcommand)]
        command: CandidateCommand,
    },
    Evaluate(EvaluateArgs),
    Promote(PromoteArgs),
    Deployment {
        #[command(subcommand)]
        command: DeploymentCommand,
    },
    Feedback {
        #[command(subcommand)]
        command: FeedbackCommand,
    },
    Policy {
        #[command(subcommand)]
        command: PolicyCommand,
    },
    Approval {
        #[command(subcommand)]
        command: ApprovalCommand,
    },
    /// Diagnostic research-only surfaces that cannot dispatch jobs or train models.
    Research {
        #[command(subcommand)]
        command: ResearchCommand,
    },
}

#[derive(Debug, Subcommand)]
enum ResearchCommand {
    /// Read-only second-level orderflow import/audit. Never trains or dispatches.
    SecOrderflowAudit(SecOrderflowAuditArgs),
}

#[derive(Debug, Clone, Args)]
pub struct SecOrderflowAuditArgs {
    #[arg(long)]
    config: PathBuf,
    /// Explicit input root. Omitted or missing paths report research_eligible=false.
    /// This flag never defaults to a Mac collector path.
    #[arg(long)]
    input_root: Option<PathBuf>,
}

#[derive(Debug, Subcommand)]
enum MissionCommand {
    CampaignFreeze(CampaignFreezeArgs),
    /// Emit a development-only label report and bound plan before any freeze or fit.
    CampaignPrecheck(CampaignPrecheckArgs),
    /// Prepare a bounded research matrix once, without signing or dispatching jobs.
    CampaignPrepare(CampaignPrepareArgs),
    /// Run or resume a declared ACK workflow through terminal Campaign readback.
    CampaignWorkflow(CampaignWorkflowArgs),
    CampaignLearn(CampaignLearnArgs),
    CampaignStudyPropose(CampaignStudyProposeArgs),
    CampaignFinalize(CampaignFinalizeArgs),
    CampaignId(CampaignIdArgs),
    /// Summarize completed model evidence without training or submitting research.
    ModelMetrics(ModelMetricsArgs),
    VerifyPreparedInputs(Box<PreparationArgs>),
    /// Assemble an immutable SOL sequence cohort from prepared PIT receipts.
    PrepareSequenceCohort(PrepareSequenceCohortArgs),
    Dispatch {
        #[command(subcommand)]
        command: MissionDispatchCommand,
    },
    Status(MissionStatusArgs),
}

#[derive(Debug, Subcommand)]
enum DataCommand {
    RegisterDataset(RegisterDatasetArgs),
    ImportFeatures(ImportFeatureDataArgs),
}

#[derive(Debug, Subcommand)]
enum MissionDispatchCommand {
    /// Reserve the inspected canonical request and independently publish/read back native receipts.
    PreparePlatform(mission_dispatch::platform_admission::PlatformPrepareArgs),
    /// Export one source-reserved Campaign after actual software/data/configuration readback.
    ExportPlatform(mission_dispatch::platform_admission::PlatformExportArgs),
    /// Export authenticated Root/Study constraints for already transferred native operations.
    ExportPlatformRevocations(mission_dispatch::platform_admission::PlatformRevocationsArgs),
    /// Audit one transferred terminal Attempt using independent stopped/native readback.
    AuditPlatformTerminal(mission_dispatch::platform_terminal::PlatformTerminalArgs),
    CloseFamily(CampaignCloseFamilyArgs),
    Inspect(MissionDispatchInspectArgs),
    /// Read authenticated historical dispatch identity without submitting or settling.
    Status(MissionDispatchStatusArgs),
    Submit(MissionDispatchSubmitArgs),
    Settle(MissionDispatchSubmitArgs),
    ControllerHandoff(CampaignControllerHandoffArgs),
    PrepareController(CampaignControllerPrepareArgs),
    InitStageAuthority(InitStageAuthorityArgs),
    DescribeStudy(DescribeStudyArgs),
    SignRoot(mission_dispatch::study_authority::RootSignArgs),
    SignStudy(mission_dispatch::study_authority::StudySignArgs),
    RegisterStudy(mission_dispatch::study_authority::StudyRegisterArgs),
    InspectStudy(mission_dispatch::study_authority::StudyInspectArgs),
    StageController(CampaignStageControllerArgs),
}

#[derive(Debug, Subcommand)]
enum CandidateCommand {
    List(MissionStatusArgs),
    Show(CandidateShowArgs),
}

#[derive(Debug, Subcommand)]
enum DeploymentCommand {
    Sign(SignDeploymentArgs),
    ScopeHash(EnvelopeArgs),
}

#[derive(Debug, Subcommand)]
enum FeedbackCommand {
    Ingest(FeedbackRecordArgs),
    IngestLog(FeedbackLogArgs),
    /// Print the trusted-key JSON entry for a runtime feedback signing key.
    PublicKey(FeedbackPublicKeyArgs),
}

#[derive(Debug, Subcommand)]
enum PolicyCommand {
    Propose(JsonRecordArgs),
}

#[derive(Debug, Subcommand)]
enum ApprovalCommand {
    Record(JsonRecordArgs),
    Revoke(RevokeApprovalArgs),
}

#[derive(Debug, Args)]
struct RegisterDatasetArgs {
    #[arg(long)]
    db: PathBuf,
    #[arg(long)]
    manifest: PathBuf,
}

#[derive(Debug, Args)]
struct ImportFeatureDataArgs {
    #[arg(long)]
    db: PathBuf,
    #[arg(long)]
    mission_id: String,
    #[arg(long)]
    input: PathBuf,
    #[arg(long)]
    artifact_dir: PathBuf,
    #[arg(long)]
    manifest_out: PathBuf,
}

pub fn run(cli: Cli) -> anyhow::Result<()> {
    match cli.command {
        Command::Mission { command } => match command {
            MissionCommand::CampaignFreeze(args) => {
                require_cloud_data_host(std::env::consts::OS)?;
                mission_campaign::freeze(args)
            }
            MissionCommand::CampaignPrepare(args) => mission_campaign::preparation::prepare(args),
            MissionCommand::CampaignPrecheck(args) => crate::mission_calendar::precheck(args),
            MissionCommand::CampaignWorkflow(args) => mission_campaign::workflow::run(args),
            MissionCommand::CampaignLearn(args) => mission_campaign::learn(args),
            MissionCommand::CampaignStudyPropose(args) => {
                mission_campaign::propose_next_family(args)
            }
            MissionCommand::CampaignFinalize(args) => mission_campaign::finalize(args),
            MissionCommand::CampaignId(args) => mission_campaign::print_expected_id(args),
            MissionCommand::ModelMetrics(args) => {
                require_cloud_data_host(std::env::consts::OS)?;
                mission_metrics::run(args)
            }
            MissionCommand::VerifyPreparedInputs(mut args) => {
                require_cloud_data_host(std::env::consts::OS)?;
                args.source_revision = BUILD_SOURCE_REVISION.into();
                let verified = verify_prepared_inputs(&args)?;
                print_json(&verified)
            }
            MissionCommand::PrepareSequenceCohort(args) => {
                require_cloud_data_host(std::env::consts::OS)?;
                let request: serde_json::Value =
                    mission_campaign::sequence::read_json(&args.request)?;
                if matches!(
                    request["schema_version"].as_str(),
                    Some(
                        "monday.sol_market_encoder_cohort_request.v1"
                            | "monday.sol_market_encoder_cohort_request.v2"
                    )
                ) {
                    mission_campaign::market_encoder::cohort::prepare(args)
                } else {
                    mission_campaign::sequence::cohort::prepare(args)
                }
            }
            MissionCommand::Dispatch { command } => match command {
                MissionDispatchCommand::PreparePlatform(args) => {
                    mission_dispatch::platform_admission::prepare(args)
                }
                MissionDispatchCommand::ExportPlatform(args) => {
                    mission_dispatch::platform_admission::export(args)
                }
                MissionDispatchCommand::ExportPlatformRevocations(args) => {
                    mission_dispatch::platform_admission::export_revocations(args)
                }
                MissionDispatchCommand::AuditPlatformTerminal(args) => {
                    mission_dispatch::platform_terminal::audit(args)
                }
                MissionDispatchCommand::DescribeStudy(args) => {
                    mission_dispatch::sequence_admission::describe(args)
                }
                MissionDispatchCommand::SignRoot(args) => {
                    mission_dispatch::study_authority::sign_root(args)
                }
                MissionDispatchCommand::SignStudy(args) => {
                    mission_dispatch::study_authority::sign_study(args)
                }
                MissionDispatchCommand::RegisterStudy(args) => {
                    require_cloud_data_host(std::env::consts::OS)?;
                    mission_dispatch::study_authority::register(args)
                }
                MissionDispatchCommand::InspectStudy(args) => {
                    require_cloud_data_host(std::env::consts::OS)?;
                    mission_dispatch::study_authority::inspect(args)
                }
                MissionDispatchCommand::InitStageAuthority(args) => {
                    require_cloud_data_host(std::env::consts::OS)?;
                    mission_dispatch::stage_controller::init_authority(args)
                }
                MissionDispatchCommand::StageController(args) => {
                    require_cloud_data_host(std::env::consts::OS)?;
                    mission_dispatch::stage_controller::run(args)
                }
                MissionDispatchCommand::Submit(args) => {
                    require_cloud_data_host(std::env::consts::OS)?;
                    mission_dispatch::submit(args)
                }
                MissionDispatchCommand::Inspect(args) => mission_dispatch::inspect(args),
                MissionDispatchCommand::Status(args) => mission_dispatch::status(args),
                MissionDispatchCommand::CloseFamily(args) => {
                    mission_dispatch::final_authority::close_family(args)
                }
                MissionDispatchCommand::ControllerHandoff(args) => {
                    mission_dispatch::controller::render(args)
                }
                MissionDispatchCommand::PrepareController(args) => {
                    mission_dispatch::controller::prepare(args)
                }
                MissionDispatchCommand::Settle(args) => {
                    require_cloud_data_host(std::env::consts::OS)?;
                    mission_dispatch::settle(args)
                }
            },
            MissionCommand::Status(args) => mission::mission_status(args),
        },
        Command::Data { command } => match command {
            DataCommand::RegisterDataset(args) => {
                let mut store = AlphaStore::open(&args.db)?;
                let manifest = data_mission::register_dataset(&mut store, &args.manifest)?;
                print_json(&manifest)
            }
            DataCommand::ImportFeatures(args) => {
                let mut store = AlphaStore::open(&args.db)?;
                let manifest = data_mission::import_and_register_features(
                    &mut store,
                    &args.mission_id,
                    &args.input,
                    &args.artifact_dir,
                )?;
                hft_research_artifacts::write_json_atomic(&args.manifest_out, &manifest)?;
                print_json(&serde_json::json!({
                    "manifest": manifest,
                    "manifest_path": args.manifest_out,
                }))
            }
        },
        Command::Candidate { command } => match command {
            CandidateCommand::List(args) => governance::candidate_list(args),
            CandidateCommand::Show(args) => governance::candidate_show(args),
        },
        Command::Evaluate(args) => governance::evaluate(args),
        Command::Promote(args) => governance::promote(args),
        Command::Deployment { command } => match command {
            DeploymentCommand::Sign(args) => governance::sign_deployment(args),
            DeploymentCommand::ScopeHash(args) => governance::print_deployment_scope(args),
        },
        Command::Feedback { command } => match command {
            FeedbackCommand::Ingest(args) => governance::ingest_feedback(args),
            FeedbackCommand::IngestLog(args) => governance::ingest_feedback_log(args),
            FeedbackCommand::PublicKey(args) => governance::print_feedback_public_key(args),
        },
        Command::Policy { command } => match command {
            PolicyCommand::Propose(args) => governance::propose_policy(args),
        },
        Command::Approval { command } => match command {
            ApprovalCommand::Record(args) => governance::record_approval(args),
            ApprovalCommand::Revoke(args) => governance::revoke_approval(args),
        },
        Command::Research { command } => match command {
            ResearchCommand::SecOrderflowAudit(args) => {
                let report =
                    crate::sec_orderflow::audit(crate::sec_orderflow::SecOrderflowAuditRequest {
                        config: args.config,
                        input_root: args.input_root,
                    })?;
                print_json(&report)
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_metrics_cli_accepts_multiple_backtests_and_explicit_selection() {
        let cli = Cli::try_parse_from([
            "alpha-harness",
            "mission",
            "model-metrics",
            "--backtest",
            "ridge.json",
            "cart.json",
            "--selection",
            "selection.json",
            "--benchmark",
            "ridge",
            "--output",
            "metrics.json",
        ])
        .unwrap();
        match cli.command {
            Command::Mission {
                command: MissionCommand::ModelMetrics(args),
            } => {
                assert_eq!(args.backtest.len(), 2);
                assert_eq!(args.selection, [PathBuf::from("selection.json")]);
                assert_eq!(args.output, PathBuf::from("metrics.json"));
                assert!(matches!(args.benchmark, ModelMetricsBenchmark::Ridge));
            }
            _ => panic!("expected read-only model metrics command"),
        }
    }
    use clap::CommandFactory;

    #[test]
    fn help_defaults_to_the_campaign_surface() {
        let mut root = Cli::command();
        let root_help = root.render_help().to_string();
        assert!(!root_help
            .lines()
            .any(|line| line.split_whitespace().next() == Some("loop")));

        let mission_help = root
            .find_subcommand_mut("mission")
            .unwrap()
            .render_help()
            .to_string();
        let listed = |name| {
            mission_help
                .lines()
                .any(|line| line.split_whitespace().next() == Some(name))
        };
        for command in [
            "create",
            "execute",
            "run",
            "resume",
            "learn",
            "recover-legacy-checkpoint",
            "campaign-execute",
        ] {
            assert!(
                !listed(command),
                "{command} must not be exposed on the operator CLI"
            );
        }
        for command in [
            "campaign-freeze",
            "campaign-finalize",
            "campaign-id",
            "verify-prepared-inputs",
            "dispatch",
        ] {
            assert!(listed(command), "{command} must stay on the Campaign path");
        }
        #[cfg(feature = "scientific")]
        {
            let mut worker = WorkerCli::command();
            let worker_help = worker
                .find_subcommand_mut("mission")
                .unwrap()
                .render_help()
                .to_string();
            assert!(worker_help
                .lines()
                .any(|line| { line.split_whitespace().next() == Some("campaign-execute") }));
        }
    }

    #[test]
    fn retired_direct_mission_and_loop_subcommands_are_rejected() {
        for subcommand in [
            "create",
            "execute",
            "run",
            "resume",
            "learn",
            "recover-legacy-checkpoint",
        ] {
            let error = Cli::try_parse_from(["alpha-harness", "mission", subcommand]).unwrap_err();
            assert_eq!(
                error.kind(),
                clap::error::ErrorKind::InvalidSubcommand,
                "mission {subcommand} must be rejected"
            );
        }
        for subcommand in ["run", "status"] {
            let error = Cli::try_parse_from(["alpha-harness", "loop", subcommand]).unwrap_err();
            assert_eq!(
                error.kind(),
                clap::error::ErrorKind::InvalidSubcommand,
                "loop {subcommand} must be rejected"
            );
        }
    }

    #[test]
    fn parses_mission_campaign_execute() {
        let args = "alpha-harness mission campaign-execute --work-dir work --campaign-id cex-campaign-1234567890abcdef1234567890abcdef --image-identity aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa --request campaign.json --request-sha256 bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        assert!(Cli::try_parse_from(args.split_whitespace()).is_err());
        assert!(Cli::try_parse_from(format!("{args} --pre-holdout").split_whitespace()).is_err());
        #[cfg(feature = "scientific")]
        {
            assert!(WorkerCli::try_parse_from(args.split_whitespace()).is_err());
            assert!(
                WorkerCli::try_parse_from(format!("{args} --pre-holdout").split_whitespace())
                    .is_ok()
            );
            for suffix in [
                " --final-evaluation",
                " --final-trusted-keys keys.json",
                " --final-evaluation --final-trusted-keys keys.json --pre-holdout",
            ] {
                assert!(
                    WorkerCli::try_parse_from(format!("{args}{suffix}").split_whitespace())
                        .is_err()
                );
            }
            assert!(WorkerCli::try_parse_from(
                format!("{args} --final-evaluation --final-trusted-keys keys.json")
                    .split_whitespace()
            )
            .is_ok());
        }
    }

    #[test]
    fn parses_mission_campaign_freeze() {
        let args = "alpha-harness mission campaign-freeze --campaign-inputs campaign-inputs.json --input-root /mounted/run --source-revision aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa --image registry/research-runner@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa --campaign-root https://monday-lob-apne1-1045353359.oss-ap-northeast-1-internal.aliyuncs.com/research/campaigns --seed 7 --seed 11 --output freeze.json";
        assert!(Cli::try_parse_from(args.split_whitespace()).is_ok());
        let final_args = args.replace(
            "--seed 7 --seed 11",
            "--final-evaluation-control final-control.json",
        );
        assert!(Cli::try_parse_from(final_args.split_whitespace()).is_ok());
        for suffix in [" --seed 7", " --research-plan plan.json"] {
            assert!(
                Cli::try_parse_from(format!("{final_args}{suffix}").split_whitespace()).is_err()
            );
        }
        assert!(
            Cli::try_parse_from(args.replace("--seed 7 --seed 11", "").split_whitespace()).is_err()
        );
    }

    #[test]
    fn parses_mission_campaign_learn() {
        let args = "alpha-harness mission campaign-learn --control control.json --submission submission.json --settlement settlement.json --namespace monday-research --request campaign.json --result campaign-result.json --result-sha256 aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa --output next-plan.json";
        assert!(Cli::try_parse_from(args.split_whitespace()).is_ok());

        let obsolete = "alpha-harness mission campaign-learn --control control.json --submission submission.json --settlement settlement.json --namespace monday-research --request campaign.json --result campaign-result.json --result-sha256 aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa --max-tokens 300 --output next-plan.json";
        assert!(Cli::try_parse_from(obsolete.split_whitespace()).is_err());
        for required in [
            "--control control.json ",
            "--submission submission.json ",
            "--settlement settlement.json ",
            "--namespace monday-research ",
        ] {
            assert!(Cli::try_parse_from(args.replace(required, "").split_whitespace()).is_err());
        }
    }

    #[test]
    fn parses_mission_campaign_finalize() {
        let args = "alpha-harness mission campaign-finalize --freeze freeze.json --signed-request signed-request.json --attempt-id attempt-001 --image registry/research-runner@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa --request-out request.json --submission-out submission.json";
        assert!(Cli::try_parse_from(args.split_whitespace()).is_ok());
    }

    #[test]
    fn parses_mission_campaign_id() {
        let args = "alpha-harness mission campaign-id --request campaign.json";
        assert!(Cli::try_parse_from(args.split_whitespace()).is_ok());
    }

    #[test]
    fn parses_bounded_fresh_input_preparation() {
        let args = [
            "alpha-harness",
            "mission",
            "verify-prepared-inputs",
            "--raw-root",
            "/archive/raw",
            "--reference-root",
            "/archive/reference",
            "--market",
            "usdm",
            "--start-received-at-ns",
            "1700000000000000000",
            "--end-received-at-ns",
            "1700000060000000000",
            "--symbol",
            "BTCUSDT",
            "--image-ref",
            "registry/research@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "--mission-id",
            "fresh-window",
            "--output-prefix",
            "campaigns/fresh-window",
            "--bucket-ms",
            "1000",
            "--label-horizon-buckets",
            "5",
            "--top-depth",
            "5",
            "--max-inputs",
            "64",
            "--max-input-bytes",
            "1000000",
            "--inventory-out",
            "/work/frozen.env",
            "--request-out",
            "/output/.fresh-inputs/campaigns/fresh-window/request.json",
            "--campaign-inputs-out",
            "/output/campaigns/fresh-window/receipts/campaign-inputs.json",
            "--output-root",
            "/output",
            "--materializer",
            "/usr/local/bin/cex-materialization-entrypoint.sh",
            "--materializer-work-dir",
            "/work/materializer",
            "--report-out",
            "/work/preparation.json",
        ];
        assert!(Cli::try_parse_from(args).is_ok());
    }

    #[test]
    fn parses_latest_bounded_fresh_input_preparation() {
        let args = "alpha-harness mission verify-prepared-inputs \
            --raw-root /archive/raw \
            --reference-root /archive/reference \
            --market usdm \
            --duration-ns 3600000000000 \
            --cutoff-received-at-ns 1700000060000000000 \
            --max-candidates 8 \
            --symbol BTCUSDT \
            --image-ref registry/research@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa \
            --mission-id fresh-window \
            --output-prefix campaigns/fresh-window \
            --bucket-ms 1000 \
            --label-horizon-buckets 5 \
            --top-depth 5 \
            --max-inputs 64 \
            --max-input-bytes 1000000 \
            --inventory-out /work/frozen.env \
            --request-out /output/.fresh-inputs/campaigns/fresh-window/request.json \
            --campaign-inputs-out /output/campaigns/fresh-window/receipts/campaign-inputs.json \
            --output-root /output \
            --materializer /usr/local/bin/cex-materialization-entrypoint.sh \
            --materializer-work-dir /work/materializer --report-out /work/preparation.json";
        assert!(Cli::try_parse_from(args.split_whitespace()).is_ok());
    }

    #[test]
    fn parses_mission_dispatch_submit() {
        let args = "alpha-harness mission dispatch submit --submission submission.json --context ack --namespace monday-research";
        assert!(Cli::try_parse_from(args.split_whitespace()).is_ok());
    }

    #[test]
    fn prediction_worker_commands_are_not_cex_execution_paths() {
        let args = "alpha-harness prediction dispatch render --submission submission.json --namespace monday-research";
        let error = Cli::try_parse_from(args.split_whitespace()).unwrap_err();
        assert_eq!(error.kind(), clap::error::ErrorKind::InvalidSubcommand);
        for command in ["execute", "snapshot", "dispatch"] {
            assert!(Cli::try_parse_from(["alpha-harness", "prediction", command]).is_err());
        }
    }

    #[test]
    fn parses_mission_and_data_control_plane_commands() {
        assert!(Cli::try_parse_from([
            "alpha-harness",
            "mission",
            "dispatch",
            "close-family",
            "--ledger",
            "/ledger/alpha.duckdb",
            "--signed-grant",
            "/authority/final.json",
            "--trusted-keys",
            "/authority/keys.json",
            "--approval-id",
            "final-approval",
        ])
        .is_ok());
        assert!(Cli::try_parse_from([
            "alpha-harness", "data", "freeze-inventory",
            "--raw-root", "/archive/raw", "--reference-root", "/archive/reference",
            "--market", "usdm",
            "--start-received-at-ns", "1700000000000000000", "--end-received-at-ns", "1700000060000000000",
            "--symbol", "BTCUSDT", "--image-ref", "registry/runner@sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "--mission-id", "data-test", "--output-prefix", "runs/test", "--bucket-ms", "1000",
            "--label-horizon-buckets", "5", "--top-depth", "5", "--max-input-bytes", "1000000",
            "--output", "frozen.env",
        ]).is_err());
        assert!(Cli::try_parse_from([
            "alpha-harness",
            "data",
            "register-dataset",
            "--db",
            "alpha.duckdb",
            "--manifest",
            "dataset.json"
        ])
        .is_ok());
        let handoff_args = [
            "alpha-harness",
            "mission",
            "dispatch",
            "controller-handoff",
            "--submission",
            "submission.json",
            "--control",
            "control.json",
            "--volume-root",
            "/campaign-root",
            "--work-dir",
            "/campaign-root/cycles/study",
            "--pvc",
            "study-ledger",
            "--service-account",
            "approved-operator",
            "--trusted-keys-configmap",
            "approved-public-keys",
            "--campaign-pod",
            "worker-pod",
            "--context",
            "monday-research-apne1",
            "--namespace",
            "monday-research",
            "--output",
            "private-handoff.json",
        ];
        assert!(Cli::try_parse_from(handoff_args)
            .unwrap_err()
            .to_string()
            .contains("--deadline-at"));
        let mut bounded_handoff = handoff_args.to_vec();
        bounded_handoff.extend(["--deadline-at", "2030-01-01T00:00:00Z"]);
        assert!(Cli::try_parse_from(bounded_handoff).is_ok());
        assert!(Cli::try_parse_from([
            "alpha-harness",
            "mission",
            "dispatch",
            "prepare-controller",
            "--control",
            "/authority/control.json",
            "--context",
            "monday-research-apne1",
            "--namespace",
            "monday-research",
            "--kubeconfig-out",
            "/tmp/monday-campaign-kubeconfig.json",
        ])
        .is_ok());
        assert!(Cli::try_parse_from([
            "alpha-harness",
            "mission",
            "status",
            "--db",
            "alpha.duckdb",
            "--mission-id",
            "mission-1",
        ])
        .is_ok());
        assert_eq!(
            Cli::try_parse_from([
                "alpha-harness",
                "prediction",
                "snapshot",
                "--work-dir",
                "work",
                "--result-put-url",
                "snapshot.zip",
                "--",
                "--start-date",
                "2026-07-01",
                "--end-date",
                "2026-07-02",
                "--optimizer-data-dir",
                "optimizer",
                "--data-audit-report",
                "audit.json",
            ])
            .unwrap_err()
            .kind(),
            clap::error::ErrorKind::InvalidSubcommand
        );
        assert_eq!(
            Cli::try_parse_from([
                "alpha-harness",
                "data",
                "acquire",
                "--db",
                "alpha.duckdb",
                "--mission-id",
                "data-1",
                "--symbol",
                "BTCUSDT",
                "--artifact-dir",
                "artifacts",
            ])
            .unwrap_err()
            .kind(),
            clap::error::ErrorKind::InvalidSubcommand
        );
        assert_eq!(Cli::try_parse_from([
            "alpha-harness",
            "prediction",
            "execute",
            "--work-dir",
            "work",
            "--mission-url",
            "mission.json",
            "--mission-sha256",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "--snapshot-url",
            "snapshot.zip",
            "--snapshot-sha256",
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "--snapshot-contract-id",
            "sha256:dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd",
            "--snapshot-digest",
            "0123456789abcdef",
            "--cohort-manifest-id",
            "sha256:eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
            "--partition-digest",
            "sha256:ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
            "--policy-identity",
            "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "--task-capability",
            "btc_5m_backtest",
            "--image-identity",
            "sha256:1111111111111111111111111111111111111111111111111111111111111111",
            "--partition-view-json",
            r#"{"common_time_boundary_ms":1,"train_market_ids":["train"],"crossing_excluded_market_ids":[],"held_out_market_ids":["held"]}"#,
            "--resume-url",
            "previous-results.zip",
            "--resume-sha256",
            "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc",
            "--result-put-url",
            "results.zip",
            "--result-readback-url",
            "results.zip",
        ])
        .unwrap_err().kind(), clap::error::ErrorKind::InvalidSubcommand);
        assert_eq!(
            Cli::try_parse_from([
                "alpha-harness",
                "mission",
                "execute",
                "--work-dir",
                "work",
                "--mission-id",
                "cex-mission-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            ])
            .unwrap_err()
            .kind(),
            clap::error::ErrorKind::InvalidSubcommand
        );
        assert_eq!(
            Cli::try_parse_from([
                "alpha-harness",
                "mission",
                "recover-legacy-checkpoint",
                "--db",
                "alpha.duckdb",
                "--mission-id",
                "mission-1",
                "--replacement-mission-id",
                "mission-1-recovered",
            ])
            .unwrap_err()
            .kind(),
            clap::error::ErrorKind::InvalidSubcommand
        );
    }

    #[test]
    fn parses_candidate_show() {
        let cli = Cli::try_parse_from([
            "alpha-harness",
            "candidate",
            "show",
            "--db",
            "alpha.duckdb",
            "--mission-id",
            "mission-1",
            "--candidate-id",
            "candidate-1",
        ])
        .unwrap();
        let Command::Candidate {
            command: CandidateCommand::Show(args),
        } = cli.command
        else {
            panic!("expected candidate show command")
        };
        assert_eq!(args.mission_id, "mission-1");
        assert_eq!(args.candidate_id, "candidate-1");
        assert!(Cli::try_parse_from([
            "alpha-harness",
            "candidate",
            "show",
            "--db",
            "alpha.duckdb",
            "--mission-id",
            "mission-1",
        ])
        .is_err());
    }

    #[test]
    fn exposes_no_order_or_trade_command() {
        assert!(Cli::try_parse_from(["alpha-harness", "order"]).is_err());
        assert!(Cli::try_parse_from(["alpha-harness", "trade"]).is_err());
    }

    #[test]
    fn parses_diagnostic_sec_orderflow_audit_without_input_root() {
        let cli = Cli::try_parse_from([
            "alpha-harness",
            "research",
            "sec-orderflow-audit",
            "--config",
            "sec-orderflow.json",
        ])
        .unwrap();
        let Command::Research {
            command: ResearchCommand::SecOrderflowAudit(args),
        } = cli.command
        else {
            panic!("expected research sec-orderflow-audit");
        };
        assert_eq!(args.config, PathBuf::from("sec-orderflow.json"));
        assert!(args.input_root.is_none());
    }

    #[test]
    fn feedback_ingestion_requires_runtime_trusted_keys() {
        let base = [
            "alpha-harness",
            "feedback",
            "ingest",
            "--db",
            "alpha.duckdb",
            "--record",
            "feedback.json",
        ];
        assert!(Cli::try_parse_from(base).is_err());
        assert!(Cli::try_parse_from([
            "alpha-harness",
            "feedback",
            "ingest",
            "--db",
            "alpha.duckdb",
            "--record",
            "feedback.json",
            "--trusted-keys",
            "runtime-feedback-trusted-keys.json",
        ])
        .is_ok());
    }

    #[test]
    fn parses_mission_campaign_study_propose_with_optional_target_research_plan() {
        let base = [
            "alpha-harness",
            "mission",
            "campaign-study-propose",
            "--parent-submission",
            "submission.json",
            "--parent-result",
            "result.json",
            "--parent-settlement",
            "settlement.json",
            "--parent-control",
            "control.json",
            "--study-id",
            "study-1",
            "--output",
            "proposal.json",
            "--research-plan-output",
            "target-plan.json",
        ];
        let cli = Cli::try_parse_from(base).unwrap();
        let Command::Mission {
            command: MissionCommand::CampaignStudyPropose(args),
        } = cli.command
        else {
            panic!("expected mission campaign-study-propose");
        };
        assert!(args.target_research_plan.is_none());

        let mut with_plan = base.to_vec();
        with_plan.extend(["--target-research-plan", "candidate-root-plan.json"]);
        let cli = Cli::try_parse_from(with_plan).unwrap();
        let Command::Mission {
            command: MissionCommand::CampaignStudyPropose(args),
        } = cli.command
        else {
            panic!("expected mission campaign-study-propose");
        };
        assert_eq!(
            args.target_research_plan,
            Some(PathBuf::from("candidate-root-plan.json"))
        );
    }
}
