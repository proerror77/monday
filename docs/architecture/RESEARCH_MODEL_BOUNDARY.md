# Research and model boundary

## Outcome

Monday has two research architectures. Their research, market-data diagnostics,
feature computation, training, evaluation, artifact serialization, and runtime
integration are Rust today. Since [ADR-0006](ADR-0006-python-allowed.md), new
code can also use Python, including PyTorch. TypeScript remains only in
operator frontends. Silent model fallbacks are not accepted in either language.

The 2026-07-15 cutover removed 145 tracked Python files (49,330 lines), the
`ml_workspace` and `ml_trainer` trees, their CI and container entrypoints, the
historical nested PLOY workflows, and the mock-capable `tch` strategy path.
ADR-0006 does not restore them.

## Separate research architectures

| Contract lane | Label and split | Native model | Governing evidence |
| --- | --- | --- | --- |
| Continuous contracts | Forward return on point-in-time rows; purged and embargoed walk-forward | `hft-research-ml` Burn regressor plus the Formula/search engines in `alpha-harness` | IC, RankIC, ICIR, predictive loss, post-cost return, turnover, drawdown, sealed holdout |
| Prediction markets | Official binary settlement; event-disjoint train/validation/test | `ploy-research` Burn probability model plus typed probability-blend LoopRun | Brier score, log loss, calibration, settlement PnL, full-depth fillability, event-level capacity |

These lanes share provenance, budgets, immutable evidence, and Monday's
execution boundary. They do not share labels, splitters, thresholds, model
manifests, promotion records, or Cargo workspaces.

## Native ML stack

- Burn `0.20.1` supplies CPU tensor operations, autodiff, optimizers, and model
  modules. Models are serialized as Burnpack with typed JSON manifests.
- `burn-ndarray` is the deterministic CPU backend used for research jobs.
- Tract and ONNX runtime loading were retired in `#1451`. No `Cargo.toml`
  depends on `tract` or an ONNX runtime; `hft-live` fail-closed rejects
  `RuntimeArtifact::Onnx` bundles, while `hft-governance-contracts` retains
  historical ONNX wire metadata as read-only audit records.
- No model trainer may import an execution adapter, edit runtime strategy
  configuration, or mark its own artifact promotion-ready.

Every native bundle binds its feature order, point-in-time dataset identity,
split, seed, training configuration, metrics, model checksum, framework version,
and research-only scope. Loaders verify the manifest and checksum before reading
weights. Existing bundles are never overwritten.

Campaign Burn baselines retain a `burn_mlp_portable_v2` model in every fitted fold,
including bound training diagnostics in `cex-baseline-artifact-v2` evidence.
Its versioned `PortableMlpV1` payload contains both layer weights and biases in
row-major tensor order, bounded to one million parameters. The exported tensor
digest must equal the trainer's existing semantic model digest. Deserialization,
shape validation, finite-value checks and the training-identity binding precede
inference.

New fold predictions use the portable scalar f32 evaluator. The Campaign fitter
compares them with the fitted Burn backend using the raw-return tolerance
`max(1e-10, 1e-6 * training_target_scale + 1e-6 * abs(backend_prediction))`, where
the target scale is 1 for raw targets or the training-only population standard
deviation for standardized targets. The inverse transform is folded into output
parameters before export. Reloading the portable payload reproduces recorded
scalar predictions exactly. The generic trainer also supports immutable
Burnpack bundles. Historical `burn_mlp` and `burn_mlp_portable` records remain
decodable audit evidence and are rejected by current execution/refit verification.
Parameter export provides no holdout, promotion, deployment or order authority.

Canonical CEX Campaigns now bind `evaluation-protocol-v2`: three search folds,
a separate 3,600-row selection window and a 3,600-row sealed holdout. Both
selection boundaries include the protocol's purge interval. The exact range
calculation is shared by dispatch signing and dataset readers; search and
proposal contexts stop before the first purge. Search labels must become
available before selection starts, and selection labels before holdout starts.
The minimum input is 25,245 one-second rows. V1 audit payloads retain their
original encoding and shared-validation meaning.

The signed feedback label `independent_selection_withheld` means the separate
window is reserved, not that it has been evaluated. Pre-holdout Campaigns still
emit search-visible metrics only. Root grants still cannot open holdout or
perform final selection; final candidate freezing and separately authorized final
evaluation must precede using this reserved window.

