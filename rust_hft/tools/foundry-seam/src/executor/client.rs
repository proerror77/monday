//! Namespace-aware pull-only Foundry HTTP client and intent/token loaders.

use super::types::{
    AllocationProposalRecord, DeploymentIntentBundle, DeploymentIntentKind, DeploymentReadiness,
    FoundryTargetConfig, PortfolioSnapshotRecord, RecordExecutionReceiptInput, RiskApprovalRecord,
    RiskAssessmentRecord, StrategyDeploymentRecord, StrategyVersionRecord, MAX_FILE_BYTES,
};
use crate::redact::redact_text;
use crate::SeamError;
use hft_fs_safety::read_bound_regular;
use reqwest::Client;
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use std::path::Path;

/// Namespace-aware pull-only HTTP client for governance queries and actions.
pub struct FoundryHttpClient {
    config: FoundryTargetConfig,
    http: Client,
}

impl FoundryHttpClient {
    pub fn new(config: FoundryTargetConfig) -> Result<Self, SeamError> {
        let http = Client::builder()
            .build()
            .map_err(|error| SeamError::Http(format!("HTTP client init failed: {error}")))?;
        Ok(Self { config, http })
    }

    fn endpoint(&self, path: &str) -> String {
        let base = self.config.base_url.as_str().trim_end_matches('/');
        format!("{base}{path}")
    }

    async fn post_json(&self, path: &str, body: Value) -> Result<Value, SeamError> {
        let url = self.endpoint(path);
        let resp = self
            .http
            .post(&url)
            .bearer_auth(&self.config.bearer_token)
            .json(&body)
            .send()
            .await
            .map_err(|error| {
                SeamError::Http(format!(
                    "POST {path} failed: {}",
                    redact_text(&error.to_string())
                ))
            })?;
        let status = resp.status();
        let payload: Value = resp.json().await.unwrap_or_else(|_| json!({}));
        if !status.is_success() {
            return Err(SeamError::Http(format!(
                "POST {path} returned HTTP {}: {}",
                status.as_u16(),
                redact_text(&payload.to_string())
            )));
        }
        Ok(payload)
    }

    pub async fn apply_action(
        &self,
        action: &str,
        input: Value,
        request_id: &str,
    ) -> Result<Value, SeamError> {
        self.post_json(
            "/ontology/actions",
            json!({
                "action": action,
                "input": input,
                "requestId": request_id,
                "organization": self.config.organization,
                "ontology": self.config.ontology,
            }),
        )
        .await
    }

    pub async fn query_objects(&self, query: Value) -> Result<Vec<Value>, SeamError> {
        let resp = self
            .post_json(
                "/ontology/query",
                json!({
                    "query": query,
                    "organization": self.config.organization,
                    "ontology": self.config.ontology,
                }),
            )
            .await?;
        if resp.get("cursor").is_some_and(|value| !value.is_null()) {
            return Err(SeamError::Validation(
                "incomplete governance query page".into(),
            ));
        }
        match resp.get("items") {
            Some(Value::Array(items)) => Ok(items.clone()),
            _ => Err(SeamError::Validation(
                "missing governance query items".into(),
            )),
        }
    }

    pub async fn call_function(&self, function: &str, input: Value) -> Result<Value, SeamError> {
        self.post_json(
            "/ontology/functions",
            json!({
                "function": function,
                "input": input,
                "organization": self.config.organization,
                "ontology": self.config.ontology,
            }),
        )
        .await
    }

    // A replacement host may have no local files. One exact set query covers
    // both ID schemes. Never proceed on an incomplete page or any returned row.
    pub(super) async fn require_absent_receipts(
        &self,
        current: &str,
        legacy: &str,
    ) -> Result<(), SeamError> {
        let items = self
            .query_objects(json!({
                "type": "ExecutionReceipt",
                "filter": {"op": "in", "property": "receiptId", "values": [current, legacy]},
                "limit": 2
            }))
            .await?;
        if items.is_empty() {
            return Ok(());
        }
        if items
            .iter()
            .any(|item| item.get("properties").unwrap_or(item)["receiptId"] == legacy)
        {
            return Err(SeamError::Validation(
                "Foundry contains a v1 receipt. Reconcile it across all executor hosts before cutover. Do not rerun host commands.".into(),
            ));
        }
        Err(SeamError::Validation(
            "intent already has an execution receipt or the lookup is ambiguous".into(),
        ))
    }

