//! Standalone research reconciler. PG is authority; provider I/O is bounded;
//! no dependency on workflow_run, Actions artifacts, or CI resource controllers.
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::{future::Future, pin::Pin, time::Duration};

use {
    crate::execution::Kubernetes,
    crate::execution::Observation,
    crate::orchestrator::State,
    crate::orchestrator::Task,
    crate::postgres::{Ledger, LockedTask},
    crate::sha256,
    hft_research_worker_contracts::execution::Backend,
    hft_research_worker_contracts::task::ResultReceipt,
};

type LeasePulse<S> = Pin<Box<dyn Future<Output = Result<Option<S>>> + Send>>;

/// Keep a readback alive while its committed snapshot can be renewed. An
/// unsuccessful renewal drops the in-flight HTTP future without applying it.
async fn readback_with_heartbeats<S: Clone, T>(
    snapshot: &mut S,
    reads: impl Future<Output = Result<T>>,
    period: Duration,
    mut renew: impl FnMut(S) -> LeasePulse<S>,
) -> Result<Option<T>> {
    tokio::pin!(reads);
    let mut pulse = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
    pulse.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            result = &mut reads => return result.map(Some),
            _ = pulse.tick() => {
                let Some(next) = renew(snapshot.clone()).await? else {
                    return Ok(None);
                };
                *snapshot = next;
            }
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceConfig {
    pub owner: String,
    pub cluster: String,
    pub kubernetes_endpoint: String,
    pub kubernetes_ca_file: String,
    pub kubernetes_token_file: String,
    pub artifact_gateway: String,
    pub artifact_token_file: String,
    pub build_oss: crate::build_objects::OssLocation,
    pub build_oss_session_file: std::path::PathBuf,
    #[serde(default)]
    pub artifact_tls: hft_research_worker_io::transport::TlsConfig,
    pub lease_ms: i64,
    pub agent_api: Option<crate::agent_api::AgentApiConfig>,
    #[serde(default)]
    pub ontology_gateway: Option<crate::ontology::gateway::OntologyGatewayConfig>,
    #[serde(default)]
    pub attempt_identity: Option<crate::artifact_identity::AttemptIdentityConfig>,
    #[serde(default)]
    pub terminal_retirement: crate::retirement::RetirementConfig,
}

/// Gateway credentials are controller-only, scoped to result prefix readback.
/// Workers have separate per-attempt write credentials via the identity broker.
pub struct ArtifactGateway {
    client: reqwest::Client,
    base: reqwest::Url,
    token: String,
}

/// Request-local verified bytes and parsed evidence are reused through the
/// terminal transaction. A later poll starts its own independent readback.
#[derive(Debug)]
pub struct ResultReadback {
    receipt: ResultReceipt,
    campaign: Option<hft_research_worker_contracts::campaign_result::CexCampaignResultReceipt>,
}

impl ArtifactGateway {
    #[cfg(test)]
    pub(crate) fn retirement_fixture(endpoint: &str) -> Result<Self> {
        let base = reqwest::Url::parse(endpoint)?;
        ensure!(
            base.scheme() == "http" && base.host_str() == Some("127.0.0.1"),
            "fixture must be loopback"
        );
        Ok(Self {
            client: reqwest::Client::builder().no_proxy().build()?,
            base,
            token: "fixture".into(),
        })
    }
    pub fn new(endpoint: &str, token: String) -> Result<Self> {
        Self::with_tls(
            endpoint,
            token,
            &hft_research_worker_io::transport::TlsConfig::default(),
        )
    }
    pub fn with_tls(
        endpoint: &str,
        token: String,
        tls: &hft_research_worker_io::transport::TlsConfig,
    ) -> Result<Self> {
        let base = reqwest::Url::parse(endpoint)?;
        ensure!(
            base.scheme() == "https"
                && base.username().is_empty()
                && base.password().is_none()
                && base.query().is_none()
                && base.fragment().is_none()
                && base.host_str().is_some()
                && base.path().ends_with('/'),
            "invalid artifact gateway"
        );
        ensure!(!token.is_empty(), "missing artifact identity");
        Ok(Self {
            client: tls.client(std::time::Duration::from_secs(15), true)?,
            base,
            token,
        })
    }

    pub(crate) async fn get(&self, key: &str, max_bytes: u64) -> Result<Option<Vec<u8>>> {
        ensure!(
            key.starts_with("research/")
                && !key.contains("..")
                && key
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"/-_.".contains(&c)),
            "unsafe artifact key"
        );
        self.get_key(key, max_bytes).await
    }

    /// Only the finite, PG-bound Source family receipt grammar admits '='.
    pub(crate) async fn family_receipt(&self, family: &str, sequence: u64) -> Result<Vec<u8>> {
        let key = crate::retirement::source_receipt_key(family, sequence)?;
        self.get_key(&key, 1024 * 1024)
            .await?
            .context("published Source receipt missing")
    }

    async fn get_key(&self, key: &str, max_bytes: u64) -> Result<Option<Vec<u8>>> {
        let mut response = self
            .client
            .get(self.base.join(key)?)
            .bearer_auth(&self.token)
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("artifact gateway unavailable"))?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        response = response
            .error_for_status()
            .map_err(|_| anyhow::anyhow!("artifact gateway rejected readback"))?;
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| anyhow::anyhow!("artifact gateway interrupted"))?
        {
            ensure!(
                bytes.len() as u64 + chunk.len() as u64 <= max_bytes,
                "artifact exceeds readback bound"
            );
            bytes.extend_from_slice(&chunk);
        }
        Ok(Some(bytes))
    }

    pub async fn receipt(&self, task: &Task) -> Result<Option<ResultReadback>> {
        let key = format!(
            "{}/{}/{}/receipt.json",
            task.spec.output_prefix, task.id, task.attempt
        );
        let Some(bytes) = self.get(&key, 1024 * 1024).await? else {
            return Ok(None);
        };
        let receipt: ResultReceipt = serde_json::from_slice(&bytes)?;
        receipt.validate(
            &task.spec,
            task.lease.as_ref().context("receipt without lease")?,
        )?;
        // Prepared blocks are checked on the exact bytes being decoded. Reuse
        // that readback within this receipt, including its object key and size.
        let mut verified = std::collections::BTreeSet::new();
        let mut campaign = None;
        if task.spec.kind == hft_research_worker_contracts::task::TaskKind::CexCampaign {
            let artifact = receipt
                .artifacts
                .iter()
                .find(|a| a.key.ends_with("/cex-campaign.json"))
                .context("Campaign result lacks native evidence receipt")?;
            ensure!(
                artifact.bytes <= 16 * 1024 * 1024,
                "Campaign evidence receipt exceeds bound"
            );
            let bytes = self
                .get(&artifact.key, artifact.bytes)
                .await?
                .context("Campaign evidence receipt missing")?;
            ensure!(
                bytes.len() as u64 == artifact.bytes && sha256(&bytes) == artifact.sha256,
                "Campaign evidence receipt changed"
            );
            let science: hft_research_worker_contracts::campaign_result::CexCampaignResultReceipt =
                serde_json::from_slice(&bytes)?;
            science.validate(&task.spec, &receipt.artifacts)?;
            for round in &science.rounds {
                let archive = receipt
                    .artifacts
                    .iter()
                    .find(|a| **a == round.result_zip.artifact)
                    .context("native archive missing from fixed result")?;
                self.verify_native_archive(archive, &round.entries).await?;
                verified.insert((&archive.key, &archive.sha256, archive.bytes));
            }
            campaign = Some(science);
            verified.insert((&artifact.key, &artifact.sha256, artifact.bytes));
        }
        if let Some(view) = &receipt.prepared_view {
            let mut orders = std::collections::BTreeMap::<
                hft_cex_research_input::data::Exit,
                hft_cex_research_input::data::BlockOrder,
            >::new();
            for block in &view.blocks {
                let artifact = receipt
                    .artifacts
                    .iter()
                    .find(|a| a.sha256 == block.sha256 && a.bytes == block.bytes)
                    .context("prepared coverage incomplete")?;
                let bytes = self
                    .get(&artifact.key, block.bytes)
                    .await?
                    .context("prepared block missing")?;
                ensure!(
                    bytes.len() as u64 == block.bytes && sha256(&bytes) == block.sha256,
                    "prepared block changed during publication"
                );
                let typed = hft_cex_research_input::prepared::decode(&bytes)?;
                hft_cex_research_input::data::validate_block(&typed, block, &view.spec)?;
                orders
                    .entry(block.exit.clone())
                    .or_default()
                    .observe(&typed)?;
                verified.insert((&artifact.key, &artifact.sha256, artifact.bytes));
            }
        }
        // Other keys are independently read even when their digests match.
        // This set is request-local; a later receipt/launch starts fresh.
        for artifact in receipt.artifacts.iter().chain(receipt.checkpoint.iter()) {
            ensure!(
                artifact.bytes <= 4 * 1024 * 1024 * 1024,
                "artifact exceeds admitted readback limit"
            );
            if !verified.contains(&(&artifact.key, &artifact.sha256, artifact.bytes)) {
                self.verify_artifact(artifact).await?;
            }
        }
        Ok(Some(ResultReadback { receipt, campaign }))
    }

    pub async fn checkpoint(&self, task: &Task) -> Result<Option<crate::orchestrator::Checkpoint>> {
        let key = format!(
            "{}/{}/{}/checkpoint.json",
            task.spec.output_prefix, task.id, task.attempt
        );
        let Some(bytes) = self.get(&key, 1024 * 1024).await? else {
            return Ok(None);
        };
        let checkpoint: crate::orchestrator::Checkpoint = serde_json::from_slice(&bytes)?;
        checkpoint.validate(
            &task.spec,
            task.lease.as_ref().context("checkpoint lacks lease")?,
        )?;
        self.verify_artifact(&checkpoint.artifact).await?;
        Ok(Some(checkpoint))
    }

    pub(crate) async fn verify_artifact(
        &self,
        artifact: &hft_research_worker_contracts::task::Artifact,
    ) -> Result<()> {
        use sha2::{Digest, Sha256};
        let mut response = self
            .client
            .get(self.base.join(&artifact.key)?)
            .bearer_auth(&self.token)
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("artifact readback unavailable"))?
            .error_for_status()
            .map_err(|_| anyhow::anyhow!("artifact readback rejected"))?;
        let mut hash = Sha256::new();
        let mut count = 0_u64;
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| anyhow::anyhow!("artifact readback interrupted"))?
        {
            count = count
                .checked_add(chunk.len() as u64)
                .context("artifact size overflow")?;
            ensure!(count <= artifact.bytes, "artifact too large");
            hash.update(&chunk);
        }
        ensure!(
            count == artifact.bytes && format!("{:x}", hash.finalize()) == artifact.sha256,
            "artifact integrity failure"
        );
        Ok(())
    }

    async fn verify_native_archive(
        &self,
        artifact: &hft_research_worker_contracts::task::Artifact,
        entries: &[hft_research_worker_contracts::campaign_result::ArchiveEntry],
    ) -> Result<()> {
        use sha2::{Digest, Sha256};
        use std::io::Write;
        ensure!(
            artifact.bytes > 0 && artifact.bytes <= 512 * 1024 * 1024,
            "native archive exceeds gateway budget"
        );
        let mut response = self
            .client
            .get(self.base.join(&artifact.key)?)
            .bearer_auth(&self.token)
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("native archive readback unavailable"))?
            .error_for_status()
            .map_err(|_| anyhow::anyhow!("native archive readback rejected"))?;
        let mut file = tempfile::NamedTempFile::new()?;
        let mut digest = Sha256::new();
        let mut count = 0_u64;
        while let Some(bytes) = response
            .chunk()
            .await
            .map_err(|_| anyhow::anyhow!("native archive readback interrupted"))?
        {
            count = count
                .checked_add(bytes.len() as u64)
                .context("native archive size overflow")?;
            ensure!(count <= artifact.bytes, "native archive size changed");
            digest.update(&bytes);
            file.write_all(&bytes)?;
        }
        ensure!(
            count == artifact.bytes && format!("{:x}", digest.finalize()) == artifact.sha256,
            "native archive content changed"
        );
        file.as_file().sync_all()?;
        hft_research_worker_io::archive::verify_archive_entries(
            file.reopen()?,
            entries,
            512 * 1024 * 1024,
        )?;
        Ok(())
    }
}

