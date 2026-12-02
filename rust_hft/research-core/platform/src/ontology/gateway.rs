//! Phase 5 Dynamic / AI Layer: Marking- and CBAC-enforced Ontology Agent Gateway.
//!
//! Upgrades the narrow 3-RPC tool surface into a bounded, security-trimmed
//! Ontology interface (`schema.describe`, `object.get/search`, `link.traverse`,
//! `function.call`, `action.validate`, `action.apply`).
use crate::{
    ontology::{
        actions::{ActionEngine, ActionRequest},
        projection::{ObjectSearchFilter, OntologyStore},
        schema::{
            ActionType, MandatoryMarking, MarkingSet, ObjectType, PrincipalClearance, Rid,
            TraversalBounds, TraversalDirection,
        },
    },
    valid_digest,
};
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeSet;

#[cfg(feature = "control")]
use crate::{ontology::pg::OntologyLedger, postgres::Ledger, sha256};
#[cfg(feature = "control")]
use anyhow::Context;
#[cfg(feature = "control")]
use axum::{
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, StatusCode},
    routing::post,
    Json, Router,
};
#[cfg(feature = "control")]
use std::{
    io::Read,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum OntologyMethod {
    #[serde(rename = "ontology.schema.describe")]
    SchemaDescribe,
    #[serde(rename = "ontology.object.get")]
    ObjectGet,
    #[serde(rename = "ontology.object.search")]
    ObjectSearch,
    #[serde(rename = "ontology.link.traverse")]
    LinkTraverse,
    #[serde(rename = "ontology.function.call")]
    FunctionCall,
    #[serde(rename = "ontology.action.validate")]
    ActionValidate,
    #[serde(rename = "ontology.action.apply")]
    ActionApply,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "name", rename_all = "snake_case", deny_unknown_fields)]
pub enum OntologyFunction {
    TraceFullLineage {
        rid: Rid,
        #[serde(default)]
        bounds: TraversalBounds,
    },
    QueryExperienceBank {
        market_family: Option<String>,
        failure_signature: Option<String>,
        limit: Option<usize>,
    },
    SummarizeRuntimeTwin {
        runtime_instance_rid: Rid,
    },
    ListPendingProposals,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "method", deny_unknown_fields)]
pub enum OntologyToolRequest {
    #[serde(rename = "ontology.schema.describe")]
    SchemaDescribe,
    #[serde(rename = "ontology.object.get")]
    ObjectGet { rid: Rid },
    #[serde(rename = "ontology.object.search")]
    ObjectSearch {
        #[serde(default)]
        filter: ObjectSearchFilter,
    },
    #[serde(rename = "ontology.link.traverse")]
    LinkTraverse {
        start_rid: Rid,
        direction: TraversalDirection,
        #[serde(default)]
        bounds: TraversalBounds,
    },
    #[serde(rename = "ontology.function.call")]
    FunctionCall { function: OntologyFunction },
    #[serde(rename = "ontology.action.validate")]
    ActionValidate { request: ActionRequest },
    #[serde(rename = "ontology.action.apply")]
    ActionApply { request: ActionRequest },
}

impl OntologyToolRequest {
    pub const fn method(&self) -> OntologyMethod {
        match self {
            Self::SchemaDescribe => OntologyMethod::SchemaDescribe,
            Self::ObjectGet { .. } => OntologyMethod::ObjectGet,
            Self::ObjectSearch { .. } => OntologyMethod::ObjectSearch,
            Self::LinkTraverse { .. } => OntologyMethod::LinkTraverse,
            Self::FunctionCall { .. } => OntologyMethod::FunctionCall,
            Self::ActionValidate { .. } => OntologyMethod::ActionValidate,
            Self::ActionApply { .. } => OntologyMethod::ActionApply,
        }
    }

