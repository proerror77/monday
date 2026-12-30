---
name: monday-research-evidence-audit
description: Verify completion of a specific Monday research run or audit its evidence and logs. Skip for strategy discussion, initial screening, individual ledger figures, imports and implementation progress.
---

# Monday research evidence audit

Use retained evidence and authorized read-only access. Never launch jobs, restore
data, open holdouts, publish, change runtime or risk settings, or place orders.
Omit credentials, signed URLs, labels, holdout contents and raw market rows.

## Choose the claim

For one metric, check its source, sample, units and calculation directly.
For an import, check the requested data and receipt. Neither establishes run completion.

For completion, identify the run, contract version, market, window and expected output.
Trace its inputs, execution and terminal result. Check all settlement, publication
and independent readback required by that contract. A submission, preparation receipt, CI pass or
completed job alone cannot establish the outcome.

## Follow the actual run

- For MondayV3, check the [Foundry](../../../docs/architecture/ADR-0005-foundry-ontology.md)
  study, frozen plan, split, authorization, compute lease and result identities.
  Use the [GCS boundary](../../../docs/architecture/ADR-0009-gcs-cex-research-storage-boundary.md)
  for current CEX research storage.
- For [CEX replay](../../../docs/research/CEX_FORWARD_REPLAY.md), match the
  request, tape and host receipt. Forward replay also requires the signed permit,
  engine pin, frozen comparison, independent review and external authorization checks.
  A replay receipt alone proves neither independent performance nor trading readiness.
- For historical [Campaigns](../../../docs/research/CAMPAIGN_WORKFLOW.md#execution-and-recovery),
  verify original admission, Mission and Job identities, baseline Gate before subset MCTS,
  per-round trials against the declared total, and settlement. For historical Prediction,
  verify the admitted cohort, snapshot and evaluator result. Reject diagnostic substitutes.
- For local studies, check the original protocol, input hashes, ledger and results.
  Label simulations and previously examined periods. Neither establishes live performance.

## Full audit

Check each stage required by the run contract against actual content. Verify authenticated
input manifests, source hashes, point-in-time availability, partition, policy, evaluator
and build digests. Check the grant and budget. Confirm round holdouts stayed closed
and any authorized final holdout opened at most once. Verify immutable results and
any required publication by independently reading back the same bytes and checksums,
including negative and no-candidate outcomes. Reject fixtures as real-data evidence.

Check process logs separately. Match run and stage identities, start, progress,
metrics, ledger, gate decisions, failures and completion to the contract.
Where required, verify `monday.research_event.v1` or its shell equivalent.
For applicable stages include factor and screening verdict, model and replay metrics,
termination and any bounded follow-up. Report missing required events as `log_missing`.
Logs cannot replace artifacts.

Stop tracing a broken identity. Report the first gap and the next read-only check.
Distinguish verified absence (`missing`) from unavailable access (`unknown`).
For a full audit, show expected and observed identities, evidence and gaps by stage.
Only the contract and terminal evidence can justify skipping a stage.
Report evidence as passed only when all required identity checks pass.
Report log completeness and the actual research outcome separately.