pub struct Reconciler {
    pub ledger: Ledger,
    pub kubernetes: Kubernetes,
    pub artifacts: ArtifactGateway,
    pub build_oss: crate::build_objects::OssLocation,
    pub build_oss_session_file: std::path::PathBuf,
    pub owner: String,
    pub lease_ms: i64,
    pub issuer: Option<crate::artifact_identity::AttemptIdentityIssuer>,
}

impl Reconciler {
    async fn readback<T, F: Future<Output = Result<T>>>(
        &self,
        locked: LockedTask,
        read: impl FnOnce(Task) -> F,
    ) -> Result<Option<(LockedTask, T)>> {
        let mut snapshot = locked.release_for_readback().await?;
        let reads = read(snapshot.task().clone());
        let period = Duration::from_millis((self.lease_ms / 3).clamp(1, 10_000) as u64);
        let ledger = self.ledger.clone();
        let lease_ms = self.lease_ms;
        let Some(result) =
            readback_with_heartbeats(&mut snapshot, reads, period, move |expected| {
                let ledger = ledger.clone();
                Box::pin(async move { ledger.renew_readback_lease(&expected, lease_ms).await })
            })
            .await?
        else {
            return Ok(None);
        };
        Ok(self
            .ledger
            .reacquire_readback(&snapshot)
            .await?
            .map(|locked| (locked, result)))
    }
    /// One bounded reconciliation. Caller waits interruptibly between polls.
    pub async fn tick(&self) -> Result<bool> {
        let Some(mut locked) = self.ledger.lock_next(&self.owner, self.lease_ms).await? else {
            return Ok(false);
        };
        println!("{}", event(&locked.task.id, "reconcile_started"));
        let native_deadline = locked.native_request_deadline_ms().await?;
        let now = locked.refresh_clock().await?;
        if let Some(deadline) = native_deadline.filter(|deadline| *deadline > now) {
            if let Some(current) = locked.task.deadline_ms {
                locked.task.deadline_ms = Some(current.min(deadline));
            }
        } else {
            locked.task.stop(State::Cancelled, false)?;
        }
        locked.task.expire(locked.now_ms)?;
        if self.ledger.admission(&locked.task.spec).await?.is_none() {
            locked.task.stop(State::Cancelled, false)?;
        }
        if locked.task.state == State::Stopping {
            let task = locked.task.clone();
            let lease = locked
                .task
                .lease
                .as_ref()
                .context("stop lacks execution lease")?
                .clone();
            let mut mutation =
                crate::provider_operations::ProviderMutation::new(self.ledger.clone(), locked);
            if self
                .kubernetes
                .stop(&task.spec, &lease, task.execution.as_ref(), &mut mutation)
                .await?
                == crate::execution::StopOutcome::Stopped
            {
                if task.spec.kind == hft_research_worker_contracts::task::TaskKind::CexCampaign {
                    let issuer = self
                        .issuer
                        .as_ref()
                        .context("Campaign cleanup lacks controlled issuer")?;
                    let issued = mutation
                        .locked_mut()
                        .await?
                        .recover_attempt_identity_for_cleanup(issuer)
                        .await?;
                    if self
                        .kubernetes
                        .cleanup_attempt_identity(
                            &task.spec,
                            &lease,
                            task.attempt_identity.as_ref(),
                            issued.as_ref(),
                            &mut mutation,
                        )
                        .await?
                        == crate::execution::StopOutcome::AwaitingEvidence
                    {
                        mutation
                            .into_locked()
                            .await?
                            .commit("identity_cleanup_pending")
                            .await?;
                        return Ok(true);
                    }
                    if let Some(issued) = issued {
                        issuer.cleanup(issued)?;
                    }
                }
                locked = mutation.into_locked().await?;
                if self.ledger.admission(&locked.task.spec).await?.is_none() {
                    locked.task.stop(State::Cancelled, false)?;
                }
                locked.task.stopped(lease.attempt, lease.fence)?;
            } else {
                locked = mutation.into_locked().await?;
            }
            locked.commit("stop_reconciled").await?;
            return Ok(true);
        }
        if locked.task.state == State::Launching {
            let Some((current, ())) = self
                .readback(locked, |task| async move {
                    let build = self.ledger.build_for_task(&task).await?;
                    crate::build_objects::BuildReader::from_file(
                        &self.build_oss,
                        &self.build_oss_session_file,
                    )?
                    .verify_build(&build)
                    .await
                })
                .await?
            else {
                return Ok(true);
            };
            locked = current;
            let mut lease = locked
                .task
                .lease
                .as_ref()
                .context("launch readback lost its lease")?
                .clone();
            let now = locked.refresh_clock().await?;
            if locked.task.expire(now)? {
                locked.commit("build_readback_expired").await?;
                return Ok(true);
            }
            lease = locked.task.heartbeat(&lease, now, self.lease_ms)?;
            if !self
                .ledger
                .admits_launch(
                    &locked.task.spec,
                    locked.task.deadline_ms.context("launch lacks deadline")? - now,
                )
                .await?
            {
                locked.task.stop(State::Cancelled, false)?;
                locked.commit("launch_admission_revoked").await?;
                return Ok(true);
            }
            let acceptance = self.ledger.acceptance(&locked.task.spec).await?;
            let issued =
                if locked.task.spec.kind
                    == hft_research_worker_contracts::task::TaskKind::CexCampaign
                {
                    Some(
                        locked
                            .issue_attempt_identity(self.issuer.as_ref().context(
                                "native Campaign requires controlled per-Attempt issuer",
                            )?)
                            .await?,
                    )
                } else {
                    None
                };
            let task = locked.task.clone();
            let remaining_ms = task.deadline_ms.context("launch lacks deadline")? - locked.now_ms;
            let mut mutation =
                crate::provider_operations::ProviderMutation::new(self.ledger.clone(), locked);
            let outcome = self
                .kubernetes
                .launch(
                    &task,
                    &acceptance,
                    remaining_ms,
                    issued.as_ref(),
                    &mut mutation,
                )
                .await?;
            locked = mutation.into_locked().await?;
            let (handle, attempt_identity) = match outcome {
                crate::execution::LaunchOutcome::Ready(handle, identity) => {
                    (handle, identity.map(|reference| *reference))
                }
                crate::execution::LaunchOutcome::AwaitingEvidence => {
                    locked.commit("provider_create_unknown").await?;
                    return Ok(true);
                }
                crate::execution::LaunchOutcome::Rejected => {
                    locked.task.stop(State::Failed, false)?;
                    locked.commit("provider_create_rejected_or_unsent").await?;
                    return Ok(true);
                }
            };
            locked.task.attempt_identity = attempt_identity;
            let now = locked.refresh_clock().await?;
            if locked.task.expire(now)? || locked.task.state != State::Launching {
                // Resource identity is still recovered by name during stopping.
                locked.commit("launch_expired").await?;
                return Ok(true);
            }
            locked.task.launched(&lease, now, handle)?;
            // Commit Running before worker admission or a second provider call.
            locked.commit("launched").await?;
            return Ok(true);
        }
        let Some((current, (observed, readback, checkpoint))) = self
            .readback(locked, |task| async move {
                let handle = task
                    .execution
                    .as_ref()
                    .context("missing execution handle")?;
                let observed = self.kubernetes.observe(handle).await?;
                let mut readback = None;
                let mut checkpoint = None;
                if !matches!(observed, Observation::Failed | Observation::Gone) {
                    let complete = observed == Observation::Succeeded
                        || task.spec.profile.backend == Backend::AgentSandbox;
                    if complete {
                        readback = self.artifacts.receipt(&task).await?;
                    }
                    if readback.is_none() {
                        checkpoint = self.artifacts.checkpoint(&task).await?;
                    }
                }
                Ok((observed, readback, checkpoint))
            })
            .await?
        else {
            return Ok(true);
        };
        locked = current;
        let mut lease = locked
            .task
            .lease
            .as_ref()
            .context("execution readback lost its lease")?
            .clone();
        match observed {
            Observation::Failed | Observation::Gone => locked.task.stop(State::Failed, true)?,
            Observation::Succeeded | Observation::Running | Observation::Pending => {
                if let Some(readback) = readback {
                    if let Some(science) = &readback.campaign {
                        self.ledger
                            .validate_campaign_result(&locked.task, science)
                            .await?;
                    }
                    let now = locked.refresh_clock().await?;
                    if !locked.task.expire(now)? {
                        locked.task.stage_result(&lease, now, readback.receipt)?;
                    }
                }
                if locked.task.state == State::Running {
                    if let Some(checkpoint) = checkpoint {
                        let now = locked.refresh_clock().await?;
                        if !locked.task.expire(now)? {
                            locked.task.stage_checkpoint(&lease, now, checkpoint)?;
                        }
                    }
                }
                if locked.task.state == State::Running {
                    let now = locked.refresh_clock().await?;
                    if !locked.task.expire(now)? {
                        lease = locked.task.heartbeat(&lease, now, self.lease_ms)?;
                        ensure!(
                            lease.owner == self.owner,
                            "cannot renew another owner's live lease"
                        );
                    }
                }
            }
        }
        locked.commit("execution_reconciled").await?;
        Ok(true)
    }
}

