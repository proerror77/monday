//! Single-writer, one-frame admission for the NBA Stream Proxy. The writer lock
//! covers both the checkpoint and the local scan ledger. Never store the bearer.
use super::*;
use anyhow::ensure;
use hft_fs_safety::ensure_not_symlink;
use std::io::ErrorKind;

#[derive(Debug, thiserror::Error)]
#[error("Foundry rejected the batch before admission: {0}")]
pub(super) struct Rejection(&'static str);

// Only the gateway's explicit pre-insert validation errors prove a rejection.
// A timeout, 5xx or idempotency conflict says nothing about acceptance.
pub(super) fn submission_rejection(status: u16, text: &str) -> Option<Rejection> {
    let body: Value = serde_json::from_str(text).ok()?;
    if body["status"] != status || body["retryable"] != false {
        return None;
    }
    match (status, body["code"].as_str()?, body["error"].as_str()?) {
        (400, "INVALID_INPUT", _) => Some(Rejection("invalid input")),
        (413, "LIMIT_EXCEEDED", "Request body is too large") => {
            Some(Rejection("request size limit"))
        }
        (409, "CONFLICT", "A source transaction must contain each object once") => {
            Some(Rejection("duplicate object"))
        }
        (409, "CONFLICT", "Datasource row requires its declared primary key") => {
            Some(Rejection("missing primary key"))
        }
        (409, "CONFLICT", "Source transaction exceeds the payload limit") => {
            Some(Rejection("payload limit"))
        }
        _ => None,
    }
}

#[derive(Default, Serialize, Deserialize)]
struct Journal {
    release: String,
    confirmed: BTreeMap<String, (String, i64)>,
    // Each stream owns its current slate. Keep this proof across release changes.
    #[serde(default)]
    active: BTreeMap<String, (BTreeSet<String>, i64)>,
    pending: Option<Frame>,
    last_rejection: Option<Value>,
}

#[derive(Serialize, Deserialize)]
struct Frame {
    hash: String,
    observed_at: String,
    expected: usize,
    batches: Vec<Batch>,
    points: Vec<Value>,
    relations: Vec<Relation>,
    linked: usize,
    // Each request ID binds a confirmed action to this exact parent and forecast.
    #[serde(default)]
    triaged: BTreeSet<String>,
}

impl Frame {
    fn has_unverified_attempt(&self) -> bool {
        self.batches
            .iter()
            .any(|b| b.stage == BatchStage::AttemptedUnverified)
    }

    fn only_unsent_work_remains(&self) -> bool {
        self.batches
            .last()
            .is_some_and(|b| b.stage == BatchStage::NotSubmitted)
            && self.batches.iter().all(|b| match b.stage {
                BatchStage::NotSubmitted => b.tx.is_none(),
                BatchStage::AttemptedUnverified => false,
                BatchStage::Confirmed => {
                    b.tx.as_ref()
                        .is_some_and(|tx| tx.digest.is_some() && tx.release.is_some())
                }
            })
    }

    fn has_makers(&self) -> bool {
        self.batches.first().is_some_and(|batch| {
            batch.source == "OpportunitySource"
                && batch
                    .rows
                    .iter()
                    .any(|r| r["properties"].get("forecastAssessment").is_some())
        })
    }

    fn check_intent(&self, batch: &Batch, options: ProjectionOptions) -> Result<()> {
        let candidates = self
            .batches
            .iter()
            .filter(|b| b.source == "OpportunitySource")
            .flat_map(|b| &b.rows)
            .filter(|row| bounded_candidate(&row["properties"]))
            .filter_map(|row| row["key"].as_str())
            .collect();
        check_live_rows(&batch.source, &batch.rows, options, &candidates)
            .context("unresolved NBA intent violates projection policy, inspect checkpoint")
    }
}

// Replay only key-scoped relation writes. Never arm a quote from a checkpoint.
#[derive(Serialize, Deserialize)]
struct Relation {
    key: (String, String, Vec<String>),
    digest: String,
    ids: Vec<String>,
    request_id: String,
}

fn relation_chunks(
    built: &BuiltMondayV3Projection,
    cache: Option<&RelatePlanCache>,
    now_ms: i64,
) -> Vec<Relation> {
    let mut chunks = Vec::new();
    for plan in &built.relate_plans {
        if plan.object_ids.is_empty()
            || cache.is_some_and(|c| {
                !c.should_apply(
                    plan,
                    &built.ordered_batches,
                    now_ms,
                    RelatePlanCache::DEFAULT_TTL_MS,
                )
            })
        {
            continue;
        }
        let digest = RelatePlanCache::plan_digest(plan, &built.ordered_batches);
        for ids in plan.object_ids.chunks(RELATE_KEY_CHUNK_SIZE) {
            chunks.push(Relation {
                key: RelatePlanCache::plan_key(plan),
                digest: digest.clone(),
                ids: ids.to_vec(),
                request_id: format!("nba-rust-v370-rel-{}", Uuid::new_v4()),
            });
        }
    }
    chunks
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
enum BatchStage {
    NotSubmitted,
    // Old checkpoints did not distinguish a lost response from an unsent intent.
    #[default]
    AttemptedUnverified,
    Confirmed,
}

#[derive(Serialize, Deserialize)]
struct Batch {
    source: String,
    rows: Vec<Value>,
    #[serde(default)]
    deleted: Vec<String>,
    #[serde(default)]
    stage: BatchStage,
    tx: Option<Transaction>,
}

#[derive(Serialize, Deserialize)]
struct Transaction {
    id: String,
    offset: u64,
    digest: Option<String>,
    release: Option<String>,
}

#[derive(Clone, Copy)]
pub(super) enum Wave<'a> {
    Facts,
    Adjudicated {
        release: &'a str,
        games: &'a [&'a str],
    },
}

