//! One durable intent under the shock tape writer lock. Never expose a new
//! parent alongside an old leg. Resume the same batch ID after a lost reply.
use super::*;
use hft_fs_safety::{ensure_not_symlink, write_json_atomic, WritePolicy};

#[derive(Clone, Default, Serialize, Deserialize)]
enum Stage {
    #[default]
    Retire,
    Parent,
    Leg,
    Link,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Pending {
    at: String,
    parents: Vec<(String, Value)>,
    legs: Vec<Value>,
    stage: Stage,
}

pub(super) struct Projector {
    http: Client,
    base_url: String,
    pub(super) cfg: ShockFoundryConfig,
    path: PathBuf,
    telemetry: Arc<ShockFoundryTelemetry>,
}

fn transient(err: &anyhow::Error) -> bool {
    err.downcast_ref::<reqwest::Error>().is_some_and(|e| {
        if let Some(status) = e.status() {
            status.is_server_error() || matches!(status.as_u16(), 408 | 429)
        } else {
            e.is_timeout() || e.is_connect() || e.is_body() || e.is_request() || e.is_decode()
        }
    })
}

const MAX_BACKOFF: Duration = Duration::from_secs(30);

impl Projector {
    pub(super) fn new(
        http: Client,
        base_url: String,
        cfg: ShockFoundryConfig,
        dir: &Path,
        telemetry: Arc<ShockFoundryTelemetry>,
    ) -> Self {
        let target = sha256_jcs_value(&json!([
            base_url,
            cfg.organization,
            cfg.ontology,
            SHOCK_FOUNDRY_STREAM_NAME
        ]));
        Self {
            http,
            base_url,
            cfg,
            path: dir.join(format!("shock-slots-{target}.json")),
            telemetry,
        }
    }

    pub(super) fn open(&self) -> Result<ShockSlots> {
        ensure_not_symlink(&self.path)?;
        let mut slots: ShockSlots = match fs::read(&self.path) {
            Ok(bytes) => serde_json::from_slice(&bytes).context("invalid shock slot checkpoint")?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => ShockSlots::default(),
            Err(e) => return Err(e.into()),
        };
        slots.event_checkpoints = self.cfg.event_checkpoints;
        Ok(slots)
    }

    fn save(&self, slots: &ShockSlots) -> Result<()> {
        write_json_atomic(&self.path, slots, WritePolicy::default())?;
        Ok(())
    }

    async fn post(&self, path: &str, body: Value) -> Result<Value> {
        // Retry the identical batch, receipt read or relation request. The slot
        // journal stays at the current stage until the request succeeds.
        let mut delay = Duration::from_millis(100);
        loop {
            let token = fs::read_to_string(&self.cfg.token_file)
                .context("cannot read shock projector token")?;
            ensure!(!token.trim().is_empty(), "empty shock projector token");
            match post_foundry_json(&self.http, &self.base_url, token.trim(), path, &body).await {
                Err(err) if transient(&err) => {
                    self.telemetry.retrying.store(true, Ordering::Relaxed);
                    self.telemetry
                        .pushes_failed_total
                        .fetch_add(1, Ordering::Relaxed);
                    tracing::warn!(error = %err, ?delay, "Retrying Foundry shock projection");
                    tokio::time::sleep(delay).await;
                    delay = (delay * 2).min(MAX_BACKOFF);
                }
                result => {
                    self.telemetry.retrying.store(false, Ordering::Relaxed);
                    return result;
                }
            }
        }
    }

