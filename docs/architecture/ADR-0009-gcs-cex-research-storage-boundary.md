# ADR-0009: Unify CEX Research Storage Boundary on GCS (`gs://monday-oi-research-2026`)

- **Status:** Accepted on 2026-12-20 by the owner.
- **Date:** 2026-12-20
- **Scope:** Authoritative object-storage boundary for CEX market-data archives, research inputs, frozen models, and sealed holdout datasets.
- **Amends:** [ADR-0008](ADR-0008-gcp-control-plane-topology.md) (supersedes the Alibaba Cloud OSS CEX research storage boundary only).
- **Preserves:** [ADR-0005](ADR-0005-foundry-ontology.md) hot-path air-gap, [ADR-0006](ADR-0006-python-allowed.md) Rust/Python split, [ADR-0007](ADR-0007-trading-ownership.md) trading ownership, holdout isolation, offline publisher signing separation, and fail-closed trading gates.

## Context

[ADR-0008](ADR-0008-gcp-control-plane-topology.md) retained Alibaba Cloud ACK (`workload=backtest`) and Alibaba Cloud OSS (`oss://monday-lob-apne1-1045353359`) as the authoritative CEX research boundary. A read-only cloud audit on `2026-12-20` established four facts:

1. Legacy Alibaba Cloud OSS research buckets (`oss://monday-lob-apne1-1045353359` and `oss://monday-program-releases-apne1-20261010`) return `403 AccessDenied` (`EC: 0003-00000905`) even under account `1045353359248587` `AdministratorAccess` and `AliyunOSSFullAccess`.
2. Alibaba Cloud `ResourceCenter` (`ACS::OSS::Bucket`) and `aliyun ossutil ls` list only one bucket in account `1045353359248587`: `oss://eigos-tokyo-pg-backup-6weg94e` (created `2026-11-15T12:53:15Z`, 18 minutes after root `Oss OpenService` at `2026-11-15T12:35:06Z`).
3. Legacy Alibaba Cloud ACK cluster `c4d1db514b47a4c40995d2ec4bcc8c0ca` was deleted on `2026-12-02T15:30:09Z`; `aliyun cs DescribeClustersV1` returns `0` clusters.
4. Active CEX raw feeds (`market_raw/`, daily through `2026-12-20`), frozen models (`foundry-models/`), and sealed holdout sets (`rsi-r7-sealed-1207/`, `rsi-r23-sealed-1208-1215/`) already live in GCS bucket `gs://monday-oi-research-2026` (created `2026-12-02T06:33:35Z`).

Keeping references to defunct Alibaba Cloud OSS research buckets causes false `403 AccessDenied` blockers and invites duplicate cloud storage.

## Decision

1. **Unify authoritative CEX research storage on `gs://monday-oi-research-2026`.**
   - Store active CEX raw market archives (`market_raw/`), derived research snapshots, frozen models (`foundry-models/`), and sealed holdout datasets (`rsi-r7-sealed-1207/`, `rsi-r23-sealed-1208-1215/`) in `gs://monday-oi-research-2026`.
   - Maintain bucket security posture: `public_access_prevention=enforced`, `uniform_bucket_level_access=true`, and 7-day soft delete (`retentionDurationSeconds=604800`).
   - Treat sealed holdout prefixes as read-only and strictly isolated from development, training, and validation runs.
2. **Keep `oss://eigos-tokyo-pg-backup-6weg94e` as the sole Alibaba Cloud OSS bucket.**
   - Reserve `oss://eigos-tokyo-pg-backup-6weg94e` exclusively for EIGOS PostgreSQL backups.
   - Do not create a replacement Alibaba Cloud OSS bucket for CEX research data or artifacts.
   - Use `aliyun ossutil` (backed by `~/.aliyun/config.json`) rather than standalone `ossutil` when inspecting EIGOS backups.
3. **Retire defunct OSS research bucket paths for all new workflows.**
   - Do not read from or write to `oss://monday-lob-apne1-1045353359` or `oss://monday-program-releases-apne1-20261010` in new scripts or studies.
   - Keep historical reports under `docs/reports/` read-only as audit records.
