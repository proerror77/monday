# ADR-0008: Dual-Cloud GCP Control Plane for MondayV3 and MDN Apollo

- **Status:** Accepted on 2026-12-16 by the owner.
- **Amended by:** [ADR-0009](ADR-0009-gcs-cex-research-storage-boundary.md) (2026-12-20: unifies CEX research storage on `gs://monday-oi-research-2026`, retires legacy Alibaba Cloud OSS research buckets, and keeps `oss://eigos-tokyo-pg-backup-6weg94e` for PostgreSQL backups only); 2026-12-28 runtime inventory note (Alibaba Cloud `me-east-1` has 0 ECS instances; read-only Polymarket shadow/L2 recorders run on GCP `monday-control-plane-gcp` with zero live trading authority; `MondayV3` is at `3.11.0`).
- **Date:** 2026-12-16
- **Scope:** Cloud placement and security boundaries for Monday's Ontology control plane (`MondayV3`) and release control plane (`MDN-Apollo`).
- **Extends:** [ADR-0005](ADR-0005-foundry-ontology.md) (resolves `Cloud deployment: Not decided`) and [ADR-0007](ADR-0007-trading-ownership.md).
- **Preserves:** All §7.3 hot-path air-gap rules, Alibaba Cloud ACK/OSS CEX research boundaries, holdout isolation, signing separation, and trading gates.

## Context

Monday ran its Ontology control plane and release hub on the owner's local Mac workstation alongside `MDNCompany`.
That co-hosted layout caused four operational failures:

1. Workstation sleep or disconnect dropped hourly Tokyo market checkpoints and paused Automate rules.
2. Co-hosting `MondayV3` with `MDNCompany` inside one `resident-host.mjs` process coupled restarts and indexing load.
3. Three local legacy `MondayV2` LaunchAgents failed after the `MondayV3` cutover.
4. Cloud collectors and paper monitors on Alibaba Cloud Tokyo (`ap-northeast-1`) had no 24x7 cloud control plane.

## Decision

Adopt a dual-cloud control-plane separation (**Plan B**):

1. **GCP Tokyo (`asia-northeast1-b`, project `monday-research-lab-2026`) hosts the 24x7 Ontology and release control plane only.**
   - Dedicated host: `monday-control-plane-gcp` (`e2-standard-4`, 100 GB `pd-balanced`, internal `10.146.0.26`, static external IP `34.146.166.45`).
   - Runs PostgreSQL 17 (`127.0.0.1:5432`), MDN Foundry `0.20.2` (`gateway`, `worker`, `indexer`) with compiled Linux x86_64 native Rust DataFusion `eigos-kernel-0.20.2`, nginx loopback/Tailscale edge (`:4780`), and MDN-Apollo `0.10.0` Hub (`mdn-gcp-tokyo`, `127.0.0.1:8090`, `--require-signature`).
   - Serves `MondayV3 3.0.2` (`archiveSha256: 35561b2aedbc3b858ec07fc9a3de7258470251c8f254dd2a830ae6aa0af3a98f`) with EdDSA JWT authentication, `EIGOS_ENFORCE_OWNER_RLS=true`, least-privilege `monday_runtime` grants, seven `roles.json` principals, and six Automate rules.
2. **Alibaba Cloud retains execution, real-time CEX/Polymarket collection, and authoritative research compute and archive.**
   - CEX collection and Paper monitors stay in Alibaba Cloud Tokyo (`ap-northeast-1`, e.g., `bybit-100usd-paper-tokyo` `43.92.116.64`).
   - Polymarket collection and execution stay in non-geoblocked Alibaba Cloud Dubai (`me-east-1`). *(2026-12-28 audit note: Alibaba Cloud `me-east-1` currently holds `0` ECS instances. Read-only Polymarket shadow and L2 tape recorders run on GCP Tokyo `monday-control-plane-gcp` with `ZERO REAL MONEY`; any future real-money Polymarket live execution still requires a separate non-geoblocked execution host and explicit activation gate.)*
   - Authoritative CEX research preparation, training, verification, and WORM artifacts stay inside Alibaba Cloud ACK (`workload=backtest`) and OSS. *(Amended by [ADR-0009](ADR-0009-gcs-cex-research-storage-boundary.md): CEX research storage is unified on `gs://monday-oi-research-2026`; legacy OSS research buckets and ACK cluster are retired.)*
   - GCP does **not** replace ACK or OSS as a CEX research execution boundary. *(Amended by [ADR-0009](ADR-0009-gcs-cex-research-storage-boundary.md) for object storage only; `monday-control-plane-gcp` still excludes heavy batch research compute.)*
3. **Hot-path air-gap and signing separation stay absolute.**
   - `hft-live` never calls GCP Foundry, PostgreSQL, or MDN-Apollo during order or risk decisions.
   - Publisher signing private keys stay offline on the operator workstation.
   - GCP MDN-Apollo Hub holds only `publisher-public.pem` and rejects unsigned releases.
   - No control-plane service (`:4780`, `:5432`, `:8090`) binds to public internet interfaces; operator access uses SSH or Tailscale.