    async fn submit(
        &self,
        source: &str,
        at: &str,
        rows: &[Value],
        deleted: &[String],
    ) -> Result<()> {
        if rows.is_empty() && deleted.is_empty() {
            return Ok(());
        }
        let id = format!(
            "nba-shock-{source}-{}",
            sha256_jcs_value(&json!([at, rows, deleted]))
        );
        let reply = self
            .post(
                "/ontology/services/submit_stream_batch",
                json!({
                    "source":source,"stream":SHOCK_FOUNDRY_STREAM_NAME,"observedAt":at,"batchId":id,
                    "mode":"stream","rows":rows,"deleted":deleted,
                    "_organization":self.cfg.organization,"_ontology":self.cfg.ontology,
                }),
            )
            .await?;
        ensure!(reply["batchId"] == id, "mismatched shock batch receipt");
        let receipt = SubmittedBatchReceipt {
            source: source.into(),
            row_count: rows.len(),
            tx_id: reply["id"]
                .as_str()
                .context("missing shock transaction")?
                .into(),
            final_state: reply["state"].as_str().unwrap_or("pending").into(),
        };
        ensure!(!receipt.tx_id.trim().is_empty(), "empty shock transaction");
        if !batch_requires_index_poll(&receipt)? {
            return Ok(());
        }
        let offset = reply["offset"]
            .as_u64()
            .context("missing shock offset")?
            .to_string();
        let mut poll_delay = Duration::from_millis(500);
        loop {
            let status = self
                .post(
                    "/ontology/services/index_status",
                    json!({
                        "id":receipt.tx_id,"includeStream":true,
                        "_organization":self.cfg.organization,"_ontology":self.cfg.ontology,
                    }),
                )
                .await?;
            ensure!(
                status["id"] == receipt.tx_id
                    && status["source"] == source
                    && status["stream"] == SHOCK_FOUNDRY_STREAM_NAME
                    && status["offset"] == offset,
                "mismatched shock projection receipt"
            );
            match status["state"].as_str() {
                Some("applied") => {
                    let proof = &status["streamStatus"]["projectedAtCursor"];
                    ensure!(
                        status["applied_offset"] == offset
                            && proof["offset"] == offset
                            && proof["observedAt"] == at,
                        "shock projection is not current"
                    );
                    return Ok(());
                }
                Some("pending") => {
                    self.telemetry.retrying.store(true, Ordering::Relaxed);
                    tokio::time::sleep(poll_delay).await;
                    poll_delay = (poll_delay * 2).min(MAX_BACKOFF);
                }
                _ => bail!("shock batch {id} not applied"),
            }
        }
    }

    async fn relate(&self, targets: &[RelateTargetSpec], at: &str) -> Result<()> {
        for (target, ids) in relation_chunks(targets) {
            let input = json!({"domain":target.domain,"objectTypes":[target.object_type],
                "objectIds":ids,"relationNames":target.relation_names});
            self.post(
                "/ontology/actions",
                json!({
                    "action":"RelateV3DomainRecords","input":input,
                    "requestId":format!("nba-shock-rel-{}",sha256_jcs_value(&json!([at,input]))),
                    "organization":self.cfg.organization,"ontology":self.cfg.ontology,
                }),
            )
            .await?;
        }
        Ok(())
    }

    pub(super) async fn publish(
        &self,
        slots: &mut ShockSlots,
        built: &BuiltShockFoundryBatch,
    ) -> Result<()> {
        ensure!(slots.pending.is_none(), "unreconciled shock slot");
        assert_shock_foundry_boundary(built)?;
        let mut legs = Vec::new();
        for batch in &built.batches {
            match batch.source {
                "OpportunitySource" => ensure!(
                    batch
                        .rows
                        .iter()
                        .eq(built.cached_opportunities.iter().map(|(_, row)| row)),
                    "shock parent cache mismatch"
                ),
                "OpportunityLegSource" => legs.clone_from(&batch.rows),
                "PlaybookProgramSource" | "UnderlyingSource" => {
                    ensure!(
                        batch.source != "UnderlyingSource" || slots.event_checkpoints,
                        "shock checkpoints disabled"
                    );
                    self.submit(batch.source, &built.observed_iso, &batch.rows, &[])
                        .await?;
                }
                _ => bail!("unexpected shock source"),
            }
        }
        if built.cached_opportunities.is_empty() {
            return self
                .relate(&built.relate_targets, &built.observed_iso)
                .await;
        }
        slots.pending = Some(Pending {
            at: built.observed_iso.clone(),
            parents: built.cached_opportunities.clone(),
            legs,
            stage: Stage::Retire,
        });
        self.resume(slots).await
    }