`mission dispatch close-family` accepts a separate signed
`monday.campaign_final_evaluation_grant.v1` and its active
`campaign_final_evaluation` approval. It compares the exact family ledger tail,
view/source binding and complete selected-result set. Every source attempt must
have canonical terminal identity and known consumption. The resulting
`family_closed_for_final_evaluation` receipt permanently blocks new roots,
reservations and search dispatches in that family. Restoring its authenticated
snapshot preserves closure and later approval revocations; revocation never
reopens search.

The final grant binds at most 128 candidates, an explicit Job time budget and
pinned runner/controller resources. This command closes the existing local
ledger only: it returns its receipt and pending publication count without
opening selection/holdout data or creating a Job. Independent receipt readback,
a single-use final dispatch claim and the final model evaluator are required
before the later canonical final-evaluation stage can run. An older binary that
cannot decode the closure receipt must not be used to resume that ledger.

## Shared Campaign study budget

Root V1 grants remain the historical per-family authority. A separate signed
`monday.campaign_study_grant.v1` can bind a finite set of already registered
root hashes to one immutable study. Each member records its family definition,
full execution/input/protocol/view binding, and a canonical label-horizon hash.
The study grant's issuer is the signed key ID, and its active window and
`campaign_study` approval are checked at admission; revocation is recorded in
the append-only study receipt chain.

`AlphaStore` keeps an authenticated study head, receipt chain, and immutable
family-member projection. A member reservation records the same trial,
attempt, deadline, and token charges in the study ledger as in its family
ledger. The study aggregate includes pending and uncertain consumption, so a
lost or indeterminate Job remains charged. Direct Root V1 reservation,
dispatch/adoption, and settlement methods consult the study membership inside
their store transaction; an unlisted root or a family-only restore cannot
downgrade to the legacy family budget.

Study registration captures existing family usage atomically after locking the
study and member family heads. Existing pending or uncertain member usage is
rejected, while completed consumed usage is carried into the shared budget.
Study snapshots include the authenticated study receipts and every member
family snapshot, and recovery verifies both study and member heads before
rebuilding the projections. This budget layer does not evaluate labels, open
holdout data, or select a new learning horizon; those semantics remain a
separately reviewed research/materialization change.

## Final evaluation boundary

Final evaluation is a second authorization on an already closed family. The
signed `monday.campaign_final_evaluation_grant.v1` binds the exact family
definition and ledger head, the complete `selected_results` map, the shared
execution/evaluation views, a maximum of 128 candidates, and one Job deadline.
`mission dispatch close-family` verifies that every family attempt has a
canonical terminal identity and known consumption, records the active
`campaign_final_evaluation` approval, and emits the
`family_closed_for_final_evaluation` receipt. Closure permanently rejects new
roots, reservations, and search dispatches in that family; it does not start a
Job or evaluate a row.

The final dispatch control is a separate, versioned document. Its
`monday.campaign_final_dispatch_control.v1` shape is:

```json
{
  "schema_version": "monday.campaign_final_dispatch_control.v1",
  "ledger_path": "ledger.duckdb",
  "signed_final_grant_path": "final-grant.json",
  "trusted_keys_path": "final-public-keys.json",
  "materialization_path": "materialization.json",
  "controller_image": "registry.example/controller@sha256:REPLACE_CONTROLLER_DIGEST",
  "source_submissions": {
    "campaign-attempt-<64-hex-operation-digest>": "source-submissions/<original-submission>.json"
  },
  "receipt_access": {
    "research/campaign-ledger/family-id=<family-id>/sequence=<sequence>/receipt.json": {
      "put_url": "REPLACE_EXACT_SIGNED_PUT_URL",
      "readback_url": "REPLACE_EXACT_SIGNED_GET_URL"
    }
  }
}
```

Paths resolve relative to the control file; the ledger, grant, materialization,
and every original source submission must already exist. `source_submissions`
is keyed by the same operation IDs as the grant's complete `selected_results`,
and `receipt_access` must cover the whole family receipt chain plus final
dispatch/settlement receipts. The approval ID is ledger state, not another
authority field in this control file. Signed URL values are short-lived access
capabilities and remain placeholders in examples; they must not be committed.

The canonical operation remains one native channel:

```text
campaign-freeze --final-evaluation-control
  -> campaign-finalize
  -> mission dispatch submit
  -> generated mission campaign-execute --final-evaluation
  -> mission dispatch settle
```