    pub fn validate(&self) -> Result<()> {
        match self {
            Self::SchemaDescribe | Self::ObjectGet { .. } => Ok(()),
            Self::ObjectSearch { filter } => {
                if let Some(limit) = filter.limit {
                    ensure!((1..=256).contains(&limit), "search limit out of bounds");
                }
                Ok(())
            }
            Self::LinkTraverse { bounds, .. } => bounds.validate(),
            Self::FunctionCall { function } => match function {
                OntologyFunction::TraceFullLineage { bounds, .. } => bounds.validate(),
                OntologyFunction::QueryExperienceBank {
                    market_family,
                    limit,
                    ..
                } => {
                    if let Some(mf) = market_family {
                        ensure!(
                            matches!(mf.as_str(), "cex" | "prediction"),
                            "invalid market_family filter"
                        );
                    }
                    if let Some(lim) = limit {
                        ensure!((1..=256).contains(lim), "experience limit out of bounds");
                    }
                    Ok(())
                }
                OntologyFunction::SummarizeRuntimeTwin {
                    runtime_instance_rid,
                } => {
                    ensure!(
                        runtime_instance_rid.object_type() == ObjectType::RuntimeInstance,
                        "summarize_runtime_twin requires a runtime_instance RID"
                    );
                    Ok(())
                }
                OntologyFunction::ListPendingProposals => Ok(()),
            },
            Self::ActionValidate { request } | Self::ActionApply { request } => request.validate(),
        }
    }
}

/// Broker-projected bearer capability binding a validated `PrincipalClearance`
/// and explicit method allowlist to a bounded 1-hour TTL.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OntologyCapability {
    pub token_sha256: String,
    pub not_before_ms: u64,
    pub expires_ms: u64,
    pub clearance: PrincipalClearance,
    pub allowed_methods: BTreeSet<OntologyMethod>,
}

impl OntologyCapability {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            valid_digest(&self.token_sha256)
                && self.expires_ms > self.not_before_ms
                && self.expires_ms - self.not_before_ms <= 60 * 60 * 1000
                && !self.allowed_methods.is_empty(),
            "invalid/unbounded ontology capability"
        );
        self.clearance.validate()?;
        Ok(())
    }

    pub fn admits(&self, req: &OntologyToolRequest, now_ms: u64) -> bool {
        if self.validate().is_err() || req.validate().is_err() {
            return false;
        }
        now_ms >= self.not_before_ms
            && now_ms < self.expires_ms
            && self.allowed_methods.contains(&req.method())
    }
}

/// Returns only the schema descriptors authorized for the caller's `PrincipalClearance`.
pub fn describe_authorized_schema(clearance: &PrincipalClearance) -> Result<Value> {
    clearance.validate()?;
    let actions: Vec<Value> = ActionType::ALL
        .iter()
        .copied()
        .filter(|action| clearance.allowed_actions.contains(action))
        .map(|action| {
            let desc = action.descriptor();
            json!({
                "action_type": action.as_str(),
                "plane": desc.plane.as_str(),
                "required_markings": desc.required_markings.iter().map(|m| m.as_str()).collect::<Vec<_>>(),
                "requires_independent_readback": desc.requires_independent_readback,
            })
        })
        .collect();

    let object_types: Vec<Value> = ObjectType::ALL
        .iter()
        .copied()
        .filter(|kind| match kind.plane() {
            crate::ontology::schema::Plane::Data | crate::ontology::schema::Plane::Research => {
                clearance.can_read(&MarkingSet::single(MandatoryMarking::DataDev))
            }
            crate::ontology::schema::Plane::Governance => {
                clearance.can_read(&MarkingSet::single(MandatoryMarking::GovSigning))
                    || clearance.can_read(&MarkingSet::single(MandatoryMarking::RuntimeObserve))
            }
            crate::ontology::schema::Plane::Runtime => {
                clearance.can_read(&MarkingSet::single(MandatoryMarking::RuntimeObserve))
            }
            crate::ontology::schema::Plane::Operations => {
                clearance.can_read(&MarkingSet::single(MandatoryMarking::OpsRelease))
            }
        })
        .map(|kind| {
            json!({
                "object_type": kind.as_str(),
                "plane": kind.plane().as_str(),
                "content_addressed": kind.is_content_addressed(),
                "interfaces": kind.interfaces().iter().map(|i| i.as_str()).collect::<Vec<_>>(),
            })
        })
        .collect();

    Ok(json!({
        "tenant": clearance.tenant,
        "principal_id": clearance.principal_id,
        "role": clearance.role.as_str(),
        "cleared_markings": clearance.cleared_markings.as_pg_array(),
        "object_types": object_types,
        "actions": actions,
    }))
}