4. **Cross-cloud read-only market sync uses least-privilege forced-command SSH.**
   - Alibaba Cloud security group `sg-6wef0hz1dfmouvjrl5s6` allows TCP 22 only from `34.146.166.45/32`.
   - `bybit-paper-tyo` locks GCP's dedicated Ed25519 key to `from="34.146.166.45",command="/usr/local/bin/monday-gcp-readonly-export",no-port-forwarding,no-X11-forwarding,no-agent-forwarding,no-pty`.
   - GCP pulls read-only public market snapshots every 15 minutes (`monday-tokyo-market-sync.timer`), verifies hashes and freshness fail-closed, ingests via Foundry `submit_stream_batch`, and reconciles links with `RelateV3DomainRecords`.
5. **The operator workstation runs `MDNCompany` and offline development/signing only.**
   - `mdn-company-local` removes `MondayV3` from `MDN_EXTRA_SOLUTION_IMPLEMENTATIONS` (`[]`).
   - Legacy local `MondayV2` LaunchAgents (`monday23-bridge`, `monday-paper-readback`, `monday-research-inference`) are unloaded and archived.

```mermaid
flowchart LR
  subgraph Aliyun["Alibaba Cloud (Tokyo + Dubai + ACK/OSS)"]
    COL["Collectors & Paper Monitors<br/>(bybit-paper-tyo 43.92.116.64)"]
    LIVE["Rust hft-live & Risk<br/>(Zero Foundry hot-path calls)"]
    ACK["ACK Spot + OSS WORM<br/>(Authoritative CEX research)"]
  end

  subgraph GCP["GCP Tokyo (asia-northeast1-b)"]
    MCT["monday-market-collector-gcp<br/>(10.146.0.8, untouched)"]
    CP["monday-control-plane-gcp<br/>(10.146.0.26 / 34.146.166.45)<br/>Foundry 0.20.2 + eigos-kernel + PG17<br/>MondayV3 3.0.2 + Apollo Hub 0.10.0"]
  end

  subgraph Local["Operator Workstation (macOS)"]
    OP["Dev, Signing Key (offline)<br/>MDNCompany only (:4780)"]
  end

  COL -- "Read-only forced-command SSH (/32)<br/>15m snapshots -> submit_stream_batch" --> CP
  OP -- "Ed25519 signed Apollo release<br/>Tailscale / SSH" --> CP
```

## Verification evidence (2026-12-16)

| Component | Identity / Check | Result |
| --- | --- | --- |
| GCP VM | `monday-control-plane-gcp` (`id: 8289730099181201030`, `asia-northeast1-b`, `e2-standard-4`) | `RUNNING` |
| Native Rust Kernel | `/opt/monday-foundry/native/eigos-kernel-0.20.2` (`sha256: 2e09f04d...`) | Live (`PID 16699`) |
| `MondayV3 3.0.2` | `ontologyRelease: 3c99a787...`, `definitionDigest: 24845006...`, 7 principals, 6 Automate rules | `/health` `ok`, Workbench `200` |
| DataFusion SQL | All 6 `ontology_sql` functions (`QueryObservableFeed`, `QueryEvidenceLineage`, etc.) | 6/6 `HTTP 200` |
| RBAC negative check | `research-agent` calling `ActivateStrategy` | `HTTP 403` (`Permission required: apply_action`) |
| GCP Apollo Hub | `mdn-gcp-tokyo` (`0.10.0`, `--require-signature`), site `monday-control-plane-gcp` | `signatureVerified: true`, `healthStatus: healthy`, `drift: in_sync` |
| Tokyo -> GCP sync | First `monday-tokyo-market-sync` run + `RelateV3DomainRecords` (`Market`, `Research`) | 105 live objects, 75 links; `QueryObservableFeed=15`, `QueryEvidenceLineage=30` |
| Local Mac decouple | `mdn-company-local` `/health?strict=1` + `launchctl list` | Pure `MDNCompany`, `extraSolutions: []`, 0 legacy `monday` LaunchAgents |

## Rollback and operational notes

- Nightly backups dump PostgreSQL `monday` and Apollo `fleet.sqlite` to `/var/lib/monday-foundry/backups` with 14-day retention (`monday-control-plane-backup.timer`).
- Local pre-cutover backups remain intact under `~/.mdn-company/backups/monday-v3-cutover-20261216` and `~/.mdn-company/backups/monday-plan-b-decouple-20261216`.
- Tailscale joining (`monday-control-plane-gcp`) requires one-time owner login approval; `monday-bind-tailscale.timer` binds nginx `:4780` and `:8090` strictly to the Tailscale IP automatically after approval.