`campaign-freeze --final-evaluation-control` validates the existing closed
family and the frozen feature/materialization/replay identities. It accepts no
seed or research plan, does not read the reserved selection or sealed holdout
rows, and does not create a Job. `campaign-finalize` checks the signed request
against the freeze plan and writes a `purpose: final_evaluation` submission.
The existing `mission dispatch submit` and `mission dispatch settle` commands
detect that purpose and reuse the ordinary receipt publication, immutable
Secret, Job identity, UID binding, and terminal-readback machinery. No final
controller or alternate dispatch path is introduced.

The final request preserves each historical source request in `sources`.
When GET signatures expire, refresh only the independent `read_urls` map (and
the corresponding final output access URLs) while retaining the same
query-free object keys. Canonical validation then permits access renewal but
rejects any rewrite of the source request bytes, source set, grant, or Campaign
identity.

The worker freezes the already fitted winner's actual model weights and checks
their native prediction origin; it does not retrain or refit. It evaluates each
frozen candidate on the independent selection window, selects at most one, and
then runs the separate event replay. Only a replay-qualified candidate can
write the final precommit and publish the one global holdout claim. The claim
is create-once at the family-wide holdout object, so a claim/write/evaluation
failure consumes the final attempt and cannot be retried against the holdout.

The final result has explicit terminal shapes: `no_selection_candidate` and
`replay_rejected` carry no holdout claim; `holdout_rejected` carries the
precommit and sealed receipt without promotion; `promotion_ready` carries the
sealed receipt, strategy bundle, and promotion lineage. `Failed` is reserved
for independently evidenced infrastructure terminalization. `dispatch settle`
records the terminal result, Job/Pod identity, result digest, and measured
consumption; a failed or uncertain final attempt never mints another holdout
claim.

Current evidence is limited to native worker positive/negative local
integration fixtures and ledger/dispatch checks for closure, single-use claim,
UID binding, terminal settlement, revocation, and restore. It is not evidence
of a real ACK/OSS cloud final-evaluation run, image deployment, or runtime
cutover. The root `mission dispatch controller-handoff` contract remains
pre-holdout readback only.

Prediction training additionally accepts only an immutable
`VerifiedBinarySnapshot` handle. The loader verifies the snapshot's evaluator
artifacts against a caller-supplied trusted `snapshot_contract_hash`; no public
constructor or mutable accessor can bypass that check. Snapshot v2 atomically
binds the exact UP/DOWN token-primary-key pair, its complementary official
outcome, and the locally recorded availability time of both persisted token
versions without conflating numeric event IDs with market slugs. The loader
hashes and parses the same captured artifact bytes, including the Parquet label
clock at microsecond precision. Both Burn training and the shared walk-forward
path used by the actual LoopRun cut off training labels by that availability
clock rather than by scheduled expiry alone. Snapshot v1 artifacts must be
rebuilt before use in this lane.

## Factor proposal loop

The LLM does not invent executable strategy code. For continuous contracts it
proposes a bounded hypothesis over the registered factor grammar; the Rust DSL,
point-in-time validator, and walk-forward evaluator decide whether the hypothesis
is falsified. For prediction markets it proposes only typed probability-blend
candidates using registered Chainlink, Binance, and Polymarket surfaces; the
event-disjoint evaluator returns deterministic candidate-specific feedback.

Rejected hypotheses, data gaps, metric failures, and budget exhaustion remain
ledger evidence. They may influence a later bounded research iteration but can
never mutate risk, OMS, credentials, deployment, or live execution.

## Operational replacements

| Removed surface | Rust authority |
| --- | --- |
| Generic model trainer and experimental ML workspace | `rust_hft/research-core/ml` plus `rust_hft/alpha-harness` |
| PLOY binary TCN training helper | `rust_hft/prediction-markets/crates/ploy-research` native Burn probability model |
| PLOY market-data gap script | `ploy-market-data --example market_data_gap_audit` typed audit report |
| Binance LOB archiver service | `hft-collector --bin binance-lob-archiver` |
| Bitget latency summary script | `hft-data-adapter-bitget --bin latency-report` |
| `tch`/TorchScript strategy with mock fallback | removed; native Burn research bundles replace it (Tract/ONNX runtime loading retired in `#1451`) |

A missing replacement is an unavailable capability. Add a new one in Rust or
Python as a reviewed change with one active path. A failed path fails closed; it
does not fall back to another language, a mock, or synthetic output.