/// Deterministic offline dispatcher for the Ontology Agent Gateway.
pub fn dispatch_in_memory(
    store: &mut OntologyStore,
    engine: &mut ActionEngine,
    capability: &OntologyCapability,
    request: OntologyToolRequest,
    now_ms: u64,
) -> Result<Value> {
    ensure!(
        capability.admits(&request, now_ms),
        "ontology capability expired, revoked, or method out of scope"
    );
    let clearance = &capability.clearance;
    match request {
        OntologyToolRequest::SchemaDescribe => describe_authorized_schema(clearance),
        OntologyToolRequest::ObjectGet { rid } => {
            let obj = store.get_object(clearance, &rid)?;
            Ok(json!({ "object": obj }))
        }
        OntologyToolRequest::ObjectSearch { filter } => {
            let objects = store.search_objects(clearance, &filter)?;
            Ok(json!({ "objects": objects }))
        }
        OntologyToolRequest::LinkTraverse {
            start_rid,
            direction,
            bounds,
        } => {
            let graph = store.traverse_links(clearance, &start_rid, direction, bounds)?;
            Ok(serde_json::to_value(graph)?)
        }
        OntologyToolRequest::FunctionCall { function } => match function {
            OntologyFunction::TraceFullLineage { rid, bounds } => {
                let graph = store.trace_full_lineage(clearance, &rid, bounds)?;
                Ok(serde_json::to_value(graph)?)
            }
            OntologyFunction::QueryExperienceBank {
                market_family,
                failure_signature,
                limit,
            } => {
                let records = store.query_experience_bank(
                    clearance,
                    market_family.as_deref(),
                    failure_signature.as_deref(),
                    limit.unwrap_or(32),
                )?;
                Ok(json!({ "experiences": records }))
            }
            OntologyFunction::SummarizeRuntimeTwin {
                runtime_instance_rid,
            } => {
                let Some(instance) = store.get_object(clearance, &runtime_instance_rid)? else {
                    return Ok(json!({ "runtime_twin": null }));
                };
                let time_series = store.time_series_binding(clearance, &runtime_instance_rid)?;
                Ok(json!({
                    "runtime_twin": {
                        "instance": instance,
                        "time_series": time_series,
                    }
                }))
            }
            OntologyFunction::ListPendingProposals => {
                let proposals = engine.list_pending_proposals(store, clearance)?;
                Ok(json!({ "proposals": proposals }))
            }
        },
        OntologyToolRequest::ActionValidate { request } => {
            let verdict = engine.validate_action(store, clearance, &request);
            Ok(serde_json::to_value(verdict)?)
        }
        OntologyToolRequest::ActionApply { request } => {
            let now_i64 = i64::try_from(now_ms)?;
            let audit = engine.apply_action(store, clearance, &request, now_i64)?;
            Ok(serde_json::to_value(audit)?)
        }
    }
}

#[cfg(feature = "control")]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OntologyGatewayConfig {
    pub bind: String,
    /// Broker-owned, private, atomically replaced capability projection.
    pub capabilities_file: PathBuf,
}

#[cfg(feature = "control")]
impl OntologyGatewayConfig {
    pub fn validate(&self) -> Result<SocketAddr> {
        let bind: SocketAddr = self.bind.parse()?;
        ensure!(
            bind.ip().is_loopback() && bind.port() > 0 && self.capabilities_file.is_absolute(),
            "ontology gateway requires loopback bind and private broker capability path"
        );
        Ok(bind)
    }
}

#[cfg(feature = "control")]
pub fn read_ontology_capabilities(path: &Path) -> Result<Vec<OntologyCapability>> {
    let parent = path.parent().context("broker parent required")?;
    ensure!(
        parent.canonicalize()? == parent,
        "broker parent must be canonical"
    );
    let file = std::fs::File::from(rustix::fs::open(
        path,
        rustix::fs::OFlags::RDONLY
            | rustix::fs::OFlags::CLOEXEC
            | rustix::fs::OFlags::NOFOLLOW
            | rustix::fs::OFlags::NONBLOCK,
        rustix::fs::Mode::empty(),
    )?);
    let meta = file.metadata()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        ensure!(
            meta.permissions().mode() & 0o077 == 0
                && parent.metadata()?.permissions().mode() & 0o077 == 0,
            "ontology broker projection and parent must be private"
        );
    }
    ensure!(
        meta.is_file() && meta.len() <= 1024 * 1024,
        "invalid ontology broker projection"
    );
    let mut bytes = Vec::new();
    file.take(1024 * 1024 + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= 1024 * 1024,
        "ontology broker projection exceeds bound"
    );
    let capabilities: Vec<OntologyCapability> = serde_json::from_slice(&bytes)?;
    ensure!(capabilities.len() <= 1024, "too many ontology capabilities");
    let mut seen = BTreeSet::new();
    for cap in &capabilities {
        cap.validate()?;
        ensure!(
            seen.insert(&cap.token_sha256),
            "duplicate ontology capability token"
        );
    }
    Ok(capabilities)
}