// Compare each object separately. A new game must not refresh the whole slate.
fn row_proof(source: &str, row: &Value) -> Result<Option<(String, String)>> {
    let props = &row["properties"];
    let proof = match source {
        "MarketSource" => {
            props["status"].as_str().context("missing market status")?;
            sha256_jcs_value(row)
        }
        "MarketRegimeSource" => props["regimeState"]
            .as_str()
            .context("missing regime state")?
            .to_owned(),
        "UnderlyingSource" => props
            .get("eventCheckpoint")
            .map(sha256_jcs_value)
            .unwrap_or_default(),
        "InstrumentSource" | "ExecutionVenueSource" | "SettlementUnitSource" => {
            sha256_jcs_value(row)
        }
        _ => return Ok(None),
    };
    let key = row["key"].as_str().context("missing NBA object key")?;
    Ok(Some((format!("{source}/{key}"), proof)))
}

impl Journal {
    fn open(path: Option<&Path>) -> Result<Self> {
        let Some(path) = path else {
            return Ok(Self::default());
        };
        ensure_not_symlink(path)?;
        match fs::read(path) {
            Ok(bytes) => {
                serde_json::from_slice(&bytes).context("invalid NBA projection checkpoint")
            }
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(err.into()),
        }
    }

    fn save(&self, path: Option<&Path>) -> Result<()> {
        if let Some(path) = path {
            write_json_atomic(path, self, WritePolicy::default())?;
        }
        Ok(())
    }