pub fn read_secret(path: &str) -> Result<String> {
    use std::io::Read;
    let metadata = std::fs::metadata(path)?;
    ensure!(
        metadata.is_file() && metadata.len() <= 64 * 1024,
        "unbounded secret file"
    );
    let mut secret = String::new();
    std::fs::File::open(path)?
        .take(64 * 1024 + 1)
        .read_to_string(&mut secret)?;
    ensure!(
        secret.len() <= 64 * 1024 && !secret.trim().is_empty(),
        "invalid secret file"
    );
    Ok(secret.trim().into())
}

pub fn event(task_id: &str, stage: &str) -> serde_json::Value {
    serde_json::json!({"schema":"monday.research_event.v2","task_id":task_id,"stage":stage})
}

pub fn config_identity(config: &ServiceConfig) -> Result<String> {
    Ok(sha256(&serde_json::to_vec(config)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use hft_cex_research_input::{
        data::{
            BlockRef, DataViewSpec, Exit, FeatureFrame, PublishedView, Split, TypedBlock, Window,
        },
        identity, prepared,
    };
    use std::{collections::BTreeMap, sync::Arc};
    use {
        crate::orchestrator::Task, crate::sha256,
        hft_research_worker_contracts::execution::Backend,
        hft_research_worker_contracts::execution::Profile,
        hft_research_worker_contracts::task::Artifact,
        hft_research_worker_contracts::task::TaskKind,
        hft_research_worker_contracts::task::TaskSpec,
    };

    #[tokio::test]
    async fn lost_readback_revision_drops_inflight_io() -> Result<()> {
        struct Inflight(Arc<std::sync::atomic::AtomicBool>);
        impl Drop for Inflight {
            fn drop(&mut self) {
                self.0.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let guard = Inflight(dropped.clone());
        let read = async move {
            let _guard = guard;
            std::future::pending::<Result<()>>().await
        };
        let mut revision = 1_u64;
        let result =
            readback_with_heartbeats(&mut revision, read, Duration::from_millis(5), |_| {
                Box::pin(async { Ok(None) })
            })
            .await?;
        assert!(result.is_none());
        assert!(dropped.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(revision, 1);
        Ok(())
    }

    #[tokio::test]
    async fn prepared_receipt_verifies_each_key_even_when_digests_match() -> Result<()> {
        let digest = "a".repeat(64);
        let spec = TaskSpec {
            schema: 1,
            kind: TaskKind::Prepare,
            run_manifest_sha256: digest.clone(),
            view_manifest_sha256: digest.clone(),
            source_sha256: digest.clone(),
            image: format!("fixture@sha256:{digest}"),
            command: vec!["/app/prepare".into()],
            profile: Profile {
                backend: Backend::KubernetesJob,
                cluster: "fixture".into(),
                namespace: "research".into(),
                service_account: "worker".into(),
                architecture: "amd64".into(),
                cpu_millis: 1000,
                memory_mib: 128,
                scratch_mib: 64,
                gpu: 0,
                acceptance_sha256: digest.clone(),
                prepared_pvc: None,
                worker_secret: None,
            },
            timeout_ms: 5000,
            max_attempts: 1,
            output_prefix: "research/fixture".into(),
            fit_identity_sha256: None,
            worker_configuration: None,
        };
        let mut task = Task::new(spec)?;
        let lease = task.claim("owner", 1000, 1000)?;
        let typed = TypedBlock::Features(vec![FeatureFrame {
            segment: "fixture".into(),
            ordinal: 0,
            event_ns: 199,
            available_ns: 200,
            values: vec![1.0],
        }]);
        let block = prepared::encode(&typed)?;
        let block_sha = sha256(&block);
        let prefix = format!("{}/{}/{}/", task.spec.output_prefix, task.id, task.attempt);
        let artifact = Artifact {
            key: format!("{prefix}{block_sha}.mondaybin"),
            sha256: block_sha.clone(),
            bytes: block.len() as u64,
        };
        let missing = Artifact {
            key: format!("{prefix}missing.mondaybin"),
            ..artifact.clone()
        };
        let receipt = ResultReceipt {
            task_id: task.id.clone(),
            attempt: lease.attempt,
            fence: lease.fence,
            view_manifest_sha256: task.spec.view_manifest_sha256.clone(),
            source_sha256: task.spec.source_sha256.clone(),
            image: task.spec.image.clone(),
            fit_identity_sha256: None,
            artifacts: vec![artifact.clone(), missing],
            checkpoint: None,
            prepared_view: Some(PublishedView {
                prepared_id: identity(&(&lease.task_id, lease.attempt, lease.fence))?,
                spec: DataViewSpec {
                    schema: 1,
                    venue: "fixture".into(),
                    instrument: "fixture".into(),
                    market: "usdm".into(),
                    depth: 2,
                    sources: vec![digest.clone()],
                    normalizer_sha256: digest.clone(),
                    feature_sql_sha256: digest.clone(),
                    feature_names: vec!["x".into()],
                    window: Window {
                        start_ns: 100,
                        end_ns: 1000,
                    },
                    lookback_ns: 50,
                    horizons_ns: vec![100],
                    label_tolerance_ns: 0,
                    fit_cutoff_ns: 1000,
                    split: Split::Train,
                },
                blocks: vec![BlockRef {
                    sha256: block_sha,
                    bytes: artifact.bytes,
                    rows: 1,
                    decoded_bytes: hft_cex_research_input::data::memory_bytes(&typed),
                    exit: Exit::Features,
                }],
                producer_image: task.spec.image.clone(),
                source_receipt_sha256: digest,
            }),
        };
        receipt.validate(&task.spec, &lease)?;
        let block_key = artifact.key.clone();
        let requests = Arc::new(std::sync::Mutex::new(BTreeMap::<String, usize>::new()));
        let received = requests.clone();
        let objects = Arc::new(BTreeMap::from([
            (
                format!("{prefix}receipt.json"),
                serde_json::to_vec(&receipt)?,
            ),
            (artifact.key, block),
        ]));
        let app = axum::Router::new().route(
            "/*key",
            axum::routing::get(
                move |axum::extract::Path(key): axum::extract::Path<String>| {
                    let objects = objects.clone();
                    let received = received.clone();
                    async move {
                        *received.lock().unwrap().entry(key.clone()).or_default() += 1;
                        tokio::time::sleep(Duration::from_millis(250)).await;
                        match objects.get(&key) {
                            Some(bytes) => (reqwest::StatusCode::OK, bytes.clone()),
                            None => (reqwest::StatusCode::NOT_FOUND, Vec::new()),
                        }
                    }
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = reqwest::Url::parse(&format!("http://{}/", listener.local_addr()?))?;
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        // Production construction still requires HTTPS. Only this fixture uses loopback.
        let gateway = ArtifactGateway {
            client: reqwest::Client::new(),
            base,
            token: "fixture".into(),
        };
        let mut heartbeat_task = task.clone();
        let pulses = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let pulse_count = pulses.clone();
        let result = readback_with_heartbeats(
            &mut heartbeat_task,
            gateway.receipt(&task),
            Duration::from_millis(50),
            move |mut expected| {
                let pulse_count = pulse_count.clone();
                Box::pin(async move {
                    pulse_count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let lease = expected
                        .lease
                        .as_mut()
                        .context("fixture task lacks lease")?;
                    lease.expires_ms += 1000;
                    Ok(Some(expected))
                })
            },
        )
        .await;
        server.abort();
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("artifact readback rejected"));
        assert!(pulses.load(std::sync::atomic::Ordering::Relaxed) > 0);
        assert!(heartbeat_task.lease.unwrap().expires_ms > lease.expires_ms);
        assert_eq!(requests.lock().unwrap().get(&block_key), Some(&1));
        Ok(())
    }
}
