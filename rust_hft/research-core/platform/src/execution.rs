//! Kubernetes/ACS Jobs and AgentSandbox use the same persisted task identity.
//! No ECS/ACK provisioning, GitHub run, or CI receipt appears in this contract.
use anyhow::{ensure, Context, Result};
use hft_research_worker_contracts::execution::{Backend, Profile};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use {
    crate::identity, crate::valid_digest, hft_research_worker_contracts::task::Lease,
    hft_research_worker_contracts::task::TaskSpec,
};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Acceptance {
    pub profile: Profile,
    pub ready: bool,
    pub process_tree_stop: bool,
    pub immutable_prepared_mount: bool,
    pub command_reattach: bool,
    pub artifact_readback: bool,
}

impl Acceptance {
    pub fn admit(&self, spec: &TaskSpec) -> Result<()> {
        spec.validate()?;
        ensure!(
            self.profile == spec.profile
                && self.ready
                && self.process_tree_stop
                && self.artifact_readback,
            "backend capability has not been accepted"
        );
        ensure!(
            self.profile.prepared_pvc.is_none() || self.immutable_prepared_mount,
            "shared storage compatibility unverified"
        );
        ensure!(
            self.profile.backend != Backend::AgentSandbox || self.command_reattach,
            "Sandbox command reconnect has not been verified"
        );
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ExecutionHandle {
    pub backend: Backend,
    pub cluster: String,
    pub namespace: String,
    pub name: String,
    pub uid: String,
    pub attempt: u32,
    pub fence: i64,
    pub task_id: String,
    pub request_sha256: String,
}

/// Public resource identity only. Credential bytes never enter the task ledger.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AttemptIdentityRef {
    pub secret_name: String,
    pub secret_uid: String,
    pub scope_sha256: String,
    pub native_evidence_sha256: String,
    pub data_sha256: String,
    pub attempt: u32,
    pub fence: i64,
    pub deadline_ms: i64,
    pub launch_lease: Lease,
}
impl AttemptIdentityRef {
    pub fn validate(&self, spec: &TaskSpec, lease: &Lease) -> Result<()> {
        ensure!(
            spec.kind == hft_research_worker_contracts::task::TaskKind::CexCampaign
                && self.secret_name == format!("{}-identity", resource_name(lease))
                && !self.secret_uid.is_empty()
                && self.secret_uid.len() <= 128
                && [
                    &self.scope_sha256,
                    &self.native_evidence_sha256,
                    &self.data_sha256
                ]
                .into_iter()
                .all(|v| valid_digest(v))
                && self.attempt == lease.attempt
                && self.fence == lease.fence
                && self.deadline_ms > 0,
            "late identity changed Attempt scope"
        );
        ensure!(
            self.launch_lease.task_id == lease.task_id
                && self.launch_lease.attempt == lease.attempt
                && self.launch_lease.fence == lease.fence
                && self.launch_lease.owner == lease.owner
                && self.launch_lease.expires_ms > 0,
            "late identity changed launch context"
        );
        Ok(())
    }
}

impl ExecutionHandle {
    pub fn validate(&self, lease: &Lease, spec: &TaskSpec) -> Result<()> {
        ensure!(
            self.backend == spec.profile.backend
                && self.cluster == spec.profile.cluster
                && self.namespace == spec.profile.namespace
                && !self.uid.is_empty(),
            "execution target changed"
        );
        ensure!(
            self.attempt == lease.attempt
                && self.fence == lease.fence
                && self.task_id == lease.task_id
                && self.request_sha256 == identity(spec)?
                && self.name == resource_name(lease),
            "execution identity changed"
        );
        Ok(())
    }
}

pub fn resource_name(lease: &Lease) -> String {
    format!(
        "research-{}-{}",
        lease.task_id.chars().take(24).collect::<String>(),
        lease.attempt
    )
}

fn task_label(task_id: &str) -> String {
    task_id.chars().take(40).collect()
}

pub fn render(spec: &TaskSpec, lease: &Lease, acceptance: &Acceptance) -> Result<Value> {
    acceptance.admit(spec)?;
    let context = hft_research_worker_contracts::task::AttemptContext {
        spec: spec.clone(),
        lease: lease.clone(),
    };
    context.validate()?;
    let context_json = serde_json::to_string(&context)?;
    ensure!(
        context_json.len() <= 64 * 1024,
        "Attempt context exceeds worker environment bound"
    );
    ensure!(
        valid_digest(&lease.task_id)
            && lease.task_id == spec.id()?
            && lease.attempt > 0
            && lease.fence > 0,
        "invalid launch lease"
    );
    let labels = json!({"monday.io/task": task_label(&lease.task_id), "monday.io/attempt": lease.attempt.to_string(), "monday.io/fence": lease.fence.to_string()});
    let annotations = json!({"monday.io/task-sha256": lease.task_id, "monday.io/request-sha256": spec.id()?, "monday.io/view-manifest-sha256": spec.view_manifest_sha256, "monday.io/acceptance-sha256": spec.profile.acceptance_sha256});
    let mut pod = json!({
        "metadata": {"labels": labels, "annotations": annotations},
        "spec": {
            "restartPolicy": "Never", "serviceAccountName": spec.profile.service_account,
            "automountServiceAccountToken": false,
            "nodeSelector": {"kubernetes.io/arch": spec.profile.architecture},
            "terminationGracePeriodSeconds": 30,
            "activeDeadlineSeconds": (spec.timeout_ms + 999) / 1000,
            "securityContext": {"runAsNonRoot": true, "runAsUser": 1000, "fsGroup": 1000, "seccompProfile": {"type": "RuntimeDefault"}},
            "containers": [{
                "name": "worker", "image": spec.image, "command": spec.command,
                "env": [
                    {"name": "MONDAY_ATTEMPT_CONTEXT", "value": context_json},
                    {"name": "MONDAY_TASK_ID", "value": lease.task_id},
                    {"name": "MONDAY_RUN_MANIFEST", "value": spec.run_manifest_sha256},
                    {"name": "MONDAY_ATTEMPT", "value": lease.attempt.to_string()},
                    {"name": "MONDAY_FENCE", "value": lease.fence.to_string()},
                    {"name": "MONDAY_VIEW_MANIFEST", "value": spec.view_manifest_sha256},
                    {"name": "MONDAY_OUTPUT_PREFIX", "value": format!("{}/{}/{}/", spec.output_prefix, lease.task_id, lease.attempt)}
                ],
                "resources": {"requests": {"cpu": format!("{}m", spec.profile.cpu_millis), "memory": format!("{}Mi", spec.profile.memory_mib)}, "limits": {"cpu": format!("{}m", spec.profile.cpu_millis), "memory": format!("{}Mi", spec.profile.memory_mib)}},
                "securityContext": {"allowPrivilegeEscalation": false, "readOnlyRootFilesystem": true, "capabilities": {"drop": ["ALL"]}},
                "volumeMounts": [{"name": "scratch", "mountPath": "/work"}]
            }],
            "volumes": [{"name": "scratch", "emptyDir": {"sizeLimit": format!("{}Mi", spec.profile.scratch_mib)}}]
        }
    });
    if spec.kind == hft_research_worker_contracts::task::TaskKind::CexCampaign {
        ensure!(
            spec.profile.gpu == 0 && spec.profile.backend != Backend::AgentSandbox,
            "native CEX Campaign requires admitted CPU Job compute"
        );
        pod["spec"]["nodeSelector"]["workload"] = json!("backtest");
        ensure!(
            spec.profile.scratch_mib > 8,
            "private configuration exceeds reserved scratch budget"
        );
        pod["spec"]["volumes"][0]["emptyDir"]["sizeLimit"] =
            json!(format!("{}Mi", spec.profile.scratch_mib - 8));
        pod["spec"]["volumes"]
            .as_array_mut()
            .unwrap()
            .push(json!({"name":"private-state","emptyDir":{"sizeLimit":"8Mi"}}));
        // Native scientific libraries use temporary files. Both mount points
        // share one bounded volume, not two independent scratch allocations.
        pod["spec"]["containers"][0]["volumeMounts"]
            .as_array_mut()
            .unwrap()
            .push(json!({"name":"scratch", "mountPath":"/tmp"}));
        let mounts = pod["spec"]["containers"][0]["volumeMounts"]
            .as_array_mut()
            .unwrap();
        mounts.push(json!({"name":"private-state","mountPath":"/config","subPath":"config","readOnly":true}));
        mounts.push(json!({"name":"private-state","mountPath":"/identity","subPath":"identity","readOnly":true}));
    }
    if let Some(pvc) = &spec.profile.prepared_pvc {
        pod["spec"]["volumes"].as_array_mut().unwrap().push(
            json!({"name":"prepared", "persistentVolumeClaim":{"claimName":pvc,"readOnly":true}}),
        );
        pod["spec"]["containers"][0]["volumeMounts"]
            .as_array_mut()
            .unwrap()
            .push(json!({"name":"prepared","mountPath":"/prepared","readOnly":true}));
    }
    if let Some(secret) = &spec.profile.worker_secret {
        if spec.kind == hft_research_worker_contracts::task::TaskKind::CexCampaign {
            pod["spec"]["volumes"].as_array_mut().unwrap().push(json!({"name":"configuration-inputs","secret":{"secretName":secret,"defaultMode":288}}));
            pod["spec"]["initContainers"] = json!([{
                "name":"stage-configuration", "image":spec.image, "command":[spec.command[0],"--stage-configuration"],
                "env":[{"name":"MONDAY_ATTEMPT_CONTEXT","value":context_json}],
                "resources":pod["spec"]["containers"][0]["resources"],
                "securityContext":pod["spec"]["containers"][0]["securityContext"],
                "volumeMounts":[{"name":"configuration-inputs","mountPath":"/configuration-inputs","readOnly":true},{"name":"private-state","mountPath":"/private-state"}]
            }]);
            // The controlled launcher supplies a separate exact per-Attempt
            // identity mount. No caller credential or static Secret can do so.
        } else {
            pod["spec"]["volumes"]
                .as_array_mut()
                .unwrap()
                .push(json!({"name":"identity","secret":{"secretName":secret,"defaultMode":288}}));
            pod["spec"]["containers"][0]["volumeMounts"]
                .as_array_mut()
                .unwrap()
                .push(json!({"name":"identity","mountPath":"/config","readOnly":true}));
        }
    }
    match spec.profile.backend {
        Backend::KubernetesJob | Backend::AcsJob => {
            if spec.profile.backend == Backend::AcsJob {
                pod["metadata"]["labels"]["alibabacloud.com/compute-class"] =
                    json!("general-purpose");
            }
            Ok(
                json!({"apiVersion":"batch/v1","kind":"Job","metadata":{"name":resource_name(lease),"namespace":spec.profile.namespace,"labels":labels,"annotations":annotations},"spec":{"backoffLimit":0,"activeDeadlineSeconds":(spec.timeout_ms + 999) / 1000,"template":pod}}),
            )
        }
        Backend::AgentSandbox => {
            // This is a CRD lifecycle adapter, not an invented Rust E2B SDK.
            // Native provider command/event APIs remain behind acceptance.
            pod["metadata"]["labels"]["alibabacloud.com/compute-class"] = json!("agent-sandbox");
            Ok(
                json!({"apiVersion":"agents.kruise.io/v1alpha1","kind":"Sandbox","metadata":{"name":resource_name(lease),"namespace":spec.profile.namespace,"labels":labels,"annotations":annotations},"spec":{"runtimes":[{"name":"agent-runtime"}],"template":pod}}),
            )
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Observation {
    Pending,
    Running,
    Succeeded,
    Failed,
    Gone,
}

/// Compare exact CPU resource quantities. This pure check grants no admission
/// and performs no provider or ledger operation.
pub fn verify_cpu_resources(container: &Value, profile: &Profile) -> Result<()> {
    for section in ["requests", "limits"] {
        let map = container["resources"][section]
            .as_object()
            .context("worker resource contract missing")?;
        ensure!(
            map.len() == 2 && map.contains_key("cpu") && map.contains_key("memory"),
            "unadmitted worker resource"
        );
        let cpu = map["cpu"].as_str().context("CPU quantity missing")?;
        ensure!(cpu.len() <= 32, "CPU quantity exceeds bound");
        let millis = if let Some(value) = cpu.strip_suffix('m') {
            value.parse::<u64>()?
        } else {
            let (whole, fraction) = cpu.split_once('.').unwrap_or((cpu, ""));
            ensure!(
                fraction.len() <= 3 && fraction.bytes().all(|c| c.is_ascii_digit()),
                "invalid CPU quantity"
            );
            let whole = whole
                .parse::<u64>()?
                .checked_mul(1000)
                .context("CPU quantity overflow")?;
            let sub = if fraction.is_empty() {
                0
            } else {
                fraction
                    .parse::<u64>()?
                    .checked_mul(10_u64.pow(u32::try_from(3 - fraction.len())?))
                    .context("CPU quantity overflow")?
            };
            whole.checked_add(sub).context("CPU quantity overflow")?
        };
        let bytes = quantity_bytes(map["memory"].as_str().context("memory quantity missing")?)?;
        ensure!(
            millis == u64::from(profile.cpu_millis)
                && bytes == u64::from(profile.memory_mib) * 1024 * 1024,
            "worker resources exceed signed profile"
        );
    }
    Ok(())
}

fn quantity_bytes(value: &str) -> Result<u64> {
    ensure!(value.len() <= 32, "memory quantity exceeds bound");
    for (suffix, multiplier) in [("Mi", 1024_u64 * 1024), ("Gi", 1024_u64 * 1024 * 1024)] {
        if let Some(number) = value.strip_suffix(suffix) {
            return number
                .parse::<u64>()?
                .checked_mul(multiplier)
                .context("memory overflow");
        }
    }
    Ok(value.parse::<u64>()?)
}