    pub(super) async fn reconcile(&self, slots: &mut ShockSlots) -> Result<()> {
        if slots.pending.is_some() {
            self.resume(slots).await?;
        }
        Ok(())
    }

    async fn resume(&self, slots: &mut ShockSlots) -> Result<()> {
        let pending = slots.pending.as_ref().context("missing shock write")?;
        let at = DateTime::parse_from_rfc3339(&pending.at)?.timestamp_millis();
        let mut parents = Vec::new();
        let mut keys = Vec::new();
        let mut new_legs = BTreeMap::new();
        let mut retire = Vec::new();
        for (event, parent) in &pending.parents {
            let key = parent["key"].as_str().context("missing shock key")?;
            let index = (0..SLOT_COUNT)
                .find(|&i| key == slot_key(i))
                .context("invalid shock slot")?;
            ensure!(
                slots.reserved_at[index] == Some(at)
                    && bounded_candidate(&parent["properties"])
                    && parent["properties"]["knownAt"] == pending.at,
                "invalid shock slot observation"
            );
            if pending.legs.is_empty() {
                let previous = slots.parents.get(event).context("missing markout owner")?;
                ensure!(
                    previous["key"] == key
                        && previous["properties"]["detectedAt"]
                            == parent["properties"]["detectedAt"],
                    "mismatched markout owner"
                );
            } else {
                let leg = pending
                    .legs
                    .iter()
                    .find(|r| r["properties"]["opportunityRef"] == key)
                    .context("missing shock leg")?;
                let next = slots.next_leg(key);
                ensure!(
                    leg["key"] == next
                        && leg["properties"]["entryAt"] == pending.at
                        && parent["properties"]["detectedAt"] == pending.at,
                    "mismatched shock leg observation"
                );
                if let Some(old) = slots.active_legs.get(key) {
                    ensure!(
                        old == &format!("{key}:0") || old == &format!("{key}:1"),
                        "invalid retired shock leg"
                    );
                    retire.push(old.clone());
                }
                new_legs.insert(key.to_owned(), next);
            }
            keys.push(key.to_owned());
            parents.push(parent.clone());
        }
        ensure!(
            new_legs.len() == pending.legs.len() && !parents.is_empty(),
            "ambiguous shock legs"
        );
        loop {
            self.save(slots)?;
            let write = slots
                .pending
                .as_mut()
                .context("missing pending shock slot")?;
            write.stage = match write.stage {
                Stage::Retire => {
                    self.submit("OpportunityLegSource", &write.at, &[], &retire)
                        .await?;
                    Stage::Parent
                }
                Stage::Parent => {
                    self.submit("OpportunitySource", &write.at, &parents, &[])
                        .await?;
                    Stage::Leg
                }
                Stage::Leg => {
                    self.submit("OpportunityLegSource", &write.at, &write.legs, &[])
                        .await?;
                    Stage::Link
                }
                Stage::Link => {
                    self.relate(
                        &[
                            RelateTargetSpec {
                                domain: "Opportunity",
                                object_type: "Opportunity",
                                object_ids: keys,
                                relation_names: &["program"],
                            },
                            RelateTargetSpec {
                                domain: "Opportunity",
                                object_type: "OpportunityLeg",
                                object_ids: new_legs.values().cloned().collect(),
                                relation_names: &["opportunity"],
                            },
                        ],
                        &write.at,
                    )
                    .await?;
                    break;
                }
            };
        }
        let mut committed = slots.clone();
        let write = committed
            .pending
            .take()
            .context("missing completed shock slot")?;
        committed.active_legs.extend(new_legs);
        committed.parents.extend(write.parents);
        self.save(&committed)?;
        *slots = committed;
        Ok(())
    }
}