    pub(super) async fn find_receipt(
        &self,
        id: &str,
    ) -> Result<Option<RecordExecutionReceiptInput>, SeamError> {
        self.find_receipt_properties(id)
            .await?
            .map(serde_json::from_value)
            .transpose()
            .map_err(Into::into)
    }

    pub(super) async fn find_receipt_properties(
        &self,
        id: &str,
    ) -> Result<Option<Value>, SeamError> {
        let mut items = self
            .query_objects(json!({"type":"ExecutionReceipt", "where":{"receiptId":id}}))
            .await?;
        let Some(item) = items.pop() else {
            return Ok(None);
        };
        if !items.is_empty() {
            return Err(SeamError::Validation("ambiguous execution receipt".into()));
        }
        check_identity(&item, "ExecutionReceipt", "receiptId", id)?;
        Ok(Some(extract_properties(item)))
    }

    pub(super) async fn fetch_object(
        &self,
        object_type: &str,
        key: &str,
        id: &str,
    ) -> Result<Value, SeamError> {
        let mut items = self
            .query_objects(json!({ "type": object_type, "where": { (key): id } }))
            .await?;
        if items.len() != 1 {
            return Err(SeamError::Validation(format!(
                "expected exactly one {object_type}"
            )));
        }
        let item = items.remove(0);
        check_identity(&item, object_type, key, id)?;
        Ok(item)
    }

    async fn related<T: DeserializeOwned>(
        &self,
        object_type: &str,
        key: &str,
        id: Option<&str>,
    ) -> Result<Option<T>, SeamError> {
        let Some(id) = id else {
            return Ok(None);
        };
        let item = self.fetch_object(object_type, key, id).await?;
        Ok(Some(serde_json::from_value(extract_properties(item))?))
    }

    /// Fetches one StrategyDeployment and the evidence for its exact revision.
    pub async fn fetch_deployment_intent(
        &self,
        deployment_id: &str,
    ) -> Result<DeploymentIntentBundle, SeamError> {
        let dep = self
            .fetch_object("StrategyDeployment", "deploymentId", deployment_id)
            .await?;
        self.hydrate_deployment_intent(parse_deployment(dep)?, None, None)
            .await
    }

