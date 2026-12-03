//! Pure static Monday V3 Palantir Ontology schema, RID, Mandatory Markings,
//! CBAC clearance rules, and canonical DTOs.
//!
//! Zero database, HTTP, async, execution, or ML dependencies by construction so
//! `control`, `prediction-markets`, `research`, and `runtime` workspaces can share
//! one canonical Ontology schema without coupling execution or database stacks.
use anyhow::{bail, ensure, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fmt;

pub fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub fn identity(value: &impl Serialize) -> Result<String> {
    Ok(sha256(&serde_json::to_vec(value)?))
}

pub fn valid_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

pub const SCHEMA_VERSION: u32 = 1;
pub const MAX_OBJECT_JSON_BYTES: usize = 256 * 1024;
pub const MAX_TRAVERSAL_DEPTH: u8 = 4;
pub const MAX_TRAVERSAL_NODES: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Plane {
    Data,
    Research,
    Governance,
    Runtime,
    Operations,
}

impl Plane {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Data => "data",
            Self::Research => "research",
            Self::Governance => "governance",
            Self::Runtime => "runtime",
            Self::Operations => "operations",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "data" => Ok(Self::Data),
            "research" => Ok(Self::Research),
            "governance" => Ok(Self::Governance),
            "runtime" => Ok(Self::Runtime),
            "operations" => Ok(Self::Operations),
            _ => bail!("unknown ontology plane: {s}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InterfaceKind {
    ContentAddressedArtifact,
    ResearchLane,
    DatasetView,
    GovernedTransition,
    TimeSeriesBacked,
}

impl InterfaceKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ContentAddressedArtifact => "content_addressed_artifact",
            Self::ResearchLane => "research_lane",
            Self::DatasetView => "dataset_view",
            Self::GovernedTransition => "governed_transition",
            Self::TimeSeriesBacked => "time_series_backed",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "content_addressed_artifact" => Ok(Self::ContentAddressedArtifact),
            "research_lane" => Ok(Self::ResearchLane),
            "dataset_view" => Ok(Self::DatasetView),
            "governed_transition" => Ok(Self::GovernedTransition),
            "time_series_backed" => Ok(Self::TimeSeriesBacked),
            _ => bail!("unknown ontology interface: {s}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObjectType {
    // Data Plane
    RawSegment,
    VerificationReceipt,
    CexDataView,
    PredictionCohort,
    // Research Plane
    BuildArtifact,
    Experiment,
    Campaign,
    ResearchRun,
    ComputeTask,
    ComputeAttempt,
    AgentSession,
    SessionSnapshot,
    Candidate,
    EvaluationRecord,
    ExperienceRecord,
    // Governance Plane
    PromotionRecord,
    StrategyBundle,
    RuntimeBundle,
    ApprovalGrant,
    RevocationRecord,
    DeploymentEnvelope,
    // Runtime Control Twin
    RuntimeInstance,
    TradingAccount,
    PositionState,
    OrderLifecycle,
    RiskPolicy,
    SentinelAlert,
    AttributionEvent,
    // Operations Plane
    ReleaseUnit,
    GateVerdict,
    RolloutTransition,
}

impl ObjectType {
    pub const ALL: &'static [Self] = &[
        Self::RawSegment,
        Self::VerificationReceipt,
        Self::CexDataView,
        Self::PredictionCohort,
        Self::BuildArtifact,
        Self::Experiment,
        Self::Campaign,
        Self::ResearchRun,
        Self::ComputeTask,
        Self::ComputeAttempt,
        Self::AgentSession,
        Self::SessionSnapshot,
        Self::Candidate,
        Self::EvaluationRecord,
        Self::ExperienceRecord,
        Self::PromotionRecord,
        Self::StrategyBundle,
        Self::RuntimeBundle,
        Self::ApprovalGrant,
        Self::RevocationRecord,
        Self::DeploymentEnvelope,
        Self::RuntimeInstance,
        Self::TradingAccount,
        Self::PositionState,
        Self::OrderLifecycle,
        Self::RiskPolicy,
        Self::SentinelAlert,
        Self::AttributionEvent,
        Self::ReleaseUnit,
        Self::GateVerdict,
        Self::RolloutTransition,
    ];

    pub const fn plane(self) -> Plane {
        match self {
            Self::RawSegment
            | Self::VerificationReceipt
            | Self::CexDataView
            | Self::PredictionCohort => Plane::Data,
            Self::BuildArtifact
            | Self::Experiment
            | Self::Campaign
            | Self::ResearchRun
            | Self::ComputeTask
            | Self::ComputeAttempt
            | Self::AgentSession
            | Self::SessionSnapshot
            | Self::Candidate
            | Self::EvaluationRecord
            | Self::ExperienceRecord => Plane::Research,
            Self::PromotionRecord
            | Self::StrategyBundle
            | Self::RuntimeBundle
            | Self::ApprovalGrant
            | Self::RevocationRecord
            | Self::DeploymentEnvelope => Plane::Governance,
            Self::RuntimeInstance
            | Self::TradingAccount
            | Self::PositionState
            | Self::OrderLifecycle
            | Self::RiskPolicy
            | Self::SentinelAlert
            | Self::AttributionEvent => Plane::Runtime,
            Self::ReleaseUnit | Self::GateVerdict | Self::RolloutTransition => Plane::Operations,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RawSegment => "raw_segment",
            Self::VerificationReceipt => "verification_receipt",
            Self::CexDataView => "cex_data_view",
            Self::PredictionCohort => "prediction_cohort",
            Self::BuildArtifact => "build_artifact",
            Self::Experiment => "experiment",
            Self::Campaign => "campaign",
            Self::ResearchRun => "research_run",
            Self::ComputeTask => "compute_task",
            Self::ComputeAttempt => "compute_attempt",
            Self::AgentSession => "agent_session",
            Self::SessionSnapshot => "session_snapshot",
            Self::Candidate => "candidate",
            Self::EvaluationRecord => "evaluation_record",
            Self::ExperienceRecord => "experience_record",
            Self::PromotionRecord => "promotion_record",
            Self::StrategyBundle => "strategy_bundle",
            Self::RuntimeBundle => "runtime_bundle",
            Self::ApprovalGrant => "approval_grant",
            Self::RevocationRecord => "revocation_record",
            Self::DeploymentEnvelope => "deployment_envelope",
            Self::RuntimeInstance => "runtime_instance",
            Self::TradingAccount => "trading_account",
            Self::PositionState => "position_state",
            Self::OrderLifecycle => "order_lifecycle",
            Self::RiskPolicy => "risk_policy",
            Self::SentinelAlert => "sentinel_alert",
            Self::AttributionEvent => "attribution_event",
            Self::ReleaseUnit => "release_unit",
            Self::GateVerdict => "gate_verdict",
            Self::RolloutTransition => "rollout_transition",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        Self::ALL
            .iter()
            .copied()
            .find(|kind| kind.as_str() == s)
            .ok_or_else(|| anyhow::anyhow!("unknown ontology object_type: {s}"))
    }

    /// Content-addressed objects bind their RID identity strictly to a 64-hex SHA-256 digest.
    pub const fn is_content_addressed(self) -> bool {
        matches!(
            self,
            Self::RawSegment
                | Self::VerificationReceipt
                | Self::CexDataView
                | Self::PredictionCohort
                | Self::BuildArtifact
                | Self::Experiment
                | Self::ResearchRun
                | Self::ComputeTask
                | Self::AgentSession
                | Self::SessionSnapshot
                | Self::Candidate
                | Self::EvaluationRecord
                | Self::ExperienceRecord
                | Self::StrategyBundle
                | Self::RuntimeBundle
                | Self::ApprovalGrant
                | Self::RevocationRecord
                | Self::AttributionEvent
                | Self::ReleaseUnit
                | Self::GateVerdict
        )
    }

    pub const fn interfaces(self) -> &'static [InterfaceKind] {
        match self {
            Self::CexDataView => &[
                InterfaceKind::ContentAddressedArtifact,
                InterfaceKind::DatasetView,
                InterfaceKind::TimeSeriesBacked,
            ],
            Self::PredictionCohort => &[
                InterfaceKind::ContentAddressedArtifact,
                InterfaceKind::DatasetView,
            ],
            Self::Campaign => &[InterfaceKind::ResearchLane],
            Self::ComputeAttempt | Self::PromotionRecord | Self::RolloutTransition => {
                &[InterfaceKind::GovernedTransition]
            }
            Self::ApprovalGrant => &[
                InterfaceKind::ContentAddressedArtifact,
                InterfaceKind::GovernedTransition,
            ],
            Self::RuntimeInstance | Self::TradingAccount | Self::PositionState => {
                &[InterfaceKind::TimeSeriesBacked]
            }
            Self::RawSegment
            | Self::VerificationReceipt
            | Self::BuildArtifact
            | Self::Experiment
            | Self::ResearchRun
            | Self::ComputeTask
            | Self::AgentSession
            | Self::SessionSnapshot
            | Self::Candidate
            | Self::EvaluationRecord
            | Self::ExperienceRecord
            | Self::StrategyBundle
            | Self::RuntimeBundle
            | Self::RevocationRecord
            | Self::AttributionEvent
            | Self::ReleaseUnit
            | Self::GateVerdict => &[InterfaceKind::ContentAddressedArtifact],
            Self::DeploymentEnvelope
            | Self::OrderLifecycle
            | Self::RiskPolicy
            | Self::SentinelAlert => &[],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkType {
    VerifiedBy,
    Materializes,
    ExecutesIn,
    InputTo,
    Owns,
    DispatchedAs,
    Attempts,
    HasSnapshot,
    ParentSnapshot,
    Produces,
    MeasuredBy,
    DistillsInto,
    Informs,
    PromotedBy,
    Packages,
    ProjectsTo,
    Authorizes,
    Revokes,
    WrappedIn,
    Activates,
    Manages,
    Holds,
    Emits,
    FeedsLearning,
    CheckedBy,
    Permits,
    Targets,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Cardinality {
    OneToOne,
    OneToMany,
    ManyToOne,
    ManyToMany,
}

#[derive(Debug, Clone, Copy)]
pub struct LinkTypeDescriptor {
    pub link_type: LinkType,
    pub from_types: &'static [ObjectType],
    pub to_types: &'static [ObjectType],
    pub cardinality: Cardinality,
    pub immutable: bool,
    /// When false, link creation rejects `DataIndSelect` and `DataSealedHoldout` markings.
    pub dev_only_boundary: bool,
}

impl LinkType {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::VerifiedBy => "verified_by",
            Self::Materializes => "materializes",
            Self::ExecutesIn => "executes_in",
            Self::InputTo => "input_to",
            Self::Owns => "owns",
            Self::DispatchedAs => "dispatched_as",
            Self::Attempts => "attempts",
            Self::HasSnapshot => "has_snapshot",
            Self::ParentSnapshot => "parent_snapshot",
            Self::Produces => "produces",
            Self::MeasuredBy => "measured_by",
            Self::DistillsInto => "distills_into",
            Self::Informs => "informs",
            Self::PromotedBy => "promoted_by",
            Self::Packages => "packages",
            Self::ProjectsTo => "projects_to",
            Self::Authorizes => "authorizes",
            Self::Revokes => "revokes",
            Self::WrappedIn => "wrapped_in",
            Self::Activates => "activates",
            Self::Manages => "manages",
            Self::Holds => "holds",
            Self::Emits => "emits",
            Self::FeedsLearning => "feeds_learning",
            Self::CheckedBy => "checked_by",
            Self::Permits => "permits",
            Self::Targets => "targets",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        let all = [
            Self::VerifiedBy,
            Self::Materializes,
            Self::ExecutesIn,
            Self::InputTo,
            Self::Owns,
            Self::DispatchedAs,
            Self::Attempts,
            Self::HasSnapshot,
            Self::ParentSnapshot,
            Self::Produces,
            Self::MeasuredBy,
            Self::DistillsInto,
            Self::Informs,
            Self::PromotedBy,
            Self::Packages,
            Self::ProjectsTo,
            Self::Authorizes,
            Self::Revokes,
            Self::WrappedIn,
            Self::Activates,
            Self::Manages,
            Self::Holds,
            Self::Emits,
            Self::FeedsLearning,
            Self::CheckedBy,
            Self::Permits,
            Self::Targets,
        ];
        all.into_iter()
            .find(|kind| kind.as_str() == s)
            .ok_or_else(|| anyhow::anyhow!("unknown ontology link_type: {s}"))
    }

    pub const fn descriptor(self) -> LinkTypeDescriptor {
        use ObjectType::*;
        match self {
            Self::VerifiedBy => LinkTypeDescriptor {
                link_type: self,
                from_types: &[RawSegment],
                to_types: &[VerificationReceipt],
                cardinality: Cardinality::OneToMany,
                immutable: true,
                dev_only_boundary: false,
            },
            Self::Materializes => LinkTypeDescriptor {
                link_type: self,
                from_types: &[VerificationReceipt],
                to_types: &[CexDataView, PredictionCohort],
                cardinality: Cardinality::OneToMany,
                immutable: true,
                dev_only_boundary: false,
            },
            Self::ExecutesIn => LinkTypeDescriptor {
                link_type: self,
                from_types: &[BuildArtifact],
                to_types: &[ResearchRun],
                cardinality: Cardinality::OneToMany,
                immutable: true,
                dev_only_boundary: false,
            },
            Self::InputTo => LinkTypeDescriptor {
                link_type: self,
                from_types: &[CexDataView, PredictionCohort],
                to_types: &[ResearchRun, ComputeTask],
                cardinality: Cardinality::OneToMany,
                immutable: true,
                dev_only_boundary: false,
            },
            Self::Owns => LinkTypeDescriptor {
                link_type: self,
                from_types: &[Experiment, Campaign],
                to_types: &[ResearchRun, AgentSession, Campaign],
                cardinality: Cardinality::OneToMany,
                immutable: true,
                dev_only_boundary: false,
            },
            Self::DispatchedAs => LinkTypeDescriptor {
                link_type: self,
                from_types: &[ResearchRun],
                to_types: &[ComputeTask],
                cardinality: Cardinality::OneToOne,
                immutable: true,
                dev_only_boundary: false,
            },
            Self::Attempts => LinkTypeDescriptor {
                link_type: self,
                from_types: &[ComputeTask],
                to_types: &[ComputeAttempt],
                cardinality: Cardinality::OneToMany,
                immutable: true,
                dev_only_boundary: false,
            },
            Self::HasSnapshot => LinkTypeDescriptor {
                link_type: self,
                from_types: &[AgentSession],
                to_types: &[SessionSnapshot],
                cardinality: Cardinality::OneToMany,
                immutable: true,
                dev_only_boundary: false,
            },
            Self::ParentSnapshot => LinkTypeDescriptor {
                link_type: self,
                from_types: &[SessionSnapshot],
                to_types: &[SessionSnapshot],
                cardinality: Cardinality::ManyToOne,
                immutable: true,
                dev_only_boundary: false,
            },
            Self::Produces => LinkTypeDescriptor {
                link_type: self,
                from_types: &[ComputeTask, ComputeAttempt],
                to_types: &[Candidate, CexDataView, EvaluationRecord],
                cardinality: Cardinality::OneToMany,
                immutable: true,
                dev_only_boundary: false,
            },
            Self::MeasuredBy => LinkTypeDescriptor {
                link_type: self,
                from_types: &[Candidate],
                to_types: &[EvaluationRecord],
                cardinality: Cardinality::OneToMany,
                immutable: true,
                dev_only_boundary: false,
            },
            Self::DistillsInto => LinkTypeDescriptor {
                link_type: self,
                from_types: &[EvaluationRecord],
                to_types: &[ExperienceRecord],
                cardinality: Cardinality::OneToMany,
                immutable: true,
                dev_only_boundary: true,
            },
            Self::Informs => LinkTypeDescriptor {
                link_type: self,
                from_types: &[ExperienceRecord],
                to_types: &[Experiment, Campaign],
                cardinality: Cardinality::ManyToMany,
                immutable: true,
                dev_only_boundary: true,
            },
            Self::PromotedBy => LinkTypeDescriptor {
                link_type: self,
                from_types: &[Candidate],
                to_types: &[PromotionRecord],
                cardinality: Cardinality::OneToMany,
                immutable: true,
                dev_only_boundary: false,
            },
            Self::Packages => LinkTypeDescriptor {
                link_type: self,
                from_types: &[PromotionRecord],
                to_types: &[StrategyBundle],
                cardinality: Cardinality::OneToOne,
                immutable: true,
                dev_only_boundary: false,
            },
            Self::ProjectsTo => LinkTypeDescriptor {
                link_type: self,
                from_types: &[StrategyBundle],
                to_types: &[RuntimeBundle],
                cardinality: Cardinality::OneToMany,
                immutable: true,
                dev_only_boundary: false,
            },
            Self::Authorizes => LinkTypeDescriptor {
                link_type: self,
                from_types: &[ApprovalGrant],
                to_types: &[ComputeTask, DeploymentEnvelope, BuildArtifact],
                cardinality: Cardinality::OneToMany,
                immutable: true,
                dev_only_boundary: false,
            },
            Self::Revokes => LinkTypeDescriptor {
                link_type: self,
                from_types: &[RevocationRecord],
                to_types: &[ApprovalGrant],
                cardinality: Cardinality::OneToOne,
                immutable: true,
                dev_only_boundary: false,
            },
            Self::WrappedIn => LinkTypeDescriptor {
                link_type: self,
                from_types: &[RuntimeBundle],
                to_types: &[DeploymentEnvelope],
                cardinality: Cardinality::OneToMany,
                immutable: true,
                dev_only_boundary: false,
            },
            Self::Activates => LinkTypeDescriptor {
                link_type: self,
                from_types: &[DeploymentEnvelope],
                to_types: &[RuntimeInstance],
                cardinality: Cardinality::OneToMany,
                immutable: true,
                dev_only_boundary: false,
            },
            Self::Manages => LinkTypeDescriptor {
                link_type: self,
                from_types: &[RuntimeInstance],
                to_types: &[TradingAccount, RiskPolicy, SentinelAlert],
                cardinality: Cardinality::OneToMany,
                immutable: false,
                dev_only_boundary: false,
            },
            Self::Holds => LinkTypeDescriptor {
                link_type: self,
                from_types: &[TradingAccount],
                to_types: &[PositionState, OrderLifecycle],
                cardinality: Cardinality::OneToMany,
                immutable: false,
                dev_only_boundary: false,
            },
            Self::Emits => LinkTypeDescriptor {
                link_type: self,
                from_types: &[RuntimeInstance],
                to_types: &[AttributionEvent, SentinelAlert],
                cardinality: Cardinality::OneToMany,
                immutable: true,
                dev_only_boundary: false,
            },
            Self::FeedsLearning => LinkTypeDescriptor {
                link_type: self,
                from_types: &[AttributionEvent],
                to_types: &[Experiment, Campaign],
                cardinality: Cardinality::ManyToMany,
                immutable: true,
                dev_only_boundary: false,
            },
            Self::CheckedBy => LinkTypeDescriptor {
                link_type: self,
                from_types: &[ReleaseUnit, BuildArtifact],
                to_types: &[GateVerdict],
                cardinality: Cardinality::OneToMany,
                immutable: true,
                dev_only_boundary: false,
            },
            Self::Permits => LinkTypeDescriptor {
                link_type: self,
                from_types: &[GateVerdict],
                to_types: &[RolloutTransition],
                cardinality: Cardinality::OneToMany,
                immutable: true,
                dev_only_boundary: false,
            },
            Self::Targets => LinkTypeDescriptor {
                link_type: self,
                from_types: &[RolloutTransition],
                to_types: &[RuntimeInstance, ReleaseUnit],
                cardinality: Cardinality::ManyToMany,
                immutable: true,
                dev_only_boundary: false,
            },
        }
    }
}

/// Palantir-style Mandatory Security Markings.
/// Evaluation is strictly conjunctive: a principal must hold EVERY marking
/// attached to an object or link to read or traverse it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum MandatoryMarking {
    #[serde(rename = "M:DATA_DEV")]
    DataDev,
    #[serde(rename = "M:DATA_IND_SELECT")]
    DataIndSelect,
    #[serde(rename = "M:DATA_SEALED_HOLDOUT")]
    DataSealedHoldout,
    #[serde(rename = "M:GOV_SIGNING")]
    GovSigning,
    #[serde(rename = "M:RUNTIME_OBSERVE")]
    RuntimeObserve,
    #[serde(rename = "M:RUNTIME_DEESCALATE")]
    RuntimeDeescalate,
    #[serde(rename = "M:RUNTIME_RESUME")]
    RuntimeResume,
    #[serde(rename = "M:OPS_RELEASE")]
    OpsRelease,
}

impl MandatoryMarking {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::DataDev => "M:DATA_DEV",
            Self::DataIndSelect => "M:DATA_IND_SELECT",
            Self::DataSealedHoldout => "M:DATA_SEALED_HOLDOUT",
            Self::GovSigning => "M:GOV_SIGNING",
            Self::RuntimeObserve => "M:RUNTIME_OBSERVE",
            Self::RuntimeDeescalate => "M:RUNTIME_DEESCALATE",
            Self::RuntimeResume => "M:RUNTIME_RESUME",
            Self::OpsRelease => "M:OPS_RELEASE",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "M:DATA_DEV" => Ok(Self::DataDev),
            "M:DATA_IND_SELECT" => Ok(Self::DataIndSelect),
            "M:DATA_SEALED_HOLDOUT" => Ok(Self::DataSealedHoldout),
            "M:GOV_SIGNING" => Ok(Self::GovSigning),
            "M:RUNTIME_OBSERVE" => Ok(Self::RuntimeObserve),
            "M:RUNTIME_DEESCALATE" => Ok(Self::RuntimeDeescalate),
            "M:RUNTIME_RESUME" => Ok(Self::RuntimeResume),
            "M:OPS_RELEASE" => Ok(Self::OpsRelease),
            _ => bail!("unknown mandatory marking: {s}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct MarkingSet(pub BTreeSet<MandatoryMarking>);

impl MarkingSet {
    pub fn from_iter_markings(iter: impl IntoIterator<Item = MandatoryMarking>) -> Self {
        Self(iter.into_iter().collect())
    }

    pub fn single(marking: MandatoryMarking) -> Self {
        let mut set = BTreeSet::new();
        set.insert(marking);
        Self(set)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn contains(&self, marking: MandatoryMarking) -> bool {
        self.0.contains(&marking)
    }

    pub fn is_subset_of(&self, cleared: &Self) -> bool {
        !self.0.is_empty() && self.0.is_subset(&cleared.0)
    }

    pub fn as_pg_array(&self) -> Vec<String> {
        self.0.iter().map(|m| m.as_str().to_string()).collect()
    }

    pub fn union(&self, other: &Self) -> Self {
        Self(self.0.union(&other.0).copied().collect())
    }
}

/// Governed Action Types across all five Monday planes.
/// Raw order submission, risk-cap widening, LiveSmall bypass, and sealed-holdout
/// reads are intentionally unrepresentable in this enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionType {
    // Data
    RegisterRawSegment,
    RecordVerificationReceipt,
    PublishDataView,
    // Research
    ImportVerifiedBuild,
    ProposeCampaignFreeze,
    FreezeCampaign,
    SubmitResearchRun,
    CancelComputeTask,
    RecordTerminalResult,
    DistillExperienceRecord,
    RetireTerminalResources,
    // Governance
    ProposePromotion,
    CreatePromotion,
    ProjectRuntimeBundle,
    IssueApprovalGrant,
    RevokeGrant,
    SignDeploymentEnvelope,
    // Runtime Control (read-only twin ingest / de-escalation / signed staging / human resume only)
    RecordRuntimeTwinSnapshot,
    StageDeploymentEnvelope,
    RequestRuntimePause,
    TriggerEmergencyCancel,
    RequestRuntimeResume,
    // Operations
    RecordGateVerdict,
    ExecuteCutover,
    ExecuteRollback,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrincipalRole {
    ResearchAgent,
    DataVerifier,
    Reconciler,
    ReleasePublisher,
    GovernanceSigner,
    RuntimeTwinExporter,
    Sentinel,
    HumanOperator,
}

impl PrincipalRole {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ResearchAgent => "research_agent",
            Self::DataVerifier => "data_verifier",
            Self::Reconciler => "reconciler",
            Self::ReleasePublisher => "release_publisher",
            Self::GovernanceSigner => "governance_signer",
            Self::RuntimeTwinExporter => "runtime_twin_exporter",
            Self::Sentinel => "sentinel",
            Self::HumanOperator => "human_operator",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ActionTypeDescriptor {
    pub action_type: ActionType,
    pub plane: Plane,
    pub required_markings: &'static [MandatoryMarking],
    pub allowed_roles: &'static [PrincipalRole],
    pub requires_independent_readback: bool,
}

impl ActionType {
    pub const ALL: &'static [Self] = &[
        Self::RegisterRawSegment,
        Self::RecordVerificationReceipt,
        Self::PublishDataView,
        Self::ImportVerifiedBuild,
        Self::ProposeCampaignFreeze,
        Self::FreezeCampaign,
        Self::SubmitResearchRun,
        Self::CancelComputeTask,
        Self::RecordTerminalResult,
        Self::DistillExperienceRecord,
        Self::RetireTerminalResources,
        Self::ProposePromotion,
        Self::CreatePromotion,
        Self::ProjectRuntimeBundle,
        Self::IssueApprovalGrant,
        Self::RevokeGrant,
        Self::SignDeploymentEnvelope,
        Self::RecordRuntimeTwinSnapshot,
        Self::StageDeploymentEnvelope,
        Self::RequestRuntimePause,
        Self::TriggerEmergencyCancel,
        Self::RequestRuntimeResume,
        Self::RecordGateVerdict,
        Self::ExecuteCutover,
        Self::ExecuteRollback,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RegisterRawSegment => "register_raw_segment",
            Self::RecordVerificationReceipt => "record_verification_receipt",
            Self::PublishDataView => "publish_data_view",
            Self::ImportVerifiedBuild => "import_verified_build",
            Self::ProposeCampaignFreeze => "propose_campaign_freeze",
            Self::FreezeCampaign => "freeze_campaign",
            Self::SubmitResearchRun => "submit_research_run",
            Self::CancelComputeTask => "cancel_compute_task",
            Self::RecordTerminalResult => "record_terminal_result",
            Self::DistillExperienceRecord => "distill_experience_record",
            Self::RetireTerminalResources => "retire_terminal_resources",
            Self::ProposePromotion => "propose_promotion",
            Self::CreatePromotion => "create_promotion",
            Self::ProjectRuntimeBundle => "project_runtime_bundle",
            Self::IssueApprovalGrant => "issue_approval_grant",
            Self::RevokeGrant => "revoke_grant",
            Self::SignDeploymentEnvelope => "sign_deployment_envelope",
            Self::RecordRuntimeTwinSnapshot => "record_runtime_twin_snapshot",
            Self::StageDeploymentEnvelope => "stage_deployment_envelope",
            Self::RequestRuntimePause => "request_runtime_pause",
            Self::TriggerEmergencyCancel => "trigger_emergency_cancel",
            Self::RequestRuntimeResume => "request_runtime_resume",
            Self::RecordGateVerdict => "record_gate_verdict",
            Self::ExecuteCutover => "execute_cutover",
            Self::ExecuteRollback => "execute_rollback",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        Self::ALL
            .iter()
            .copied()
            .find(|kind| kind.as_str() == s)
            .ok_or_else(|| anyhow::anyhow!("unknown ontology action_type: {s}"))
    }

    pub const fn descriptor(self) -> ActionTypeDescriptor {
        use MandatoryMarking::*;
        use PrincipalRole::*;
        match self {
            Self::RegisterRawSegment | Self::RecordVerificationReceipt => ActionTypeDescriptor {
                action_type: self,
                plane: Plane::Data,
                required_markings: &[DataDev],
                allowed_roles: &[DataVerifier, HumanOperator],
                requires_independent_readback: true,
            },
            Self::PublishDataView => ActionTypeDescriptor {
                action_type: self,
                plane: Plane::Data,
                required_markings: &[DataDev],
                allowed_roles: &[Reconciler],
                requires_independent_readback: true,
            },
            Self::ImportVerifiedBuild => ActionTypeDescriptor {
                action_type: self,
                plane: Plane::Research,
                required_markings: &[OpsRelease],
                allowed_roles: &[ReleasePublisher],
                requires_independent_readback: true,
            },
            Self::ProposeCampaignFreeze => ActionTypeDescriptor {
                action_type: self,
                plane: Plane::Research,
                required_markings: &[DataDev],
                allowed_roles: &[ResearchAgent, HumanOperator],
                requires_independent_readback: false,
            },
            Self::FreezeCampaign | Self::SubmitResearchRun => ActionTypeDescriptor {
                action_type: self,
                plane: Plane::Research,
                required_markings: &[DataDev],
                allowed_roles: &[ResearchAgent, HumanOperator],
                requires_independent_readback: true,
            },
            Self::CancelComputeTask | Self::RetireTerminalResources => ActionTypeDescriptor {
                action_type: self,
                plane: Plane::Research,
                required_markings: &[DataDev],
                allowed_roles: &[Reconciler, HumanOperator],
                requires_independent_readback: true,
            },
            Self::RecordTerminalResult => ActionTypeDescriptor {
                action_type: self,
                plane: Plane::Research,
                required_markings: &[DataDev],
                allowed_roles: &[Reconciler],
                requires_independent_readback: true,
            },
            Self::DistillExperienceRecord => ActionTypeDescriptor {
                action_type: self,
                plane: Plane::Research,
                required_markings: &[DataDev],
                allowed_roles: &[DataVerifier, Reconciler],
                requires_independent_readback: false,
            },
            Self::ProposePromotion => ActionTypeDescriptor {
                action_type: self,
                plane: Plane::Governance,
                required_markings: &[DataDev],
                allowed_roles: &[ResearchAgent, HumanOperator],
                requires_independent_readback: false,
            },
            Self::CreatePromotion | Self::ProjectRuntimeBundle => ActionTypeDescriptor {
                action_type: self,
                plane: Plane::Governance,
                required_markings: &[GovSigning],
                allowed_roles: &[GovernanceSigner, HumanOperator],
                requires_independent_readback: true,
            },
            Self::IssueApprovalGrant | Self::RevokeGrant | Self::SignDeploymentEnvelope => {
                ActionTypeDescriptor {
                    action_type: self,
                    plane: Plane::Governance,
                    required_markings: &[GovSigning],
                    allowed_roles: &[GovernanceSigner],
                    requires_independent_readback: true,
                }
            }
            Self::RecordRuntimeTwinSnapshot => ActionTypeDescriptor {
                action_type: self,
                plane: Plane::Runtime,
                required_markings: &[RuntimeObserve],
                allowed_roles: &[RuntimeTwinExporter, HumanOperator],
                requires_independent_readback: false,
            },
            Self::StageDeploymentEnvelope => ActionTypeDescriptor {
                action_type: self,
                plane: Plane::Runtime,
                required_markings: &[GovSigning, RuntimeObserve],
                allowed_roles: &[GovernanceSigner, HumanOperator],
                requires_independent_readback: true,
            },
            Self::RequestRuntimePause | Self::TriggerEmergencyCancel => ActionTypeDescriptor {
                action_type: self,
                plane: Plane::Runtime,
                required_markings: &[RuntimeDeescalate],
                allowed_roles: &[Sentinel, HumanOperator],
                requires_independent_readback: true,
            },
            Self::RequestRuntimeResume => ActionTypeDescriptor {
                action_type: self,
                plane: Plane::Runtime,
                required_markings: &[RuntimeResume],
                allowed_roles: &[HumanOperator],
                requires_independent_readback: true,
            },
            Self::RecordGateVerdict | Self::ExecuteCutover | Self::ExecuteRollback => {
                ActionTypeDescriptor {
                    action_type: self,
                    plane: Plane::Operations,
                    required_markings: &[OpsRelease],
                    allowed_roles: &[HumanOperator],
                    requires_independent_readback: true,
                }
            }
        }
    }
}

/// Fail-closed principal clearance for Ontology queries, traversals, and Actions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrincipalClearance {
    pub principal_id: String,
    pub tenant: String,
    pub role: PrincipalRole,
    pub cleared_markings: MarkingSet,
    pub allowed_actions: BTreeSet<ActionType>,
}

impl PrincipalClearance {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            !self.principal_id.is_empty()
                && self.principal_id.len() <= 128
                && !self.tenant.is_empty()
                && self.tenant.len() <= 128
                && !self.cleared_markings.is_empty(),
            "principal clearance requires bounded identity, tenant, and non-empty markings"
        );
        // Hard structural trust-domain invariants (fail-closed regardless of config).
        if self.role == PrincipalRole::ResearchAgent {
            for forbidden in [
                MandatoryMarking::DataSealedHoldout,
                MandatoryMarking::GovSigning,
                MandatoryMarking::RuntimeDeescalate,
                MandatoryMarking::RuntimeResume,
                MandatoryMarking::OpsRelease,
            ] {
                ensure!(
                    !self.cleared_markings.contains(forbidden),
                    "research_agent cannot hold forbidden marking {}",
                    forbidden.as_str()
                );
            }
        }
        if self.role == PrincipalRole::RuntimeTwinExporter {
            for forbidden in [
                MandatoryMarking::DataSealedHoldout,
                MandatoryMarking::GovSigning,
                MandatoryMarking::RuntimeResume,
            ] {
                ensure!(
                    !self.cleared_markings.contains(forbidden),
                    "runtime_twin_exporter cannot hold forbidden marking {}",
                    forbidden.as_str()
                );
            }
        }
        for action in &self.allowed_actions {
            let desc = action.descriptor();
            ensure!(
                desc.allowed_roles.contains(&self.role),
                "role {:?} is not permitted to hold action {}",
                self.role,
                action.as_str()
            );
            for req in desc.required_markings {
                ensure!(
                    self.cleared_markings.contains(*req),
                    "action {} requires marking {}",
                    action.as_str(),
                    req.as_str()
                );
            }
        }
        Ok(())
    }

    pub fn can_read(&self, object_markings: &MarkingSet) -> bool {
        self.validate().is_ok() && object_markings.is_subset_of(&self.cleared_markings)
    }

    pub fn can_traverse(&self, link_markings: &MarkingSet, target_markings: &MarkingSet) -> bool {
        self.can_read(link_markings) && self.can_read(target_markings)
    }

    pub fn can_apply_action(&self, action: ActionType, target_markings: &MarkingSet) -> bool {
        if self.validate().is_err() || !self.allowed_actions.contains(&action) {
            return false;
        }
        let desc = action.descriptor();
        desc.allowed_roles.contains(&self.role)
            && desc
                .required_markings
                .iter()
                .all(|m| self.cleared_markings.contains(*m))
            && target_markings.is_subset_of(&self.cleared_markings)
    }
}

/// Canonical Monday Ontology Resource Identifier:
/// `ri.monday.<plane>.<object_type>.<identity>`
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Rid {
    object_type: ObjectType,
    identity: String,
    rendered: String,
}

impl Rid {
    pub fn new(object_type: ObjectType, identity: impl Into<String>) -> Result<Self> {
        let identity = identity.into();
        if object_type.is_content_addressed() {
            ensure!(
                valid_digest(&identity),
                "content-addressed object_type {} requires 64-hex SHA-256 identity",
                object_type.as_str()
            );
        } else {
            ensure!(
                !identity.is_empty()
                    && identity.len() <= 128
                    && !identity.contains("..")
                    && identity.bytes().all(|b| {
                        b.is_ascii_lowercase()
                            || b.is_ascii_digit()
                            || matches!(b, b':' | b'_' | b'-')
                    }),
                "mutable/scoped object_type {} has invalid identity",
                object_type.as_str()
            );
        }
        let rendered = format!(
            "ri.monday.{}.{}.{}",
            object_type.plane().as_str(),
            object_type.as_str(),
            identity
        );
        Ok(Self {
            object_type,
            identity,
            rendered,
        })
    }

    pub fn parse(raw: &str) -> Result<Self> {
        let mut parts = raw.splitn(5, '.');
        let prefix = parts.next().unwrap_or_default();
        let system = parts.next().unwrap_or_default();
        let plane_str = parts.next().unwrap_or_default();
        let type_str = parts.next().unwrap_or_default();
        let identity = parts.next().unwrap_or_default();
        ensure!(
            prefix == "ri" && system == "monday" && !identity.is_empty(),
            "invalid ontology RID format: {raw}"
        );
        let plane = Plane::parse(plane_str)?;
        let object_type = ObjectType::parse(type_str)?;
        ensure!(
            object_type.plane() == plane,
            "RID plane {} does not match object_type {}",
            plane.as_str(),
            object_type.as_str()
        );
        Self::new(object_type, identity)
    }

    pub const fn object_type(&self) -> ObjectType {
        self.object_type
    }

    pub const fn plane(&self) -> Plane {
        self.object_type.plane()
    }

    pub fn identity(&self) -> &str {
        &self.identity
    }

    pub fn as_str(&self) -> &str {
        &self.rendered
    }
}

impl fmt::Display for Rid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.rendered)
    }
}