    fn plan(
        &self,
        built: &BuiltMondayV3Projection,
        now_ms: i64,
        wave: Wave<'_>,
    ) -> Result<Vec<Batch>> {
        let mut planned = Vec::new();
        let mut seen = BTreeSet::new();
        let active_markets: BTreeSet<_> = built
            .ordered_batches
            .iter()
            .filter(|b| b.source == "OpportunityLegSource")
            .flat_map(|b| &b.rows)
            .filter_map(|r| r["properties"]["marketRef"].as_str())
            .collect();
        let current_quotes: BTreeSet<_> = built
            .dead_ball_candidates
            .iter()
            .flat_map(|candidate| candidate.markets.iter().map(String::as_str))
            .collect();
        // Facts defer all Q3 games. A retirement owns one game. The maker
        // batch owns only the games that passed adjudication.
        let pending: BTreeSet<_> = built
            .dead_ball_candidates
            .iter()
            .filter(|c| match wave {
                Wave::Facts => true,
                Wave::Adjudicated { games, .. } => games.contains(&c.underlying.as_str()),
            })
            .flat_map(|c| {
                [
                    c.opportunity.clone(),
                    dead_ball::maker_leg_key(&c.opportunity),
                ]
            })
            .collect();
        let owns = |key: &String| match wave {
            Wave::Facts => !pending.contains(key),
            Wave::Adjudicated { .. } => pending.contains(key),
        };
        for spec in &built.ordered_batches {
            let opportunity = matches!(spec.source, "OpportunitySource" | "OpportunityLegSource");
            let mut deleted = Vec::new();
            if opportunity {
                let current: BTreeSet<_> = row_keys(&spec.rows)?.into_iter().collect();
                ensure!(
                    current.len() == spec.rows.len(),
                    "duplicate NBA candidate key"
                );
                ensure!(
                    current.iter().all(owns),
                    "NBA candidate outside projection wave"
                );
                if let Some((active, at)) = self.active.get(spec.source) {
                    ensure!(now_ms >= *at, "regressive NBA candidate frame");
                    deleted.extend(active.difference(&current).filter(|key| owns(key)).cloned());
                }
            }
            let mut rows = Vec::new();
            for row in &spec.rows {
                if let Some((id, proof)) = row_proof(spec.source, row)? {
                    ensure!(seen.insert(id.clone()), "ambiguous NBA object key {id}");
                    if let Some((confirmed, at)) = self.confirmed.get(&id) {
                        let expired = now_ms.saturating_sub(*at) >= RelatePlanCache::DEFAULT_TTL_MS;
                        let refresh = match spec.source {
                            "ExecutionVenueSource" | "SettlementUnitSource" => expired,
                            "MarketRegimeSource" => row["properties"]["marketRef"]
                                .as_str()
                                .is_some_and(|market| {
                                    (expired
                                        && proof == "normal"
                                        && active_markets.contains(market))
                                        || (now_ms > *at && current_quotes.contains(market))
                                }),
                            _ => false,
                        };
                        // Disabling checkpoints must not overwrite the last observation.
                        let static_underlying =
                            spec.source == "UnderlyingSource" && proof.is_empty();
                        if now_ms >= *at && !refresh && (static_underlying || *confirmed == proof) {
                            continue;
                        }
                    }
                }
                rows.push(row.clone());
            }
            if !rows.is_empty() || !deleted.is_empty() {
                planned.push(Batch {
                    deleted,
                    source: spec.source.to_owned(),
                    rows,
                    stage: BatchStage::NotSubmitted,
                    tx: None,
                });
            }
        }
        Ok(planned)
    }
}

pub(super) struct Proxy<'a> {
    http: &'a Client,
    base_url: &'a str,
    cfg: &'a FoundryTargetConfig,
    path: Option<PathBuf>,
    target: String,
    decision_deadline: tokio::time::Instant,
}