    /// Polls Foundry for all `StrategyDeployment` objects in actionable states
    /// (`Activating`, `SuspensionRequested`, `RetirementRequested`).
    pub async fn poll_actionable_intents(&self) -> Result<Vec<DeploymentIntentBundle>, SeamError> {
        let mut bundles = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for state in [
            DeploymentIntentKind::Activating.state_str(),
            DeploymentIntentKind::SuspensionRequested.state_str(),
            DeploymentIntentKind::RetirementRequested.state_str(),
        ] {
            let items = self
                .query_objects(json!({
                    "type": "StrategyDeployment",
                    "where": { "state": state }
                }))
                .await?;
            for item in items {
                let props = item.get("properties").unwrap_or(&item);
                if props["state"] != state {
                    return Err(SeamError::Validation(
                        "deployment state differs from query".into(),
                    ));
                }
                if !seen.insert(
                    props["deploymentId"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                ) {
                    return Err(SeamError::Validation(
                        "duplicate deploymentId in poll".into(),
                    ));
                }
                bundles.push(
                    self.hydrate_deployment_intent(parse_deployment(item)?, None, None)
                        .await?,
                );
            }
        }
        Ok(bundles)
    }

    pub(super) async fn strategy_version(
        &self,
        id: &str,
    ) -> Result<StrategyVersionRecord, SeamError> {
        let version = self
            .fetch_object("StrategyVersion", "versionId", id)
            .await?;
        Ok(serde_json::from_value(extract_properties(version))?)
    }

    // Read fresh objects at each boundary. The snapshot ID only selects a query:
    // a changed assessment must not redirect the executor to a different snapshot.
    // Receipt readback has already fetched the version alongside this deployment.
    pub(super) async fn hydrate_deployment_intent(
        &self,
        deployment: StrategyDeploymentRecord,
        pinned_snapshot_id: Option<&str>,
        stage_version: Option<StrategyVersionRecord>,
    ) -> Result<DeploymentIntentBundle, SeamError> {
        super::readback::next_revision(&deployment.revision)?;
        let version = async {
            match stage_version {
                Some(version) => Ok(version),
                None => {
                    self.strategy_version(&deployment.strategy_version_ref)
                        .await
                }
            }
        };
        let (readiness_resp, strategy_version, allocation_proposal, risk_assessment, risk_approval, pinned_snapshot) =
            tokio::try_join!(
                self.call_function(
                    "InspectDeploymentReadiness",
                    json!({ "deployment": { "type": "StrategyDeployment", "id": deployment.deployment_id } }),
                ),
                version,
                self.related::<AllocationProposalRecord>("AllocationProposal", "proposalId", deployment.allocation_proposal_ref.as_deref()),
                self.related::<RiskAssessmentRecord>("RiskAssessment", "assessmentId", deployment.risk_assessment_ref.as_deref()),
                self.related::<RiskApprovalRecord>("RiskApproval", "approvalId", deployment.approval_ref.as_deref()),
                self.related::<PortfolioSnapshotRecord>("PortfolioSnapshot", "snapshotId", pinned_snapshot_id),
            )?;
        let readiness: DeploymentReadiness = serde_json::from_value(
            readiness_resp
                .get("result")
                .cloned()
                .unwrap_or(readiness_resp),
        )?;
        let snapshot_ref = risk_assessment
            .as_ref()
            .map(|a| a.portfolio_snapshot_ref.as_str());
        let portfolio_snapshot = match pinned_snapshot {
            Some(snapshot) if snapshot_ref == Some(snapshot.snapshot_id.as_str()) => Some(snapshot),
            Some(_) => {
                return Err(SeamError::Validation(
                    "RiskAssessment changed portfolioSnapshotRef".into(),
                ))
            }
            None => {
                self.related("PortfolioSnapshot", "snapshotId", snapshot_ref)
                    .await?
            }
        };

        Ok(DeploymentIntentBundle {
            deployment,
            readiness,
            strategy_version,
            allocation_proposal,
            risk_assessment,
            risk_approval,
            portfolio_snapshot,
        })
    }
}

fn check_identity(item: &Value, ty: &str, key: &str, id: &str) -> Result<(), SeamError> {
    if id.trim().is_empty()
        || item.get("properties").unwrap_or(item)[key] != id
        || item
            .get("ref")
            .is_some_and(|r| r["type"] != ty || r["id"] != id)
    {
        return Err(SeamError::Validation(format!("{ty} identity mismatch")));
    }
    Ok(())
}

pub(super) fn parse_deployment(item: Value) -> Result<StrategyDeploymentRecord, SeamError> {
    let mut props = item
        .get("properties")
        .cloned()
        .unwrap_or_else(|| item.clone());
    let id = props["deploymentId"].as_str().unwrap_or_default();
    check_identity(&item, "StrategyDeployment", "deploymentId", id)?;
    let mut revision = None;
    for value in [item.get("revision"), props.get("revision")]
        .into_iter()
        .flatten()
    {
        let next = match value {
            Value::String(text) if !text.trim().is_empty() => text.clone(),
            Value::Number(n) if n.is_u64() => n.to_string(),
            _ => return Err(SeamError::Validation("invalid deployment revision".into())),
        };
        if revision
            .replace(next.clone())
            .is_some_and(|prior| prior != next)
        {
            return Err(SeamError::Validation(
                "conflicting deployment revisions".into(),
            ));
        }
    }
    props["revision"] = Value::String(
        revision.ok_or_else(|| SeamError::Validation("missing deployment revision".into()))?,
    );
    Ok(serde_json::from_value(props)?)
}

pub(super) fn extract_properties(obj: Value) -> Value {
    obj.get("properties").cloned().unwrap_or(obj)
}

/// Loads a `DeploymentIntentBundle` from an offline/fixture JSON file.
pub fn load_intent_file(path: &Path) -> Result<DeploymentIntentBundle, SeamError> {
    let bytes = read_bound_regular(path, MAX_FILE_BYTES)?;
    let bundle: DeploymentIntentBundle = serde_json::from_slice(&bytes)?;
    Ok(bundle)
}

/// Reads a Foundry Bearer token from inline string or token file.
pub fn resolve_bearer_token(
    inline: Option<String>,
    token_file: Option<&Path>,
) -> Result<String, SeamError> {
    if let Some(tok) = inline
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    {
        return Ok(tok);
    }
    if let Some(path) = token_file {
        let bytes = read_bound_regular(path, 64 * 1024)?;
        let content = std::str::from_utf8(&bytes)
            .map_err(|error| SeamError::Validation(format!("token file is not UTF-8: {error}")))?
            .trim()
            .to_string();
        if !content.is_empty() {
            return Ok(content);
        }
        return Err(SeamError::Validation("token file is empty".to_string()));
    }
    Err(SeamError::Validation(
        "Foundry target requires --token, --token-file, FOUNDRY_TOKEN, or FOUNDRY_TOKEN_FILE"
            .to_string(),
    ))
}