#[cfg(feature = "control")]
pub fn authorize_http(
    config: &OntologyGatewayConfig,
    headers: &HeaderMap,
    request: &OntologyToolRequest,
    now_ms: u64,
) -> Result<OntologyCapability> {
    request.validate()?;
    let token = headers
        .get("Authorization")
        .and_then(|h| h.to_str().ok())
        .and_then(|h| h.strip_prefix("Bearer "))
        .context("ontology capability token required")?;
    ensure!(
        (32..=4096).contains(&token.len()),
        "invalid ontology capability token length"
    );
    let expected = sha256(token.as_bytes());
    read_ontology_capabilities(&config.capabilities_file)?
        .into_iter()
        .find(|cap| cap.token_sha256 == expected && cap.admits(request, now_ms))
        .context("ontology capability expired, revoked, or out of scope")
}

#[cfg(feature = "control")]
#[derive(Clone)]
struct GatewayState {
    config: OntologyGatewayConfig,
    ontology: OntologyLedger,
    research_ledger: Ledger,
}

#[cfg(feature = "control")]
pub async fn execute_pg(
    ontology: &OntologyLedger,
    research_ledger: &Ledger,
    clearance: &PrincipalClearance,
    request: OntologyToolRequest,
    now_ms: i64,
) -> Result<Value> {
    clearance.validate()?;
    request.validate()?;
    match request {
        OntologyToolRequest::SchemaDescribe => describe_authorized_schema(clearance),
        OntologyToolRequest::ObjectGet { rid } => {
            let obj = ontology.get_object(clearance, &rid).await?;
            Ok(json!({ "object": obj }))
        }
        OntologyToolRequest::ObjectSearch { filter } => {
            let objects = ontology.search_objects(clearance, &filter).await?;
            Ok(json!({ "objects": objects }))
        }
        OntologyToolRequest::LinkTraverse {
            start_rid,
            direction,
            bounds,
        } => {
            let graph = ontology
                .trace_full_lineage(clearance, &start_rid, direction, bounds)
                .await?;
            Ok(serde_json::to_value(graph)?)
        }
        OntologyToolRequest::FunctionCall { function } => match function {
            OntologyFunction::TraceFullLineage { rid, bounds } => {
                let graph = ontology
                    .trace_full_lineage(clearance, &rid, TraversalDirection::Both, bounds)
                    .await?;
                Ok(serde_json::to_value(graph)?)
            }
            OntologyFunction::QueryExperienceBank {
                market_family,
                failure_signature,
                limit,
            } => {
                let records = ontology
                    .query_experience_bank(
                        clearance,
                        market_family.as_deref(),
                        failure_signature.as_deref(),
                        limit.unwrap_or(32),
                    )
                    .await?;
                Ok(json!({ "experiences": records }))
            }
            OntologyFunction::SummarizeRuntimeTwin {
                runtime_instance_rid,
            } => {
                let summary = ontology
                    .summarize_runtime_twin(clearance, &runtime_instance_rid)
                    .await?;
                Ok(json!({ "runtime_twin": summary }))
            }
            OntologyFunction::ListPendingProposals => {
                let proposals = ontology.list_pending_proposals(clearance).await?;
                Ok(json!({ "proposals": proposals }))
            }
        },
        OntologyToolRequest::ActionValidate { request } => {
            let verdict = ontology.validate_action(clearance, &request).await;
            Ok(serde_json::to_value(verdict)?)
        }
        OntologyToolRequest::ActionApply { request } => {
            let audit = ontology
                .apply_action(research_ledger, clearance, &request, now_ms)
                .await?;
            Ok(serde_json::to_value(audit)?)
        }
    }
}

#[cfg(feature = "control")]
async fn handle_ontology(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Json(request): Json<OntologyToolRequest>,
) -> Result<Json<Value>, StatusCode> {
    let now_u64 = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| u64::try_from(d.as_millis()).ok())
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let cap = authorize_http(&state.config, &headers, &request, now_u64)
        .map_err(|_| StatusCode::UNAUTHORIZED)?;
    let now_i64 = i64::try_from(now_u64).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    execute_pg(
        &state.ontology,
        &state.research_ledger,
        &cap.clearance,
        request,
        now_i64,
    )
    .await
    .map(Json)
    .map_err(|_| StatusCode::BAD_REQUEST)
}

