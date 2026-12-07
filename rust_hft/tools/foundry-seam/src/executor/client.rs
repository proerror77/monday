//! Namespace-aware pull-only Foundry HTTP client and intent/token loaders.

use super::types::{
    AllocationProposalRecord, DeploymentIntentBundle, DeploymentIntentKind, DeploymentReadiness,
    FoundryTargetConfig, PersistedExecutionReceipt, PortfolioSnapshotRecord, RiskApprovalRecord,
    RiskAssessmentRecord, StrategyDeploymentRecord, StrategyVersionRecord, MAX_FILE_BYTES,
};
use crate::redact::redact_text;
use crate::SeamError;
use hft_fs_safety::read_bound_regular;
use reqwest::Client;
use serde_json::{json, Value};
use std::path::Path;

pub(crate) async fn submit_persisted_receipt(
    client: &FoundryHttpClient,
    persisted: &PersistedExecutionReceipt,
) -> Result<(), SeamError> {
    let receipt_req_id = format!("{}:receipt", persisted.idempotency_key);
    let receipt_input = serde_json::to_value(&persisted.receipt_input)?;
    client
        .apply_action("RecordExecutionReceipt", receipt_input, &receipt_req_id)
        .await?;

    let confirm_req_id = format!("{}:confirm", persisted.idempotency_key);
    client
        .apply_action(
            persisted.confirmation_action.action_name(),
            persisted.confirmation_action.to_foundry_input(),
            &confirm_req_id,
        )
        .await?;
    Ok(())
}


/// Namespace-aware pull-only HTTP client matching `solution-v2/integrations/foundry-target.mjs`.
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
            .map_err(|error| SeamError::Http(format!("POST {path} failed: {}", redact_text(&error.to_string()))))?;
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
        let items = resp
            .get("items")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        Ok(items)
    }

    pub async fn call_function(&self, function: &str, input: Value) -> Result<Value, SeamError> {
        self.post_json(
            "/ontology/functions",
            json!({
                "function": function,
                "input": input,
                "ontology": self.config.ontology,
            }),
        )
        .await
    }

    async fn fetch_object(&self, object_type: &str, id: &str) -> Result<Option<Value>, SeamError> {
        let items = self
            .query_objects(json!({ "type": object_type, "where": { "id": id } }))
            .await?;
        Ok(items.into_iter().next())
    }

    /// Fetches one `StrategyDeployment` and its full governance readiness proof from Foundry.
    pub async fn fetch_deployment_intent(
        &self,
        deployment_id: &str,
    ) -> Result<DeploymentIntentBundle, SeamError> {
        let dep_obj = self
            .fetch_object("StrategyDeployment", deployment_id)
            .await?
            .ok_or_else(|| {
                SeamError::Http(format!("StrategyDeployment '{deployment_id}' not found"))
            })?;
        self.hydrate_deployment_intent(dep_obj).await
    }

    /// Polls Foundry for all `StrategyDeployment` objects in actionable states
    /// (`Activating`, `SuspensionRequested`, `RetirementRequested`).
    pub async fn poll_actionable_intents(&self) -> Result<Vec<DeploymentIntentBundle>, SeamError> {
        let mut bundles = Vec::new();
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
                bundles.push(self.hydrate_deployment_intent(item).await?);
            }
        }
        Ok(bundles)
    }

    async fn hydrate_deployment_intent(
        &self,
        dep_obj: Value,
    ) -> Result<DeploymentIntentBundle, SeamError> {
        let revision = dep_obj
            .get("revision")
            .and_then(|v| {
                v.as_str()
                    .map(str::to_string)
                    .or_else(|| v.as_u64().map(|n| n.to_string()))
            })
            .or_else(|| {
                dep_obj
                    .get("properties")
                    .and_then(|p| p.get("revision"))
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .unwrap_or_else(|| "1".to_string());

        let mut props = dep_obj
            .get("properties")
            .cloned()
            .unwrap_or_else(|| dep_obj.clone());
        if let Some(map) = props.as_object_mut() {
            map.entry("revision".to_string())
                .or_insert_with(|| Value::String(revision));
        }
        let deployment: StrategyDeploymentRecord = serde_json::from_value(props)?;

        let readiness_resp = self
            .call_function(
                "InspectDeploymentReadiness",
                json!({ "deployment": { "type": "StrategyDeployment", "id": deployment.deployment_id } }),
            )
            .await?;
        let readiness_val = readiness_resp
            .get("result")
            .cloned()
            .unwrap_or(readiness_resp);
        let readiness: DeploymentReadiness = serde_json::from_value(readiness_val)?;

        let sv_obj = self
            .fetch_object("StrategyVersion", &deployment.strategy_version_ref)
            .await?
            .ok_or_else(|| {
                SeamError::Http(format!(
                    "StrategyVersion '{}' not found",
                    deployment.strategy_version_ref
                ))
            })?;
        let strategy_version: StrategyVersionRecord =
            serde_json::from_value(extract_properties(sv_obj))?;

        let allocation_proposal = match deployment.allocation_proposal_ref.as_deref() {
            Some(id) => self
                .fetch_object("AllocationProposal", id)
                .await?
                .map(|o| serde_json::from_value::<AllocationProposalRecord>(extract_properties(o)))
                .transpose()?,
            None => None,
        };
        let risk_assessment = match deployment.risk_assessment_ref.as_deref() {
            Some(id) => self
                .fetch_object("RiskAssessment", id)
                .await?
                .map(|o| serde_json::from_value::<RiskAssessmentRecord>(extract_properties(o)))
                .transpose()?,
            None => None,
        };
        let risk_approval = match deployment.approval_ref.as_deref() {
            Some(id) => self
                .fetch_object("RiskApproval", id)
                .await?
                .map(|o| serde_json::from_value::<RiskApprovalRecord>(extract_properties(o)))
                .transpose()?,
            None => None,
        };
        let portfolio_snapshot = match risk_assessment
            .as_ref()
            .map(|a| a.portfolio_snapshot_ref.as_str())
        {
            Some(id) => self
                .fetch_object("PortfolioSnapshot", id)
                .await?
                .map(|o| serde_json::from_value::<PortfolioSnapshotRecord>(extract_properties(o)))
                .transpose()?,
            None => None,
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

fn extract_properties(obj: Value) -> Value {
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
    if let Some(tok) = inline.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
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