impl TryFrom<String> for Rid {
    type Error = anyhow::Error;
    fn try_from(value: String) -> Result<Self> {
        Self::parse(&value)
    }
}

impl From<Rid> for String {
    fn from(rid: Rid) -> Self {
        rid.rendered
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObjectEnvelope {
    pub schema: u32,
    pub rid: Rid,
    pub object_type: ObjectType,
    pub plane: Plane,
    pub tenant: String,
    pub interfaces: BTreeSet<InterfaceKind>,
    pub markings: MarkingSet,
    pub content_sha256: Option<String>,
    pub revision: i64,
    pub observed_at_ms: i64,
    pub properties: Value,
}

impl ObjectEnvelope {
    pub fn validate(&self) -> Result<()> {
        ensure!(self.schema == SCHEMA_VERSION, "unsupported ontology schema");
        ensure!(
            self.rid.object_type() == self.object_type
                && self.object_type.plane() == self.plane
                && !self.tenant.is_empty()
                && self.tenant.len() <= 128
                && self.revision >= 0
                && self.observed_at_ms >= 0,
            "object envelope identity/plane/revision mismatch"
        );
        ensure!(
            !self.markings.is_empty(),
            "object envelope requires at least one mandatory marking"
        );
        let expected_interfaces: BTreeSet<InterfaceKind> =
            self.object_type.interfaces().iter().copied().collect();
        ensure!(
            self.interfaces == expected_interfaces,
            "object envelope interfaces do not match static registry for {}",
            self.object_type.as_str()
        );
        if self.object_type.is_content_addressed() {
            let digest = self.content_sha256.as_deref().ok_or_else(|| {
                anyhow::anyhow!("content-addressed object missing content_sha256")
            })?;
            ensure!(
                valid_digest(digest) && digest == self.rid.identity(),
                "content_sha256 must match content-addressed RID identity"
            );
        } else if let Some(digest) = &self.content_sha256 {
            ensure!(valid_digest(digest), "invalid optional content_sha256");
        }
        ensure!(
            self.properties.is_object(),
            "ontology object properties must be a JSON object"
        );
        let bytes = serde_json::to_vec(&self.properties)?;
        ensure!(
            bytes.len() <= MAX_OBJECT_JSON_BYTES,
            "ontology object properties exceed bounded limit"
        );
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LinkRecord {
    pub schema: u32,
    pub from_rid: Rid,
    pub link_type: LinkType,
    pub to_rid: Rid,
    pub tenant: String,
    pub markings: MarkingSet,
    pub created_at_ms: i64,
}

impl LinkRecord {
    pub fn validate(&self) -> Result<()> {
        ensure!(self.schema == SCHEMA_VERSION, "unsupported link schema");
        ensure!(
            self.from_rid != self.to_rid
                && !self.tenant.is_empty()
                && self.tenant.len() <= 128
                && !self.markings.is_empty()
                && self.created_at_ms >= 0,
            "invalid ontology link envelope"
        );
        let desc = self.link_type.descriptor();
        ensure!(
            desc.from_types.contains(&self.from_rid.object_type())
                && desc.to_types.contains(&self.to_rid.object_type()),
            "link_type {} does not permit {} -> {}",
            self.link_type.as_str(),
            self.from_rid.object_type().as_str(),
            self.to_rid.object_type().as_str()
        );
        if desc.dev_only_boundary {
            ensure!(
                !self.markings.contains(MandatoryMarking::DataIndSelect)
                    && !self.markings.contains(MandatoryMarking::DataSealedHoldout),
                "dev-only link {} cannot carry non-dev markings",
                self.link_type.as_str()
            );
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TimeSeriesBinding {
    pub rid: Rid,
    pub table_name: String,
    pub series_key: String,
    pub metric_names: Vec<String>,
}

impl TimeSeriesBinding {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.rid
                .object_type()
                .interfaces()
                .contains(&InterfaceKind::TimeSeriesBacked),
            "object_type {} does not implement TimeSeriesBacked",
            self.rid.object_type().as_str()
        );
        ensure!(
            !self.table_name.is_empty()
                && self.table_name.len() <= 128
                && self.table_name.bytes().all(|b| b.is_ascii_lowercase()
                    || b.is_ascii_digit()
                    || matches!(b, b'_' | b'.'))
                && !self.series_key.is_empty()
                && self.series_key.len() <= 256
                && !self.metric_names.is_empty()
                && self.metric_names.len() <= 64,
            "invalid ClickHouse time-series binding"
        );
        Ok(())
    }
}

/// Structured Condition-Action-Outcome (ACO) operational knowledge record.
/// Strictly bound to `M:DATA_DEV`; never constructed from selection or sealed holdout.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExperienceRecord {
    pub schema: u32,
    pub market_family: String,
    pub condition: String,
    pub action_taken: String,
    pub outcome: String,
    pub failure_signature: Option<String>,
    pub source_evaluation_rid: Rid,
    pub dataset_sha256: String,
    pub protocol_sha256: String,
    pub markings: MarkingSet,
}

impl ExperienceRecord {
    pub fn id(&self) -> Result<String> {
        self.validate()?;
        identity(self)
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.schema == SCHEMA_VERSION,
            "unsupported experience schema"
        );
        ensure!(
            matches!(self.market_family.as_str(), "cex" | "prediction")
                && !self.condition.trim().is_empty()
                && self.condition.len() <= 2048
                && !self.action_taken.trim().is_empty()
                && self.action_taken.len() <= 2048
                && !self.outcome.trim().is_empty()
                && self.outcome.len() <= 2048
                && self
                    .failure_signature
                    .as_ref()
                    .is_none_or(|s| !s.trim().is_empty() && s.len() <= 256)
                && self.source_evaluation_rid.object_type() == ObjectType::EvaluationRecord
                && valid_digest(&self.dataset_sha256)
                && valid_digest(&self.protocol_sha256),
            "invalid ACO experience record"
        );
        ensure!(
            self.markings == MarkingSet::single(MandatoryMarking::DataDev),
            "ACO experience records must carry strictly M:DATA_DEV marking"
        );
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TraversalDirection {
    Outbound,
    Inbound,
    Both,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TraversalBounds {
    pub max_depth: u8,
    pub max_nodes: usize,
}

impl Default for TraversalBounds {
    fn default() -> Self {
        Self {
            max_depth: MAX_TRAVERSAL_DEPTH,
            max_nodes: MAX_TRAVERSAL_NODES,
        }
    }
}

impl TraversalBounds {
    pub fn validate(self) -> Result<()> {
        ensure!(
            self.max_depth >= 1
                && self.max_depth <= MAX_TRAVERSAL_DEPTH
                && self.max_nodes >= 1
                && self.max_nodes <= MAX_TRAVERSAL_NODES,
            "traversal bounds must stay within max_depth<={MAX_TRAVERSAL_DEPTH} and max_nodes<={MAX_TRAVERSAL_NODES}"
        );
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LineageGraph {
    pub root: Rid,
    pub objects: Vec<ObjectEnvelope>,
    pub links: Vec<LinkRecord>,
    pub truncated: bool,
}