#[cfg(feature = "control")]
pub fn router(
    config: OntologyGatewayConfig,
    ontology: OntologyLedger,
    research_ledger: Ledger,
) -> Router {
    Router::new()
        .route("/ontology", post(handle_ontology))
        .layer(DefaultBodyLimit::max(64 * 1024))
        .with_state(Arc::new(GatewayState {
            config,
            ontology,
            research_ledger,
        }))
}

/// Start the loopback `/ontology` HTTP gateway, validating the bind address and
/// private broker capabilities file before binding.
#[cfg(feature = "control")]
pub async fn start(
    config: OntologyGatewayConfig,
    ontology: OntologyLedger,
    research_ledger: Ledger,
) -> Result<tokio::task::JoinHandle<Result<()>>> {
    let bind = config.validate()?;
    read_ontology_capabilities(&config.capabilities_file)?;
    let app = router(config, ontology, research_ledger);
    let listener = tokio::net::TcpListener::bind(bind).await?;
    Ok(tokio::spawn(async move {
        axum::serve(listener, app).await?;
        Ok(())
    }))
}

#[cfg(feature = "control")]
const MAX_ONTOLOGY_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

#[cfg(feature = "control")]
enum OntologyClientToken {
    Inline(String),
    File(PathBuf),
}

#[cfg(feature = "control")]
impl OntologyClientToken {
    fn read(&self) -> Result<String> {
        let token = match self {
            Self::Inline(token) => token.clone(),
            Self::File(path) => {
                String::from_utf8(hft_research_worker_io::transport::read_private_file(path)?)?
                    .trim()
                    .to_owned()
            }
        };
        ensure!(
            (32..=4096).contains(&token.len()),
            "invalid ontology capability token"
        );
        Ok(token)
    }
}

/// Bounded capability client for calling the `/ontology` gateway from
/// `researchctl` or an isolated agent host without direct PostgreSQL credentials.
#[cfg(feature = "control")]
pub struct OntologyClient {
    client: reqwest::Client,
    endpoint: reqwest::Url,
    token: OntologyClientToken,
}

#[cfg(feature = "control")]
impl OntologyClient {
    pub fn new(endpoint: &str, token: String) -> Result<Self> {
        Self::connect(
            endpoint,
            OntologyClientToken::Inline(token),
            &hft_research_worker_io::transport::TlsConfig::default(),
        )
    }

    /// Reload the broker-issued private token file on every call so rotation and
    /// revocation take effect without restarting the caller.
    pub fn from_file(
        endpoint: &str,
        token_file: PathBuf,
        tls: &hft_research_worker_io::transport::TlsConfig,
    ) -> Result<Self> {
        ensure!(
            token_file.is_absolute(),
            "absolute host token path required"
        );
        Self::connect(endpoint, OntologyClientToken::File(token_file), tls)
    }

    fn connect(
        endpoint: &str,
        token: OntologyClientToken,
        tls: &hft_research_worker_io::transport::TlsConfig,
    ) -> Result<Self> {
        let endpoint = reqwest::Url::parse(endpoint)?;
        ensure!(
            (endpoint.scheme() == "https"
                || (endpoint.scheme() == "http"
                    && matches!(endpoint.host_str(), Some("127.0.0.1" | "[::1]"))))
                && endpoint.host_str().is_some()
                && endpoint.path() == "/ontology"
                && endpoint.query().is_none()
                && endpoint.fragment().is_none()
                && endpoint.username().is_empty()
                && endpoint.password().is_none(),
            "invalid ontology gateway endpoint"
        );
        token.read()?;
        Ok(Self {
            client: tls.client(
                std::time::Duration::from_secs(15),
                endpoint.scheme() == "https",
            )?,
            endpoint,
            token,
        })
    }

    pub async fn execute(&self, request: &OntologyToolRequest) -> Result<Value> {
        request.validate()?;
        let mut response = self
            .client
            .post(self.endpoint.clone())
            .bearer_auth(self.token.read()?)
            .json(request)
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("ontology gateway unavailable"))?;
        let status = response.status();
        ensure!(
            status.is_success(),
            "ontology gateway rejected request with HTTP {}",
            status.as_u16()
        );
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| anyhow::anyhow!("ontology gateway response interrupted"))?
        {
            ensure!(
                bytes.len() + chunk.len() <= MAX_ONTOLOGY_RESPONSE_BYTES,
                "ontology response exceeds bound"
            );
            bytes.extend_from_slice(&chunk);
        }
        Ok(serde_json::from_slice(&bytes)?)
    }
}