impl Proxy<'_> {
    async fn release(&self) -> Result<String> {
        // /health describes the host default, which may not be this ontology.
        let access = self.post("workbench_access", json!({})).await?;
        let release = access["release"].as_str().unwrap_or_default();
        ensure!(
            access["ontology"] == self.cfg.ontology && is_hex64(release),
            "invalid scoped Foundry ontology or release"
        );
        Ok(release.to_owned())
    }

    async fn post(&self, service: &str, mut body: Value) -> Result<Value> {
        body["_organization"] = json!(self.cfg.organization);
        body["_ontology"] = json!(self.cfg.ontology);
        foundry_post(
            self.http,
            self.base_url,
            &self.cfg.bearer_token,
            &format!("/ontology/services/{service}"),
            &body,
        )
        .await
    }

    // Only a lost response may repeat the POST. The Stream Proxy returns the
    // original id and offset for the exact (owner, ontology, source, stream, batchId, payload).
    async fn submit_intent(&self, journal: &mut Journal, index: usize) -> Result<()> {
        let frame = journal.pending.as_mut().context("missing pending frame")?;
        let batch = frame
            .batches
            .get_mut(index)
            .context("missing submission intent")?;
        ensure!(
            batch.tx.is_none()
                && batch.stage != BatchStage::Confirmed
                && !FORBIDDEN_LIVE_SHADOW_SOURCES.contains(&batch.source.as_str()),
            "invalid NBA stream intent"
        );
        if !batch.deleted.is_empty() {
            let prefix = match batch.source.as_str() {
                "OpportunitySource" => "src:opp:nba:",
                "OpportunityLegSource" => "src:oppleg:nba:",
                _ => bail!("invalid NBA deletion source"),
            };
            let (active, _) = journal
                .active
                .get(&batch.source)
                .context("missing NBA active slate")?;
            ensure!(
                batch
                    .deleted
                    .iter()
                    .all(|key| key.starts_with(prefix) && active.contains(key)),
                "refusing to delete an unconfirmed NBA object"
            );
        }
        let mut body = json!({
            "source": batch.source, "stream": STREAM_NAME, "observedAt": frame.observed_at,
            "mode": "stream", "rows": batch.rows, "deleted": batch.deleted,
        });
        let batch_id = format!(
            "nba-rust-v370-{}",
            sha256_jcs_value(&json!([journal.release, frame.hash, body]))
        );
        body["batchId"] = json!(batch_id);
        let first_attempt = batch.stage == BatchStage::NotSubmitted;
        if first_attempt {
            // A crash at any point after this save must be treated as a possible admission.
            batch.stage = BatchStage::AttemptedUnverified;
            journal.save(self.path.as_deref())?;
        }
        let result = self.post("submit_stream_batch", body).await;
        let frame = journal.pending.as_mut().context("missing pending frame")?;
        let batch = &mut frame.batches[index];
        let reply = match result {
            Ok(reply) => reply,
            Err(error) => {
                let source = batch.source.clone();
                if let Some(reason) = error.downcast_ref::<Rejection>().filter(|_| first_attempt) {
                    journal.last_rejection = Some(json!({"frame":frame.hash, "source":source,
                        "batchId":batch_id, "reason":reason.0, "release":journal.release}));
                    // Reconcile the accepted prefix before the next frame. Its
                    // expected count prevents it from authorizing downstream work.
                    frame.batches.truncate(index);
                    if frame
                        .batches
                        .iter()
                        .all(|b| b.stage == BatchStage::Confirmed)
                    {
                        journal.pending = None;
                    }
                    journal.save(self.path.as_deref())?;
                }
                return Err(error.context(format!("submit_stream_batch {source} {batch_id}")));
            }
        };
        let id = reply["id"].as_str().unwrap_or_default();
        let offset = reply["offset"].as_u64().unwrap_or_default();
        ensure!(
            reply["batchId"] == batch_id && !id.trim().is_empty() && offset > 0,
            "invalid Stream Proxy receipt for {} {batch_id}",
            batch.source
        );
        batch.tx = Some(Transaction {
            id: id.to_owned(),
            offset,
            digest: None,
            release: None,
        });
        // The caller saves the receipt before its next await.
        Ok(())
    }

    async fn link(&self, chunk: &Relation) -> Result<()> {
        let (domain, object_type, names) = &chunk.key;
        ensure!(
            !FORBIDDEN_LIVE_SHADOW_OBJECT_TYPES.contains(&object_type.as_str()),
            "invalid NBA relation in checkpoint"
        );
        let mut input =
            json!({"domain":domain, "objectTypes":[object_type], "objectIds":chunk.ids});
        if !names.is_empty() {
            input["relationNames"] = json!(names);
        }
        let body = json!({
            "action":"RelateV3DomainRecords", "input":input, "requestId":chunk.request_id,
            "organization": self.cfg.organization, "ontology": self.cfg.ontology,
        });
        foundry_post(
            self.http,
            self.base_url,
            &self.cfg.bearer_token,
            "/ontology/actions",
            &body,
        )
        .await
        .with_context(|| format!("RelateV3DomainRecords failed for {object_type}"))?;
        Ok(())
    }

    async fn confirm_triage(&self, journal: &mut Journal, release: &str) -> Result<()> {
        let path = self.path.as_deref();
        let frame = journal.pending.as_ref().context("missing Q3 frame")?;
        let [parents, legs] = frame.batches.as_slice() else {
            bail!("missing Q3 maker batches");
        };
        let tx = parents.tx.as_ref().context("missing Q3 parent receipt")?;
        ensure!(
            legs.source == "OpportunityLegSource"
                && legs.rows.len() == parents.rows.len()
                && tx.release.as_deref() == Some(release)
                && self.release().await? == release,
            "unconfirmed Q3 parent batch or release"
        );
        let mut actions = FuturesUnordered::new();
        for (parent, leg) in parents.rows.iter().zip(&legs.rows) {
            let input = dead_ball::triage_input(parent, &frame.observed_at, &frame.hash)?;
            ensure!(
                leg["properties"]["entryAt"] == frame.observed_at
                    && leg["properties"]["opportunityRef"] == parent["key"],
                "Q3 leg does not match its parent and frame"
            );
            let digest = sha256_jcs_value(&json!([self.target, release, tx.id, frame.hash, input]));
            let request_id = format!("nba-inplay-triage-{digest}");
            if frame.triaged.contains(&request_id) {
                continue;
            }
            actions.push(async move {
                let body = json!({
                    "action":"RecordOpportunityTriage", "input":input, "requestId":request_id,
                    "organization":self.cfg.organization, "ontology":self.cfg.ontology
                });
                let receipt = foundry_post(
                    self.http,
                    self.base_url,
                    &self.cfg.bearer_token,
                    "/ontology/actions",
                    &body,
                )
                .await
                .with_context(|| {
                    format!(
                        "RecordOpportunityTriage failed for {}",
                        input["opportunity"]["id"]
                    )
                })?;
                ensure!(
                    receipt["type"] == "Opportunity" && receipt["id"] == input["opportunity"]["id"],
                    "RecordOpportunityTriage returned the wrong object for {}",
                    input["opportunity"]["id"]
                );
                Ok::<_, anyhow::Error>(request_id)
            });
        }
        let mut errors = Vec::new();
        while let Some(result) = actions.next().await {
            match result {
                Ok(id) => {
                    journal
                        .pending
                        .as_mut()
                        .context("missing Q3 frame")?
                        .triaged
                        .insert(id);
                    journal.save(path)?;
                }
                Err(err) => errors.push(format!("{err:#}")),
            }
        }
        ensure!(errors.is_empty(), "{}", errors.join(", "));
        ensure!(
            self.release().await? == release,
            "Foundry release changed during Q3 triage"
        );
        Ok(())
    }

    async fn settle(
        &self,
        journal: &mut Journal,
        release: &str,
        mut cache: Option<&mut RelatePlanCache>,
        options: ProjectionOptions,
    ) -> Result<Vec<SubmittedBatchReceipt>> {
        let path = self.path.as_deref();
        let frame = journal.pending.as_ref().context("missing pending frame")?;
        // Confirmed keys and their active-set updates were saved together. An unsent
        // suffix belongs to the old release and cannot authorize a write on the new one.
        if journal.release != release && frame.only_unsent_work_remains() {
            journal.pending = None;
            journal.confirmed.clear();
            journal.save(path)?;
            return Ok(Vec::new());
        }
        let makers = frame.has_makers();
        let opted_in = options.event_checkpoints && options.market_quotes;
        // A saved transaction can still prove admission after write authority ends.
        let verify_only =
            makers && (journal.release != release || !opted_in) && frame.has_unverified_attempt();
        if makers && !verify_only {
            ensure!(
                opted_in,
                "pending Q3 maker requires dead-ball projection opt-ins, inspect checkpoint"
            );
            ensure!(
                tokio::time::Instant::now() < self.decision_deadline,
                "pending Q3 maker exceeded the decision deadline"
            );
        }
        let mut receipts = Vec::new();
        let observed_ms = DateTime::parse_from_rfc3339(&frame.observed_at)?.timestamp_millis();
        let mut projected = !verify_only && journal.release == release;
        // Share one retry budget across all ids. Stop at the first unresolved receipt.
        let mut delays = [250, 500, 1000, 2000]
            .into_iter()
            .chain(std::iter::repeat_n(4000, 10));
        for index in 0..frame.batches.len() {
            let frame = journal.pending.as_ref().context("missing pending frame")?;
            let batch = &frame.batches[index];
            let submit = batch.tx.is_none();
            if submit {
                // A superseded prefix cannot authorize its unsent suffix.
                if !projected && batch.stage == BatchStage::NotSubmitted {
                    break;
                }
                ensure!(
                    !verify_only,
                    "unverified Q3 submission without transaction id, retained checkpoint"
                );
                // A lost response can repeat a write. Recheck the current policy.
                frame.check_intent(batch, options)?;
                ensure!(
                    journal.release == release,
                    "unresolved NBA submission across publication change, inspect checkpoint"
                );
            }
            if makers && index == 1 {
                ensure!(
                    projected || !submit,
                    "unverified Q3 legs require current parent proof, retained checkpoint"
                );
                if projected {
                    tokio::time::timeout_at(
                        self.decision_deadline,
                        self.confirm_triage(journal, release),
                    )
                    .await
                    .context("Q3 triage exceeded the decision deadline")??;
                }
            }
            if submit {
                // A retry can run inside the extra grace period reserved for facts.
                ensure!(
                    !makers || tokio::time::Instant::now() < self.decision_deadline,
                    "Q3 submission exceeded the decision deadline"
                );
                self.submit_intent(journal, index).await?;
                journal.save(path)?;
            }
            loop {
                let frame = journal.pending.as_mut().context("missing pending frame")?;
                let batch = &mut frame.batches[index];
                let tx = batch.tx.as_mut().context("missing transaction id")?;
                let status = self
                    .post("index_status", json!({"id": tx.id, "includeStream": true}))
                    .await?;
                let digest = status["digest"].as_str().unwrap_or_default();
                let pinned = status["release"].as_str().unwrap_or_default();
                ensure!(
                    status["id"] == tx.id
                        && status["source"] == batch.source
                        && status["stream"] == STREAM_NAME
                        && status["offset"]
                            .as_str()
                            .and_then(|s| s.parse::<u64>().ok())
                            == Some(tx.offset)
                        && status["mode"] == "stream"
                        && is_hex64(pinned)
                        && tx
                            .release
                            .as_deref()
                            .is_none_or(|previous| previous == pinned)
                        && is_hex64(digest)
                        && tx
                            .digest
                            .as_deref()
                            .is_none_or(|previous| previous == digest),
                    "index_status identity mismatch {} id={}",
                    batch.source,
                    tx.id
                );
                // A publication can switch between preflight and submit. Verify a
                // different receipt release independently before retiring the wave.
                if tx.release.is_none() && pinned != journal.release && pinned != release {
                    ensure!(
                        self.release().await? == pinned,
                        "unverified release for {} id={}",
                        batch.source,
                        tx.id
                    );
                }
                projected &= pinned == journal.release;
                tx.release = Some(pinned.to_owned());
                let first_read = tx.digest.is_none();
                tx.digest = Some(digest.to_owned());
                let source = batch.source.clone();
                let tx_id = tx.id.clone();
                let row_count = batch.rows.len();
                let offset = tx.offset;
                let at_cursor = status.pointer("/streamStatus/projectedAtCursor");
                let matching_snapshot = at_cursor.is_some_and(|proof| {
                    proof["offset"] == status["offset"] && proof["observedAt"] == frame.observed_at
                });
                let cursor = status["applied_offset"]
                    .as_str()
                    .and_then(|s| s.parse::<u64>().ok());
                let applied =
                    status["state"] == "applied" && cursor == Some(offset) && matching_snapshot;
                if first_read && !applied {
                    journal.save(path)?;
                }
                if status["state"] == "pending" {
                    if let Some(delay) = delays.next() {
                        tokio::time::sleep(Duration::from_millis(delay)).await;
                        continue;
                    }
                }
                ensure!(
                    matches!(status["state"].as_str(), Some("applied" | "canceled"))
                        && cursor.is_some_and(|n| n >= offset),
                    "Foundry batch {source} id={tx_id} state={} offset={offset} cursor={cursor:?}",
                    status["state"]
                );
                projected &= applied;
                let candidate = matches!(
                    source.as_str(),
                    "OpportunitySource" | "OpportunityLegSource"
                );
                let frame = journal.pending.as_mut().context("missing frame")?;
                let batch = &mut frame.batches[index];
                if candidate
                    && status["state"] == "applied"
                    && !applied
                    && batch.stage == BatchStage::AttemptedUnverified
                {
                    bail!("unverified NBA {source} cursor proof, retained checkpoint");
                }
                // Record an applied prefix even when a later source fails admission.
                if applied && candidate {
                    if !batch.deleted.is_empty() {
                        if let Some(cache) = cache.as_deref_mut() {
                            cache
                                .applied_at_ms
                                .retain(|(domain, _, _), _| domain != "Opportunity");
                        }
                    }
                    let active = journal.active.entry(source.clone()).or_default();
                    if observed_ms >= active.1 {
                        active.0.extend(row_keys(&batch.rows)?);
                        for key in &batch.deleted {
                            active.0.remove(key);
                        }
                        active.1 = observed_ms;
                    }
                }
                receipts.push(SubmittedBatchReceipt {
                    source,
                    row_count,
                    tx_id,
                    final_state: "applied".into(),
                });
                if applied && batch.stage != BatchStage::Confirmed {
                    batch.stage = BatchStage::Confirmed;
                    if verify_only && !frame.has_unverified_attempt() {
                        // Save active keys and retire the unsent suffix atomically.
                        journal.pending = None;
                        journal.save(path)?;
                        return Ok(receipts);
                    }
                    journal.save(path)?;
                }
                break;
            }
        }
        let frame = journal.pending.as_ref().context("missing pending frame")?;
        let complete = frame.batches.len() == frame.expected;
        if projected && complete {
            projected = self.release().await? == release;
        }
        if projected && complete {
            // A restart without the opt-in must also suppress pending time series.
            let points = if options.timeseries {
                frame.points.as_slice()
            } else {
                &[]
            };
            for items in points.chunks(200) {
                ensure!(
                    items.iter().all(|item| item["datasource"] == "MarketSource"
                        && item["sync"] == "market-mid-price"),
                    "invalid live NBA time series in checkpoint"
                );
                let reply = self
                    .post("ingest_time_series_batch", json!({"items":items}))
                    .await?;
                ensure!(
                    reply["totalWritten"] == items.len()
                        && reply["items"]
                            .as_array()
                            .is_some_and(|written| written.len() == items.len()
                                && written
                                    .iter()
                                    .zip(items)
                                    .all(|(ack, pt)| ack["sync"] == pt["sync"]
                                        && ack["seriesId"] == pt["seriesId"]
                                        && ack["written"] == 1)),
                    "incomplete NBA time series receipt"
                );
            }
            if !frame.points.is_empty() {
                journal
                    .pending
                    .as_mut()
                    .context("missing pending frame")?
                    .points
                    .clear();
                journal.save(path)?;
            }
            loop {
                let frame = journal.pending.as_mut().context("missing pending frame")?;
                let Some(chunk) = frame.relations.get(frame.linked) else {
                    break;
                };
                self.link(chunk).await?;
                frame.linked += 1;
                journal.save(path)?;
            }
            let frame = journal.pending.as_ref().context("missing pending frame")?;
            if let Some(cache) = cache {
                for chunk in &frame.relations {
                    if cache
                        .applied_at_ms
                        .get(&chunk.key)
                        .is_none_or(|(_, at)| observed_ms >= *at)
                    {
                        cache
                            .applied_at_ms
                            .insert(chunk.key.clone(), (chunk.digest.clone(), observed_ms));
                    }
                }
            }
            for batch in &frame.batches {
                for row in &batch.rows {
                    if let Some((id, proof)) = row_proof(&batch.source, row)? {
                        if journal
                            .confirmed
                            .get(&id)
                            .is_none_or(|(_, at)| observed_ms >= *at)
                        {
                            journal.confirmed.insert(id, (proof, observed_ms));
                        }
                    }
                }
            }
        } else {
            journal.confirmed.clear();
        }
        journal.pending = None;
        journal.save(path)?;
        ensure!(
            projected,
            "NBA stream canceled, superseded, or publication changed, no projection confirmed"
        );
        Ok(receipts)
    }
}