4. **Preserve compute isolation, hot-path air-gap, and trading boundaries.**
   - `hft-live` never reads GCS, OSS, Foundry, or PostgreSQL during order or risk decisions.
   - `bybit-100usd-paper-tokyo` stays dedicated to live/paper execution; `monday-market-collector-gcp` stays dedicated to collection.
   - `monday-control-plane-gcp` hosts `MondayV3`, `MDN-Apollo`, and low-overhead read-only shadow monitors; do not run heavy batch CEX replays on the control plane.
   - New paid cloud research compute requires explicit owner authorization; if an ACK CPU Spot pool (`workload=backtest`) is provisioned later, keep the CPU-default accelerator contract in [ACK_RESEARCH_ACCELERATOR.md](../research/ACK_RESEARCH_ACCELERATOR.md).

```mermaid
flowchart LR
  subgraph Acquisition["GCP Collection"]
    MCT["monday-market-collector-gcp<br/>(Pure-Rust collector)"]
  end

  subgraph ResearchStore["Authoritative CEX Research Storage (GCS)"]
    GCS["gs://monday-oi-research-2026<br/>US-CENTRAL1, public_access_prevention=enforced<br/>market_raw/, foundry-models/, sealed holdouts"]
  end

  subgraph ControlPlane["GCP Control Plane"]
    CP["monday-control-plane-gcp<br/>MondayV3 + MDN-Apollo + read-only shadow sync"]
  end

  subgraph Aliyun["Alibaba Cloud Tokyo"]
    EXEC["bybit-100usd-paper-tokyo<br/>Live/Paper execution (zero GCS/Foundry calls)"]
    OSS["oss://eigos-tokyo-pg-backup-6weg94e<br/>EIGOS PostgreSQL backups only"]
  end

  MCT -- "Daily raw trades, L2, liquidations" --> GCS
  GCS -. "Offline research & signed bundle build only" .-> CP
  CP -. "Signed monday.runtime_bundle.v1 (cold seam)" .-> EXEC
```

## Rejected alternatives

- **Create a replacement Alibaba Cloud OSS research bucket (`monday-research-apne1-1045353359`) and mirror data from GCS:** rejected because active CEX archives, frozen models, and sealed holdouts already live in `gs://monday-oi-research-2026`. Mirroring adds cross-cloud egress cost, duplicate storage, and split source-of-truth risk with zero research gain.

## Verification evidence (2026-12-20)

| Check | Command / Source | Observed Result |
| :--- | :--- | :--- |
| Alibaba Cloud caller | `aliyun sts GetCallerIdentity` | Account `1045353359248587`, RAM user `proerror` (`AdministratorAccess`, `AliyunOSSFullAccess`) |
| Alibaba Cloud OSS inventory | `aliyun resourcecenter SearchResources` (`ACS::OSS::Bucket`) + `aliyun ossutil ls` | Exactly 1 bucket: `oss://eigos-tokyo-pg-backup-6weg94e` (`ap-northeast-1`, created `2026-11-15T12:53:15Z`) |
| Legacy OSS buckets | `aliyun ossutil stat` on `monday-lob-apne1-1045353359` and `monday-program-releases-apne1-20261010` | Both return `403 AccessDenied` (`EC: 0003-00000905`); random nonexistent name returns `404 NoSuchBucket` (`EC: 0015-00000101`) |
| ActionTrail OSS/ACK timeline | `aliyun actiontrail LookupEvents` (`cn-hangzhou`, `ap-northeast-1`) | Root `Oss OpenService` at `2026-11-15T12:35:06Z`; ACK `DeleteCluster` (`c4d1db514b47a4c40995d2ec4bcc8c0ca`) at `2026-12-02T15:30:09Z`; `DescribeClustersV1` returns `0` clusters |
| GCS bucket metadata | `gcloud storage buckets describe gs://monday-oi-research-2026` | `location=US-CENTRAL1`, `STANDARD`, `creation_time=2026-12-02T06:33:35Z`, `public_access_prevention=enforced`, `uniform_bucket_level_access=true`, 7-day soft delete |
| GCS active prefixes | `gcloud storage ls gs://monday-oi-research-2026/` + `market_raw/` | Active `market_raw/` daily through `2026-12-20/`, `foundry-models/`, `rsi-r7-sealed-1207/`, `rsi-r23-sealed-1208-1215/` |