impl<'a> Proxy<'a> {
    pub(super) fn new(
        http: &'a Client,
        base_url: &'a str,
        cfg: &'a FoundryTargetConfig,
        state_dir: Option<&Path>,
        decision_deadline: tokio::time::Instant,
    ) -> Self {
        let target = sha256_jcs_value(&json!([
            base_url,
            cfg.organization,
            cfg.ontology,
            STREAM_NAME
        ]));
        Self {
            http,
            base_url,
            cfg,
            path: state_dir.map(|dir| dir.join(format!("nba-projection-{target}.json"))),
            target,
            decision_deadline,
        }
    }

    pub(super) async fn verify_reasoning_release(&self, expected: &str) -> Result<()> {
        ensure!(
            self.release().await? == expected,
            "Foundry release changed during NBA reasoning"
        );
        Ok(())
    }
}

pub(super) async fn project(
    proxy: &Proxy<'_>,
    built: &BuiltMondayV3Projection,
    mut relate: Option<&mut RelatePlanCache>,
    now_ms: i64,
    wave: Wave<'_>,
) -> Result<(Vec<SubmittedBatchReceipt>, usize, usize, String)> {
    let path = proxy.path.as_deref();
    let mut journal = Journal::open(path)?;
    let release = proxy.release().await?;
    if let Wave::Adjudicated {
        release: expected, ..
    } = wave
    {
        ensure!(
            expected == release,
            "Foundry release changed before candidate publication"
        );
    }
    if let Some(cache) = relate.as_deref_mut() {
        let scope = (proxy.target.clone(), release.clone());
        if cache.scope.as_ref() != Some(&scope) {
            cache.applied_at_ms.clear();
            cache.scope = Some(scope);
        }
    }
    if let Some(previous) = journal.pending.as_ref() {
        let old = previous.hash.clone();
        let expected = previous.expected;
        let settled = proxy
            .settle(&mut journal, &release, relate.as_deref_mut(), built.options)
            .await?;
        eprintln!("Reconciled NBA frame {old}: {}/{expected} batches applied, skipping superseded decisions", settled.len());
    }
    if journal.release != release {
        journal.confirmed.clear();
        journal.release.clone_from(&release);
    }
    let observed_ms = DateTime::parse_from_rfc3339(&built.observed_iso)?.timestamp_millis();
    let planned = journal.plan(built, observed_ms, wave)?;
    let points: Vec<_> = built
        .time_series_points
        .iter()
        .filter(|_| built.options.timeseries)
        .map(|pt| {
            json!({"sync":pt.sync,"datasource":pt.datasource,"seriesId":pt.series_id,
            "points":[{"ts":pt.ts,"observedAt":pt.ts,"value":pt.value}]})
        })
        .collect();
    // Foundry keys points by (sync, seriesId, ts). Do not let an ambiguous
    // same-instant price silently replace another one.
    let mut seen = BTreeSet::new();
    for pt in &built.time_series_points {
        ensure!(
            pt.value.is_finite() && seen.insert((pt.sync, &pt.series_id, &pt.ts)),
            "ambiguous or non-finite NBA series {} at {}",
            pt.series_id,
            pt.ts
        );
    }
    let count = points.len();
    let relations = relation_chunks(built, relate.as_deref(), now_ms);
    let link_count = relations.len();
    let makers =
        matches!(wave, Wave::Adjudicated { .. }) && planned.iter().any(|b| !b.rows.is_empty());
    let mut frame = Frame {
        hash: built.frame_sha256.clone(),
        observed_at: built.observed_iso.clone(),
        expected: planned.len(),
        batches: Vec::new(),
        points,
        relations,
        linked: 0,
        triaged: BTreeSet::new(),
    };
    if makers {
        // Keep both intents durable before the first POST. Only settle may admit the legs.
        frame.batches = planned;
        ensure!(
            frame.has_makers()
                && frame.batches.len() == 2
                && frame.batches[1].source == "OpportunityLegSource",
            "invalid Q3 maker batches"
        );
        journal.pending = Some(frame);
        journal.save(path)?;
    } else {
        let has_batches = !planned.is_empty();
        journal.pending = Some(frame);
        for (index, batch) in planned.into_iter().enumerate() {
            journal
                .pending
                .as_mut()
                .context("missing pending frame")?
                .batches
                .push(batch);
            // Persist the preceding receipt and the next unsent intent in one write.
            journal.save(path)?;
            proxy.submit_intent(&mut journal, index).await?;
        }
        if has_batches {
            journal.save(path)?;
        }
    }
    let receipts = proxy
        .settle(&mut journal, &release, relate, built.options)
        .await?;
    ensure!(
        proxy.release().await? == release,
        "Foundry release changed before NBA reasoning"
    );
    Ok((receipts, count, link_count, release))
}

#[cfg(test)]
pub(super) mod tests;
