# Aliyun Binance data host

The public-data collector host described below is not the trading host. The
future Tokyo bare-ECS trading contract is documented separately in
[`TRADING_ECS_HOST.md`](TRADING_ECS_HOST.md). Trading does not run on ACK, and
staging its ACR image does not enable or start a runtime.

The Tokyo ECS runs the Rust Binance LOB archiver as two public-market-data
services. Neither service has trading credentials or submits orders.
The legacy Python collector, its systemd template, and its deployment tests have
been removed; the Binance collector deployment lane is Rust-only.

The current Rust production cutover completed on 2026-07-15 after a 3,672-second
full-catalog shadow with zero restarts and sequence gaps plus Spot and USD-M OSS
round-trip verification. The live evidence is stored under
`/data/monday/evidence/cutovers/`; the rollout below is the required procedure for
future collector releases and host replacements.

```bash
systemctl status binance-lob-archiver-production@spot.service
systemctl status binance-lob-archiver-production@usdm.service
journalctl -u 'binance-lob-archiver-production@*' -f
```

Polymarket public crypto market updates run separately in dry-run/no-op mode:

```bash
systemctl status polymarket-market-tape.service
journalctl -u polymarket-market-tape.service -f
```

Install the runtime config as group-readable by the unprivileged service account:

```bash
sudo install -m 0640 -g hftcollector deployment/aliyun/polymarket-market-tape.toml \
  /etc/monday/polymarket-market-tape.toml
```

The initial scope is BTC, ETH, SOL, XRP, DOGE, HYPE, and BNB 5-minute/15-minute
markets only. NBA, World Cup, general event, and weather catalogs remain disabled
until this lane is stable and explicitly expanded.

The service records normalized `MarketUpdate` NDJSON under
`/data/monday/spool/polymarket/`. It has no credential environment file and cannot
emit trading intents. The primary tape stores Polymarket quotes/lifecycle events plus
reference prices, records every quote update with the full visible CLOB book
per token, retains every bid and ask level in each snapshot, and drops
orphaned or post-expiry quotes.
The manifest separates `venue_depth_complete` from `temporal_updates_complete` so a
full-depth sampled snapshot cannot be mistaken for a raw exchange-diff tape.
Quotes timestamped after
their event end are rejected before executor or strategy evaluation, so a late quote
from an expired 5-minute/15-minute market cannot trigger a trade in the next event.
The recorder rotates the active tape in-process every hour, without disconnecting
the feed. The runner's independent six-hour restart remains as a bounded lifecycle
refresh. This keeps the local-only recovery-point window to about one hour while
avoiding unsafe copy/truncate operations and hourly WebSocket reconnect gaps. A
new tape is seeded with the active `event_discovered` records before quotes, so
token-to-event context remains independently replayable.

Closed Polymarket sessions are validated, compressed, and uploaded five minutes
after the prior run finishes by `polymarket-market-tape-upload.timer`. The uploader
ignores the active
`market-updates.ndjson`, requires contiguous sequence numbers and monotonic record
timestamps, then writes `.ndjson.zst`, `manifest.json`, and `_SUCCESS` under the
immutable `lake/raw/venue=polymarket/dataset=crypto_expiry/date=.../hour=.../sha256=<data-sha>/`
prefix. Uploads are no-clobber, and an existing triplet must match byte for byte before
it is treated as a successful retry. Sessions crossing UTC-hour
boundaries are split into hour partitions. Before deleting a closed source tape,
the uploader reads all three OSS objects back and verifies the compressed byte
count, SHA-256, manifest, and success marker. A bad tape does not block later
closed tapes. Failed uploads retain the closed source tape for retry and surface the failure in
`/data/monday/spool/polymarket/upload-status.json`.
Each manifest reports `event_context_complete`; legacy segments lacking a prior
token discovery are explicitly marked as requiring the previous event context.
New manifests also set `canonical=true` and list `record_id_versions`. Raw readers
must ignore any artifact with an adjacent `<data>.SUPERSEDED.json` marker; the marker
names the canonical replacement and quarantine copy. This is the fail-closed path
when the collector role can write but cannot delete an invalid historical object.

A watchdog guards both upload lanes against silent stalls (issue #655: the
market upload timer once sat inactive for 19 hours until the spool disk nearly
filled, and the reference upload timer was later found silently dead as well).
`polymarket-market-tape-upload-watchdog.timer` runs the oneshot
`polymarket-market-tape-upload-watchdog.service` every two minutes. Each run
logs one journal INFO line (tag `polymarket-upload-watchdog`) with, for each of
the market (`/data/monday/spool/polymarket`) and reference
(`/data/monday/spool/polymarket-reference`) spools, the pending rotated-tape
count and the oldest rotated-tape age, plus `/data` free gigabytes. For each
lane independently: if an enabled upload timer
(`polymarket-market-tape-upload.timer` or `polymarket-reference-upload.timer`)
is not active, the watchdog starts it and logs a WARNING with the previous
state. A disabled or masked timer is administrative containment, so the
watchdog logs it and leaves that lane untouched. If the upload service is inactive
while a rotated tape is older than 90 minutes, it starts the service with
`--no-block` and logs why. A failed start is logged as an ERROR naming the
lane, the remaining lane is still checked, and the run exits nonzero at the
end so the failure surfaces in the oneshot unit result. The watchdog only ever
starts units — it never stops or disables anything and never modifies tape
files. It runs as root because it needs `systemctl start`; the remaining
hardening matches the other units.

Governed cutovers stop both upload timers and services on purpose, so the
watchdog honors the runtime suppression file
`/run/monday/polymarket-upload-watchdog.suppress`: while it exists, every run
logs one `suppressed` INFO line and performs no remediation on either lane.
The file lives under `/run` and never survives a reboot. The raw-ops cutover
controller writes an owner-bound JSON marker before stopping either timer and
removes only its own marker after a successful cutover or rollback. Operators
must not create or remove this file by hand.

Install and enable it alongside the upload units. This is a governed runtime
change with one named controller:

- Controller: `CONTROLLER_NAME` (one named operator; no concurrent writers).
- Target: host `monday-trade-data-26`, units
  `polymarket-market-tape-upload-watchdog.service` and
  `polymarket-market-tape-upload-watchdog.timer`.
- Source identity: this repository at commit `SOURCE_REVISION`, files
  `deployment/aliyun/polymarket-market-tape-upload-watchdog.sh`,
  `deployment/aliyun/polymarket-market-tape-upload-watchdog.service`, and
  `deployment/aliyun/polymarket-market-tape-upload-watchdog.timer`.
- Stop rules: abort if `/data` is not mounted, if either existing upload timer
  is failed rather than merely inactive, or if the post-install readback does
  not match; rollback rather than retry in place.
- Rollback: `sudo systemctl disable --now polymarket-market-tape-upload-watchdog.timer`,
  then remove the three installed files and `sudo systemctl daemon-reload`.

```bash
sudo install -m 0755 deployment/aliyun/polymarket-market-tape-upload-watchdog.sh \
  /opt/monday/bin/polymarket-market-tape-upload-watchdog.sh
sudo install -m 0644 deployment/aliyun/polymarket-market-tape-upload-watchdog.service \
  deployment/aliyun/polymarket-market-tape-upload-watchdog.timer \
  /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable polymarket-market-tape-upload-watchdog.timer
sudo systemctl restart polymarket-market-tape-upload-watchdog.timer
sudo systemctl start polymarket-market-tape-upload-watchdog.service
```

Post-install readback (required before the change is considered live):

```bash
systemctl show polymarket-market-tape-upload-watchdog.timer \
  --property=ActiveState --property=SubState \
  --property=NextElapseUSecMonotonic
journalctl -t polymarket-upload-watchdog -n 5
```

## Durable monitoring

The 2026-08-05/06 disk-full incident was silent because the only on-host
monitor (`polymarket-market-tape-upload-watchdog.sh`) self-heals but never
alerts a human: every governed collector stopped, uploads failed, and
delay-gate trips accumulated with nobody notified. This host now has a durable,
read-only health monitor with two alert channels: a Cloud Monitor disk alarm
(primary) and a scheduled GitHub Actions workflow (fallback).

### Health script contract

`deployment/aliyun/monday-collector-health.sh` is a POSIX `sh`, read-only
monitor. It never starts, stops, enables, or disables a unit and never modifies
tape files or `upload-status.json`. It emits one JSON snapshot (or a human
`ok:`/`breach:` summary) and exits nonzero when any breach is present. It logs
to journald tag `monday-collector-health`. Run with `--json` for machine output
and `--dry-run` to avoid reading or writing the persistent delta state.

The monitor has twelve hard gates. Each is a breach: it fails closed into
the `monitor-collector-host` workflow issue and blocks `ok:true`.

| Hard gate | Breach condition |
| --- | --- |
| 1. Status file | `upload-status.json` missing, a symlink, or unparseable on the mandated lanes (`binance-lob` spot/usdm, `binance-fee`) |
| 2. Upload freshness | `last_success_at` missing/unparseable, or older than the lane bound (LOB 7200s, fee 600s, usdm-reference 1200s, polymarket 7200s, bybit 5400s; each just above the lane's upload cadence — the polymarket lanes rotate tapes hourly, so the 5-minute upload timer is not a heartbeat). On the polymarket lanes the oldest pending rotated tape older than 1800s breaches earlier: an upload stall with a live backlog must alert within 30 minutes |
| 3. Pending backlog | pending count over the lane limit, or oldest pending artifact older than the lane age bound, using each collector's own pending definition (LOB `*.manifest.json`, fee/usdm-reference `lake/raw/**/batch=*`, polymarket rotated `market-updates.*.ndjson` tapes, bybit marked `.ndjson` without `.uploaded.json`) |
| 4. Upload failures | `last_error_at`/`last_error` present, or a `failure_count` increase since the previous poll (prior counts live under `/var/lib/monday-collector-health`) |
| 5. `/data` disk | free <= 15% (used >= 85%) via `df -Pk /data`, or `df` unavailable — an unobservable disk is the same class of incident this monitor was created to catch |
| 6. Polymarket upload timers | `polymarket-market-tape-upload.timer` or `polymarket-reference-upload.timer` not active (waiting) while its collector service (`polymarket-market-tape.service` / `polymarket-reference-collector.service`) is active — a stopped timer with a running collector silently strands rotated tapes until the disk fills |
| 7. Polymarket upload watchdog | `polymarket-market-tape-upload-watchdog.timer` is neither `waiting` nor briefly `running`, or a waiting timer has no finite monotonic next elapse — systemd can otherwise report an enabled, active but elapsed timer that will never run again |
| 8. `/data` mount | `/data` is not a mount point — otherwise healthy-looking spool paths may write to the root filesystem |
| 9. Recovery queue | malformed receipts, undisposed failed or stale jobs, invalid retained evidence, or ready/running ages over the lane bound |
| 10. Production LOB archivers | `binance-lob-archiver-production@spot/usdm` not active, not enabled, or last systemd `Result` other than `success` |
| 11. LOB `health.json` | missing, a symlink, unparseable, `updated_at_ns` older than 300s, or `updated_at_ns` missing/non-numeric |
| 12. LOB sequence gaps | `sequence_gaps > 0`, or `sequence_gap_total` increased since the previous poll. The five-minute host timer latches an increase (`MONDAY_COLLECTOR_HEALTH_LATCH_SEQUENCE_GAPS=1`) so the 15-minute GitHub `monitor-collector-host` poll still observes the breach; that alerting poll then consumes the new baseline |

The raw-ops Gate template has no `[Install]` section, so `static` is the
healthy installed state only when no Gate instance is active, the control lock
is free, and the Gate runtime root has no residual `*.env` (uninspectable
state remains a breach). State-persistence failures also stay breaches (gate 4
delta detection depends on that state).

Every other check is a warning — reported in the JSON `warnings` array and as
`warning:` lines, never blocking `ok:true`:

| Warning | Condition |
| --- | --- |
| `/data` disk | free <= 25% (warn) via `df -Pk /data`; free <= 15% or `df` unavailable is hard gate 5 above |
| Other governed services | `binance-usdm-reference-collector`, `bybit-options-archiver` active AND enabled AND `Result==success`, plus a restart-rate delta > 1 since the last poll |
| Production LOB restart delta | any positive `NRestarts` delta on `binance-lob-archiver-production@spot/usdm` since the last poll (`RuntimeMaxSec=infinity`; `Result` itself is hard gate 10) |
| Upload lane units | upload/fee timers active AND enabled; their oneshot services' last `Result==success` |
| LOB sequence rebaseline | `health.json` session id changed or `sequence_gap_total` regressed; the next valid poll still detects a later increase |
| Delay-gate trips | > 0 journald `source-to-receive delay exceeds the governed limit` lines per Binance unit in the last 15 minutes |
| Fee snapshot failures | > 0 `Failed with result` journald lines per fee snapshot unit in the last 10 minutes |

Production Binance LOB capture has no scheduled lifetime limit
(`RuntimeMaxSec=infinity`): a six-hour restart would necessarily interrupt
every eight-hour research window. Shadow/Gate jobs retain finite deadlines.
Production LOB `Result != success` is hard gate 10. The persistent-service
check still warns on any positive `NRestarts` delta for either Binance LOB
production instance between consecutive five-minute polls. Process health does
not prove archive continuity. A new snapshot after reconnect does not restore
unrecorded depth events.
Production startup is bounded at 120 seconds. Five failed starts inside the
two-hour `StartLimitIntervalSec` stop automatic retries instead of allowing a
slow `ExecStartPre` to roll out of the rate-limit window and loop indefinitely.

Test/override environment for fixtures and containers:
`MONDAY_COLLECTOR_SPOOL_ROOT` (default `/data/monday/spool`) and
`MONDAY_COLLECTOR_STATE_DIR` (default `/var/lib/monday-collector-health`).
`MONDAY_COLLECTOR_HEALTH_LATCH_SEQUENCE_GAPS=1` keeps a sequence-gap increase
latched for the local timer; the GitHub Cloud Assistant command leaves it
unset. `test-monday-collector-health.sh` is the self-contained contract test.

### Install and timer deploy

This is a governed runtime change with one named controller, following the same
template as the upload watchdog above:

- Controller: `CONTROLLER_NAME` (one named operator; no concurrent writers).
- Target: host `monday-trade-data-26`, units
  `monday-collector-health.service` and `monday-collector-health.timer`.
- Source identity: this repository at commit `SOURCE_REVISION`, files
  `deployment/aliyun/monday-collector-health.sh`,
  `deployment/aliyun/monday-collector-health.service`, and
  `deployment/aliyun/monday-collector-health.timer`.
- Stop rules: abort if the installed files or the script do not match the
  source, or if the post-install readback does not match; rollback rather than
  retry in place.
- Rollback:
  `sudo systemctl disable --now monday-collector-health.timer`, then remove the
  three installed files, `sudo rm -rf /var/lib/monday-collector-health`, and
  `sudo systemctl daemon-reload`.

```bash
sudo install -m 0755 deployment/aliyun/monday-collector-health.sh \
  /opt/monday/bin/monday-collector-health.sh
sudo install -m 0644 deployment/aliyun/monday-collector-health.service \
  deployment/aliyun/monday-collector-health.timer \
  /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now monday-collector-health.timer
```

Post-install readback (required before the change is considered live):

```bash
systemctl is-active monday-collector-health.timer
/opt/monday/bin/monday-collector-health.sh --json
systemctl status monday-collector-health.service --no-pager -n 5
```

For an existing host, deploy the monitor unit separately from a LOB controller
cutover. The controller bundle owns the health executable, but does not carry
or project this host-wide unit. Use the unit and
`host-collector-health-unit-release.sh` from the same exact source revision
whose required release checks passed. Record the SHA-256 of both staged files,
verify them after transfer, and pass the current installed unit's SHA-256 as
the preimage:

```bash
sudo bash /root/health-release/host-collector-health-unit-release.sh \
  /root/health-release/monday-collector-health.service \
  "$UNIT_SHA256" "$INSTALLED_UNIT_SHA256" "$SOURCE_REVISION"
```

The installer takes one monitor transition lock, stops only the monitor units,
preserves the old unit, installs atomically, reloads systemd, and verifies the
effective timeout and fragment. Failure restores the old bytes and timer
state. Receipts and the rollback backup remain under
`/data/monday/evidence/health-unit-releases/<unit-sha256>/`. Read back that receipt,
the installed unit hash, `TimeoutStartUSec`, and timer state independently.
Then run the installed health executable and observe a real timer invocation;
a successful unit install alone does not establish healthy data collection.
Rollback uses the receipt's `before.service` with the same stop/install/reload
and independent readback procedure, without removing historical monitor state.

The measured 23-job retention scan took 225 seconds on the collector. The
aggregate reader limit is 300 seconds, its health child 360 seconds, and the
monitor service and GitHub Cloud Assistant invocation 480 seconds. The workflow
polls for 600 seconds. The invocation explicitly overrides the stored command's
older timeout; changing the poll window alone is insufficient. Keep all these
budgets aligned when the retained index or monitor implementation changes.
JSON output is compact and reports archive span/break counts instead of copying
the growing archive lists into Cloud Assistant's bounded stdout buffer. The
collector's original `health.json` retains those complete lists. Breaches,
warnings, admission status, and recovery custody semantics are unchanged.

The service must NOT add `ConditionPathIsMountPoint=/data`: the whole point of
the mount check is to detect and alert when `/data` is missing.

### Continuous Binance research windows

The collector's `health.json.archive_coverage` and host monitor report the
recording spans of the most recent 512 successfully read-back uploads. They
retain capture-session IDs and object/manifest hashes in
`upload-status.json.archive_segments`. A recording gap (including a one-nanosecond
seam gap), overlap, session/symbol change or unsafe segment breaks the span;
hour and date directory boundaries do not. Restarted or damaged status starts
with unknown/empty evidence; it never fabricates the missing past. The original
OSS objects remain the complete history.

`eight_hour_candidate_available` is manifest coverage only. Its
`native_tape_verification` and `calendar_admission` stay `pending`. Neither
process health, hour presence nor upload success constitutes research admission.

For independent readback, download the immutable triplets to a task-owned
validation location and freeze an index with external SHA-256 anchors:

```json
{"schema":"monday.archive_continuity_index.v1","start_ns":1789430400000000000,"end_ns":1789459200000000000,"segments":[{"data_path":"/work/task/part-....jsonl.zst","object":"oss://bucket/lake/raw/.../part-....jsonl.zst","data_sha256":"<64 hex>","manifest_sha256":"<64 hex>"}]}
```

List all required segments in recording order, including the segment that
covers each window endpoint. Run `binance-lob-archiver --audit-archive-index
/work/task/index.json` and preserve stdout plus the exit code. This uses the
native sequence, trade, checkpoint, manifest and `_SUCCESS` checks across the
entire window, loading one decoded segment at a time. A failed chain emits a
negative report and exits nonzero. `eight_hour_tape_available` requires a
verified window of at least eight hours; native materialization and per-second
calendar admission are still required separately. Manifest or index parse/hash
errors fail before a report is emitted.

Dynamic `SYMBOLS=ALL` catalog refresh runs independently of event consumption;
only a real scope change rolls the capture generation. That boundary is explicit
and is never joined into a continuous research span.

Removing the six-hour systemd deadline does not provide seamless WebSocket
handover. A disconnected depth shard invalidates affected books and requests
new snapshots; unsafe intervals remain excluded. Deliberate disconnects and
connection expiry beyond 24 hours need their own overlap/handover verification.

### Data completeness check

`deployment/aliyun/data-completeness-check.sh` (#882) is a POSIX `sh`,
read-only OSS reconciliation: it compares EXPECTED vs ACTUAL hour partitions
in the `lake/raw/` lake for every production dataset and fails closed (exit 1)
on any missing expected partition, triplet violation in an expected hour, or
OSS listing failure. It guards
against silent hour-level holes like the 2026-08-14 audit findings (a ~36-hour
USD-M gap, scattered Bybit single-hour losses, Polymarket data stopping ~12
hours before the reported outage).

Governed datasets and their completeness rules:

| Dataset | Lake prefix | Rule |
| --- | --- | --- |
| `binance-spot` | `venue=binance/market=spot/dataset=spot_all/shard=all/` | hour present; each `*.jsonl.zst` carries `.manifest.json` + `._SUCCESS` |
| `binance-usdm` | `venue=binance/market=usdm/dataset=usdm_perpetual_top100_lob_trade/shard=all/` | same triplet |
| `bybit-options` | `venue=bybit/market=option/dataset=options_quotes/` | hour present; each `*.ndjson.zst` carries its `.zst`-stripped `.manifest.json` (no `_SUCCESS` by design) |
| `polymarket-crypto-expiry` | `venue=polymarket/dataset=crypto_expiry/` | hour present; triplet |
| `binance-usdm-reference` | `venue=binance_usdm/dataset=reference/` | hour presence only (batch-partitioned, listed with `-d`) |

An hour is expected once it has ended and the per-dataset grace lag has passed
(default 1 hour: the current hour is still collecting and the previous hour may
still be in flight). Configuration: `COMPLETENESS_WINDOW_DAYS` (default 2),
`COMPLETENESS_GRACE_HOURS` plus per-dataset
`COMPLETENESS_GRACE_HOURS_{SPOT,USDM,BYBIT,POLYMARKET,REFERENCE}`, and the
usual `OSS_BUCKET`/`OSS_ENDPOINT`/`OSS_REGION`/`ALIYUN_PROFILE`. For the
new USD-M Top-100 LOB prefix, `COMPLETENESS_START_EPOCH_USDM` may pin the
UTC activation epoch; when omitted, the checker infers the earliest landed
hour in the reconciliation window and fails closed if no hour has landed, so
pre-launch hours are not reported as missing. The JSON report (`--json`, or
`--output FILE`) carries per-dataset `expected_hours`, `present_hours`,
`missing_partitions`, `triplet_violations`, `latest_landed_hour`,
`lag_seconds`, and the activation boundary/source.
`test-data-completeness-check.sh` is the self-contained offline contract test
(stubbed `aliyun ossutil ls` over a fixture lake).

Install (a governed runtime change, same controller/target/rollback template
as the health monitor above):

```bash
sudo install -m 0755 deployment/aliyun/data-completeness-check.sh \
  /opt/monday/bin/data-completeness-check.sh
sudo install -m 0644 deployment/aliyun/data-completeness-check.service \
  deployment/aliyun/data-completeness-check.timer \
  /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now data-completeness-check.timer
```

The timer runs hourly at :35 (after the :23 upload sweep); the oneshot writes
its JSON report to `/var/lib/monday-data-completeness/report.json`. Rollback:
`sudo systemctl disable --now data-completeness-check.timer`, remove the three
installed files, `sudo rm -rf /var/lib/monday-data-completeness`, and
`sudo systemctl daemon-reload`.

### Cloud Monitor disk alarm (PRIMARY)

The on-host timer and the GitHub workflow cannot alert if the host is
unreachable or the repository cannot run, so the primary alert must live in
Aliyun Cloud Monitor on the ECS itself. Create a metric alarm for instance
`i-6we6afeqsvv8uo1ixmyo` on the root-disk utilization metric with two
threshold tiers (an alarm group is configured per tier):

- warn: disk free < 25% — about 5.6 hours of runway at the 2026-08-05/06 fill
  rate (~120-130 GiB/day) before the 10% threshold.
- critical: disk free < 10% — collection failure territory.

Representative alarm configuration (adjust `ContactGroups` and the webhook, and
apply through the Cloud Monitor console so field names match the current API
version):

```json
{
  "ruleName": "monday-collector-disk-warn",
  "instanceId": "i-6we6afeqsvv8uo1ixmyo",
  "metricName": "DiskUtilization",
  "statistics": "Average",
  "period": 300,
  "comparisonOperator": "GreaterThanThreshold",
  "threshold": 75,
  "evaluationCount": 1,
  "contactGroups": ["monday-oncall"],
  "notifyType": "warning",
  "recoverNotify": true,
  "level": "WARN"
}
```

```json
{
  "ruleName": "monday-collector-disk-critical",
  "instanceId": "i-6we6afeqsvv8uo1ixmyo",
  "metricName": "DiskUtilization",
  "statistics": "Average",
  "period": 300,
  "comparisonOperator": "GreaterThanThreshold",
  "threshold": 90,
  "evaluationCount": 1,
  "contactGroups": ["monday-oncall"],
  "notifyType": "critical",
  "recoverNotify": true,
  "level": "CRITICAL"
}
```

The `monday-oncall` contact group must contain both an email address and a
DingTalk webhook robot, and recovery notification must be enabled so a resolved
incident is visible. Cloud Monitor is the PRIMARY channel because it fires even
when every GitHub and repository path is down.

Live alarm identity (created 2026-08-08 via `PutResourceMetricRule`,
readback-verified with `DescribeMetricRuleList`; both rules enabled,
`AlertState: OK`, recovery notification on):

- `monday-collector-disk-warn` — `acs_ecs_dashboard/diskusage_utilization`,
  instance `i-6we6afeqsvv8uo1ixmyo`, Average > 75% for 3 consecutive 60s
  periods, Warn level, contact group `云账号报警联系人`.
- `monday-collector-disk-critical` — same metric and scope, Average > 90% for
  3 consecutive 60s periods, Critical level, same contact group.

Deviation from the representative JSON above: period 300 is not a supported
alarm period for `diskusage_utilization` (the metric supports 15/60/900), so
the live rules evaluate 60s × 3 consecutive periods.

Open gaps: (1) the CloudMonitor guest agent does not report
`diskusage_utilization` for this instance (zero datapoints in the 7 days before
2026-08-08), so the alarms cannot fire until the agent is installed on the
host; (2) the `monday-oncall` contact group with email + DingTalk webhook does
not exist yet — the rules currently notify only `云账号报警联系人` and have no
webhook.

### GitHub Actions workflow (fallback)

`.github/workflows/monitor-collector-host.yml` runs every 15 minutes. It
refreshes `origin/main`, invokes `/opt/monday/bin/monday-collector-health.sh
--json` on the host through Cloud Assistant (the same RunShellScript/Base64
invoke pattern as `rust-lob-control-plane.sh`), decodes the JSON, and when
`ok:false` opens or appends a single `needs-triage` GitHub issue (deduped by
open-issue search) following the `docs/agents/issue-tracker.md` lifecycle. It
also opens an issue when the invocation itself cannot return a snapshot.

Prerequisites: repository secrets `ALIYUN_ACCESS_KEY_ID` and
`ALIYUN_ACCESS_KEY_SECRET` whose RAM policy is scoped to
RunCommand/DescribeInvocationResults on `i-6we6afeqsvv8uo1ixmyo` in
`ap-northeast-1` (no broader ECS or OSS grants). See the workflow header.

The companion `polymarket-reference-collector.service` polls the official Gamma and
Data APIs every 30 seconds. It writes complete Gamma market payloads (including
volume, tick size, minimum order size, fee fields, token/outcome mappings, and status),
all public taker and maker trade prints, and closed-market settlement payloads to
`/data/monday/spool/polymarket-reference/`. Its independent uploader publishes the
same content-addressed artifact triplet under
`lake/raw/venue=polymarket/dataset=crypto_expiry_reference/`. Stable trade IDs and a
persisted overlap state prevent duplicate trade prints across polls and restarts.
An in-place v1-to-v2 migration locally isolates the old active tape, reopens completed
markets, and emits a complete v2 overlap. Historical v1 objects remain readable only
under their explicit supersession markers; there is no long-lived canonicalizer
process. After settlement,
trade polling continues for at least 30 minutes after the latest observed change and
requires three additional stable polls before a market is marked complete. Malformed
trade rows are isolated and counted by reason in `health.json` instead of blocking
valid rows.
The collector discovers the full 24-hour settlement lane on every cycle, but bounds
Data API trade requests to 200 markets per cycle. Markets in the active/finalization
window and failed retries are always selected first; the remaining historical lane
rotates by oldest successful poll so cold-start backfill cannot prevent health from
advancing. `priority_trade_backlog` must be zero for the shadow gate to accept a
health sample, while `deferred_trade_markets` makes bounded historical backfill
explicit rather than silently claiming full-cycle trade coverage. Every Data API
request, including a second pagination request for the same market, passes through a
shared start-time pacer with at least 125ms between request starts. Up to four requests
may remain in flight, and each processing chunk retains at most four market responses,
so slow I/O overlaps without creating an unbounded request or memory fan-out. An
absolute 180-second cycle deadline cancels stalled network work and fails closed.
A separate OS-thread watchdog enforces the same wall-clock deadline across synchronous
tape fsync and atomic state publication, where a cooperative Tokio timeout cannot
preempt non-yielding work. Health evidence over that duration is rejected by the
shadow gate.
The 200-request budget and the collector units' 1536MiB/2048MiB memory high/max
limits are a measured pair. The budget was raised from 112 to speed historical
trade backfill without raising concurrency: at most four requests remain in
flight and each chunk retains at most four market responses, so the measured
memory calibration below still bounds the same working set. A Tokyo cold-start
probe covered all 112 priority markets in 31.425 seconds with zero priority
backlog. The retired 384MiB high
watermark prevented health publication, while a later formal shadow reached a
538,951,680-byte peak and continued incrementing `memory.events high` under the
512MiB watermark. July 17 formal gates then measured 586.1MiB, 605.8MiB, and
601.9MiB cold-start peaks under the former 576MiB watermark without reaching
`MemoryMax=768M` or recording an OOM. The 672MiB watermark restores measured
headroom without changing that hard limit. On 2026-08-01 the tracked catalog
(6509 markets, 316k retained trade ids) outgrew the 672MiB high watermark: a
production shadow gate (`329edad2`) failed with `memory.events high` growth
during cold-start backfill. The 1536MiB/2048MiB pair doubles the former
watermark within the Tokyo host budget and is the new calibration for the
enlarged catalog. It is calibration, not promotion
evidence: the formal gate still requires zero high/max/OOM events. The health policy
pins the budget so a later default drift cannot silently invalidate that evidence.
Both reference units reserve up to 80% of one CPU so observed collector work can
complete before the same 180-second fail-closed deadline; the quota does not relax
the deadline, completeness checks, or any execution boundary.
The host, cgroup pressure, invocation IDs, and control probes are recorded in
`docs/reports/polymarket-shadow-memory-calibration-2026-07-16.md`.
The shadow gate allows a separate 60-second initial-health grace after that
deadline so a cycle completing at the boundary can finish durable health
publication before the first sample. This does not relax the 180-second health
policy: a real timeout still exits or restarts the candidate and fails the
identity checks.
The shadow unit uses `Type=exec`, so `systemctl start` returns only after the
pinned Rust executable has completed `execve`; the first PID, executable, and
command-line identity check cannot race a pre-exec service process.
`cycle_started_at` preserves the API snapshot boundary, while `updated_at` and
`last_success_at` are stamped only after tape and state durability completes;
`cycle_duration_ms` makes the 240-second gate freshness budget directly auditable.
Each append batch rolls back to its starting offset if write or fsync fails, so a retry
cannot duplicate a durable prefix, suppress a required hourly metadata seed, or leave
a partial record behind. A durable per-hour seed marker also forces Rust metadata when
cutover inherits a current-hour Python tape. Discovery is fail-closed unless every
configured asset is present; `health.json.missing_target_symbols` must remain empty.
Neither companion unit contains private keys or an execution command.
Both companion units use the same `polymarket-raw-ops` Rust binary. Its
`collect-reference` subcommand owns metadata/trade/settlement collection and its
`upload` subcommand owns validation, compression, OSS upload, and remote readback.
Retired Python collectors and uploaders are rollback inputs only and are never
reintroduced as application code. The root-only shadow-gate and cutover controls
remain part of the release bundle until the Python-to-Rust migration and its rollback
retention window are complete; they do not collect data or execute trades.

The one-hour shadow compares trades by event timestamp and exact stable record ID.
It retains the full common retrieval cutoff but applies a 10-minute trade-event
maturity lag, matching the measured bounded delay of the rotating Data API poller;
the mature legacy and Rust ID sets must still be exactly equal. Trade context is
joined to the latest metadata for each trade's market ID before the cutoff instead
of reusing the settlement-oriented market-end projection, and those two context
snapshots must have the same governed values even when the market is outside the
normal metadata event projection. Evidence includes both trade-ID set differences
and context-value mismatch market IDs.
When the shadow defers trade emission until settlement plus the 1800-second
finalization lag plus stable polls (post-#680 semantics) while the baseline
emits trades continuously, no mature shadow trade can exist inside the gate
window, so the trade coverage, field, and byte trio is unsatisfiable by
construction. The gate then adjudicates that trio instead of requiring it from
the verifier: settlement, metadata, rotation, asset, and dedupe parity must
still pass, the shadow must not emit any trade the baseline lacks, the shadow
finalization pipeline must demonstrably advance during the observation (a
growing stable-poll maximum — zero until the lag elapses — or a growing settled
maximum, from running-maxima samples of the bounded fresh-spool state), and the
canonical upload still runs. Emission modes are classified by the
collect-reference CLI contract: #680 removed the --max-retained-trade-ids flag
exactly when deferred finalization replaced per-poll emission, and any probe
uncertainty classifies continuous so full trade parity applies. The
verdict records the applied trade parity mode, both detected emission modes,
the raw verifier checks, and the reason (issue #868). When both sides defer
emission and no market closes early enough to finalize inside the window, the
same unsatisfiable trade family fails on both lanes; the gate adjudicates the
zero-trade shape like the contained recovery, additionally requiring full
baseline settlement coverage while tolerating rust-only settlements from the
baseline tape deletion race (gate #6). A fully passing verifier keeps full
trade parity unchanged.
The production uploader deletes each baseline tape right after its OSS upload,
so the gate hardlinks every lookback-window baseline tape into the evidence
directory at observation start and again just before verification, and the
verifier reads that snapshot instead of the live spool; the hardlinks are
released once the distilled parity verdict is written.
Settlement parity uses each market's end time with a 15-minute lookback and a
10-minute maturity lag, because independent 30-second polling schedules can record
the same closed market on opposite sides of a wall-clock boundary. Every mature
legacy settlement and metadata record must exist in Rust with the same canonical
value. Metadata parity validates each complete raw provider row, then compares the
immutable identity, timing, outcome/token, tick, size, fee, and `negRisk` projection;
tick and size must be finite and positive, and the fee/`negRisk` flags must be
booleans. Enabled fees must be finite and non-negative; disabled fees may be
absent or null and are normalized to null before comparison. Tick, size,
`feesEnabled`, and `negRisk` are required rather than silently omitted from the
projection. Independently sampled lifecycle fields such as `active`, `closed`, and
`acceptingOrders` are not cross-lane byte-equality inputs. Additional valid Rust
records are allowed, but a legacy-only record or any governed shared-value mismatch
still fails closed. Field parity checks the governed record contract on both lanes
rather than requiring every historical provider field to be identical.

Obtain the immutable collector artifact on the ECS as a root-owned,
non-group/world-writable directory. Run the staging command from the root-owned,
exact source checkout used for that artifact; never execute a script extracted
from an unverified artifact as root. The command requires its own bytes to match
the candidate control release, then verifies and atomically publishes the complete
release. It rejects mixed source identities, wrong sidecars, unexpected or
symbolic control entries, and an existing manifest-addressed destination:

```bash
set -euo pipefail
artifact_dir=$(pwd -P)
source_tree=/root/monday-release-source
stage_command="$source_tree/deployment/aliyun/polymarket-raw-ops-cutover.sh"
source_revision=$(sudo git -C "$source_tree" rev-parse HEAD)
[[ -z $(sudo git -C "$source_tree" status --porcelain --untracked-files=no) ]]
candidate_dir=$(sudo "$stage_command" stage "$artifact_dir" "$source_revision")

candidate_sha=$(jq -er '.candidate.sha256' \
  "$candidate_dir/polymarket-raw-ops-release.json")
gate_control="$candidate_dir/polymarket-raw-ops-gate-control.sh"
sudo "$gate_control" install
gate_status=$(sudo "$gate_control" start \
  "$candidate_dir/polymarket-raw-ops" "$candidate_sha" "$source_revision")
gate_invocation=$(jq -er '.systemd_invocation_id' <<<"$gate_status")

# Run this status command after the supervised systemd Gate becomes terminal.
gate_terminal=$(sudo "$gate_control" status "$candidate_sha" "$gate_invocation")
jq -e '.terminal_state == "passed"' <<<"$gate_terminal" >/dev/null
gate_receipt="/data/monday/evidence/polymarket-gate-jobs/$candidate_sha/$gate_invocation/receipt.json"
pinned_control_dir="/opt/monday/releases/polymarket-raw-ops/$candidate_sha/control"
cutover_json=$(sudo "$pinned_control_dir/polymarket-raw-ops-cutover.sh" \
  cutover "$candidate_sha" "$gate_receipt")

# Run once both production lanes have published a fully post-cutover segment.
# This is a one-shot readback; it never waits for the next hourly rotation.
cutover_dir=${cutover_json%/*}
readback=$(sudo /opt/monday/control/polymarket-raw-ops/polymarket-raw-ops-cutover.sh \
  readback "$cutover_dir")
jq -e '.result == "active_complete" and .runtime_identity_verified == true
  and .oss_triplets_verified == true' <<<"$readback" >/dev/null
```

Staging does not replace active global controls or production units. The Gate pins
the verified controls under the immutable candidate release; only a successful
cutover may install them globally. Readback uses the installed controller, requires
the exact cutover PID and invocation to remain active with zero restarts, and
downloads both production `data`/`manifest`/`_SUCCESS` triplets into bounded
`/run` scratch space. It fails until both upload queues are empty and each
manifest starts after the success marker publication second. The slow OSS downloads
do not hold the release lock, so rollback remains available; the final runtime and
upload-status snapshots are revalidated under the lock. Archive the JSON output
separately from the immutable cutover directory.

The Rust shadow unit must complete its configured observation window and publish
fresh fail-closed health before the reference collector is promoted. Evidence binds
the candidate binary digest, source revision, symbol set, settled market payloads,
and upload readback. Any stale health, missing symbol, sequence gap, or identity
mismatch blocks promotion. Live execution remains disabled; this lane only collects
and archives public market data.
The fail-closed health check admits one bounded exception: the Polymarket
data-api enforces a hard pagination offset ceiling (10000) on the trades
endpoint, so a market whose trade history grows past it can no longer be fully
fetched. The collector defers such a market to the next cycle instead of
crashing; the defer is designed behavior, not data corruption. The Rust health
policy admits `api_errors` only when every entry is a pagination-defer notice
within the same bound as the legacy bounded HTTP 429 tolerance
(`ceil(target_markets/100)` clamped to 3..32) and `truncated_trade_markets` is
exactly the set of condition_ids those notices cover. Any other `api_errors`
entry, an uncovered or duplicated truncated market, a defer notice without a
matching truncated entry, or a defer count above the bound still fails closed.
The gate detects either the legacy Python writer or the active immutable Rust
release. A legacy-Python Gate does not wait for health publication or freeze the
writer identity; the hardlinked baseline tape snapshot in the evidence
directory is the parity input and Python remains
untouched for rollback. Cutover binds the current canonical Python identity only
for its short transition. An active immutable Rust baseline still freezes its PID,
systemd restart counter, and `InvocationID` throughout the Gate, with one bounded
exception: the pinned identity is the baseline *software* — the immutable release
digest, the exact command line, and the exact unit fragment — not one process.
If the baseline collector crashes and systemd (`Restart=always`) restarts it, the
Gate re-admits the new MainPID and `InvocationID` only when the fragment,
drop-ins, effective `ExecStart`, live command line, and release digest (re-bound
through `/proc/<new-pid>/exe`) are all unchanged, the baseline health file is
still fresh and fail-closed clean, and the journal since the last verified
identity shows the failed main process plus systemd's automatic
`Scheduled restart job` record for the new restart counter with no operator
`Stopping` record — an operator `systemctl restart` never schedules a restart
job, so manual intervention still fails closed. Conditions that observe the
crash→restart transition are resampled within bounded budgets instead of being
trusted from one sample: the ActiveState/MainPID pair is repolled until the
unit settles to active with a main PID (30 seconds, well past `RestartSec=5`),
so a transient `failed`/`inactive` sample between the exit and the
auto-restart is not mistaken for a terminal state, and the journal evidence is
reread after each `journalctl --sync` for up to 30 seconds so crash and
`Scheduled restart job` records that are not yet visible are awaited rather
than rejected. A condition that is still unmet when its budget expires fails
closed, and every rejection names the exact failed condition with its observed
and expected values in the Gate log. At most three such supervised
crash restarts may be adjudicated per Gate; beyond that bound, or on any other
identity change, the Gate fails closed. Every adjudicated transition is recorded
in the gate evidence under `baseline_crash_restarts`. After the baseline
writer is stopped, cutover explicitly resets the inherited counter and requires the
new Rust process to remain at zero for post-start verification.
During the observation window a baseline health sample whose only violation is
a non-empty `api_errors` (for example a per-market HTTP 429 that clears next
cycle) is tolerated for one health-freshness budget (240 seconds) for any
baseline mode; a baseline that keeps erroring past the budget, or violates any
other health field even within it, still fails closed.
PID and `NRestarts` are not sufficient across the final stop boundary, so the gate
also freezes each unit's systemd `InvocationID`. Immediately before stopping the
shadow or baseline writer, the control captures a synced journal cursor; after the
stop it scans only records after that cursor, rejects evidence of a new invocation
or restart, and rechecks the frozen restart counter. This closes the race between
the final live identity check and `systemctl stop`.

A cutover is successful only when its evidence directory contains `cutover.json`
and an adjacent, single-line `PASSED.sha256` that verifies exactly that JSON with
`sha256sum --check --strict`. Either file by itself is provisional and must not be
treated as promotion evidence. Any failed transition or automatic or requested
rollback invalidates that success pair; the retained failed/rollback artifacts are
for forensic review only and cannot authorize Rust production. Before rollback can
change any service, the marker is atomically renamed to
`PASSED.rollback-pending.sha256` and synced. A failed or interrupted restore therefore
leaves an explicit pending marker rather than stale Rust-production authorization;
successful automatic recovery finalizes it as `PASSED.invalid.sha256`, while a
requested rollback finalizes it as `PASSED.rolled-back.sha256`. Each renamed marker
continues to verify the unchanged `cutover.json`; none can substitute for the exact
canonical `PASSED.sha256` required to authorize Rust production.

Each service opens bounded WebSocket shards, records every diff, fetches a REST
Top-100 snapshot, validates sequence continuity, writes replay checkpoints, compresses
hourly segments, and uploads `.jsonl.zst`, `manifest.json`, and `_SUCCESS` to OSS.
`health.json` under `/data/monday/spool/binance-lob/<market>/` reports freshness,
symbol coverage, bridge state, gap count, free disk space, and whether the 20GiB
warning threshold is active. It also reports pending upload count, last upload
success/error, and an upload warning so OSS failures cannot look fully healthy.
A silent WebSocket shard fails after
`STALL_TIMEOUT_SECONDS`. Receiver cleanup is bounded to five seconds so a stuck
WebSocket close handshake cannot block reconnection. A separate process watchdog
exits after 180 seconds without any market-data frame, allowing systemd to recover
even if the runtime stalls. The watchdog remains armed across ordinary session
reconnects, but global shutdown disarms it before shutdown becomes visible to
session tasks. This prevents bounded final segment compression (up to
`ZSTD_TIMEOUT_SECONDS`) from being mistaken for a market-data stall. Low disk
space emits a warning but does not pause collection. Successfully uploaded segments are deleted
from the local spool immediately. Pending segments are retained when OSS upload
fails so the collector never creates a silent data hole merely to reclaim space.
The shared pending-diff budget still bounds initialization bursts. The collector refreshes
the dynamic active-symbol catalog in the background every six hours. A changed
`SYMBOLS=ALL` catalog starts a new capture generation after preserving the old
tail as unsafe; unchanged catalogs keep their existing recording. The fixed
USD-M top100 scope has no scheduled generation or process restart.

The snapshot bridge timeout is 120 seconds after the last initial snapshot request
finishes. This gives the full-market queue time to apply the tail of Spot and USD-M
snapshots without turning normal initialization backlog into a reconnect loop.

Current coverage:

- `spot`: every active Binance spot symbol; `TRD_GRP_261` symbols are tagged as
  tokenized securities in manifests.
- `usdm`: every active Binance USD-M perpetual contract.

The July 13 full-market probe measured about 1,450 events/s and 0.46MiB/s on the
wire. With both production services synchronized, the host used about 1.2 CPU
cores and less than 1GiB of service memory. The 80% CPU quota and 3.5GiB memory
limit on each service preserve host headroom during bursts.

## Binance USD-M reference collector lane

The `binance-usdm-reference-collector` publishes a complete snapshot of every
active Binance USD-M perpetual contract every 30 seconds: exchange metadata,
mark/index/funding observations, and open interest, all anchored to the
official `https://fapi.binance.com` server clock. Each poll is published as an
atomic no-clobber batch triplet (`reference.ndjson`,
`reference.ndjson.manifest.json`, `reference.ndjson._SUCCESS`) under
`/data/monday/spool/binance-usdm-reference/lake/raw/venue=binance_usdm/dataset=reference/date=.../hour=.../batch=<observed-at-ns>/`
and is verified by canonical readback before the batch is visible. The lane
has no credentials and no execution path; it is public market data only.

Promotion follows the same three-operation contract as the LOB archiver:
install a digest-addressed release under
`/opt/monday/releases/binance-usdm-reference-collector/<candidate-sha256>/`,
pass the one-hour isolated shadow gate
(`binance-usdm-reference-collector-shadow@<candidate-sha256>.service` observed
by `binance-usdm-reference-shadow-gate.sh`), then promote with
`binance-usdm-reference-cutover.sh <candidate-sha256> <controller>`. The
shadow bundle (`binance-usdm-reference-control.tar.gz`) keeps exactly the
three gate assets;
the production units ship in the separate
`binance-usdm-reference-production-control.tar.gz` bundle, so production
assets can never invalidate a completed shadow gate.

The cutover accepts either an empty new host or one healthy digest-addressed
production release. On an upgrade it first binds the independently released
old collector and uploader, destination environment, and rollback assets by
digest, stops the writer, and drains every
V2 artifact before switching schemas. It revalidates the candidate release
identity, the uploader sidecar digest, the production bundle manifest, and
exactly one immutable `PASSED.sha256` shadow gate before touching systemd. It then
installs the production units, points
`/opt/monday/bin/binance-usdm-reference-collector` and
`/opt/monday/bin/binance-usdm-reference-upload` at the digest-addressed
release, starts the collector without enabling it, requires fresh verifier-
checked health, proves one OSS round trip by draining the spool with the
candidate uploader, requires fresh post-drain health, and only then enables
`binance-usdm-reference-collector.service` and
`binance-usdm-reference-upload.timer`. Failure after the transition starts
disables and runtime-masks every lane unit. On an upgrade it drains any
possible V3 output before restoring V2; if that drain cannot be proven empty,
production remains fail-closed. On a new host it removes candidate symlinks.
The named controller and both release/rollback identities are recorded in
cutover evidence.
Evidence is append-only under
`/data/monday/evidence/binance-usdm-reference-cutovers/` and is valid only as
the `cutover.json` plus single-line `PASSED.sha256` pair verified with
`sha256sum --check --strict`.

The production uploader runs every five minutes from
`binance-usdm-reference-upload.timer`. It re-verifies each local batch with
the canonical artifact verifier, uploads the triplet to
`oss://monday-lob-apne1-1045353359/lake/raw/venue=binance_usdm/dataset=reference/...`
with `aliyun ossutil cp --ignore-existing` under the `ecs-role` profile,
downloads all three objects back, and re-runs the verifier on the remote
bytes before deleting the local batch. An existing remote triplet must match
byte for byte; a conflicting object fails closed and the local batch is
retained. A bad batch never blocks later batches, and failures surface in
`/data/monday/spool/binance-usdm-reference/upload-status.json`.

The 3072MiB high and 3584MiB max watermarks are a measured pair, calibrated the
same way as the Polymarket reference collector limits above. On 2026-07-28 the
USD-M production archiver stopped writing data while its cgroup sat at the
former 2500MiB high watermark: `/proc` showed `__mem_cgroup_handle_over_high`,
so memory-high reclaim throttling stalled the process in D state at about
2.75GiB RSS without ever reaching `MemoryMax=3200M` or recording an OOM. That
throttled footprint understates real demand because the initial full-catalog
snapshot sync allocates above the steady-state working set. The 3072MiB
watermark restores measured headroom above the 2.75GiB footprint, and the
3584MiB hard limit covers initial-sync and catalog-growth overshoot. Host
budget: the 7.5GiB host reserves about 1GiB for the OS and journald, the
Polymarket tape and reference collector cap at 512MiB and 768MiB, and the
short-lived upload units are transient, leaving about 5.25GiB of steady-state
budget for both archivers. Both instances share this template, so the new caps
formally oversubscribe that budget at the hard limit; this is accepted because
the watermarks are caps rather than reservations, the Spot instance currently
measures healthy below the former watermark, and `MemoryMax` remains the OOM
backstop protecting the OS. If the Spot working set later grows to the USD-M
level, the host needs a resize rather than a further raise. It is calibration,
not promotion evidence: the production gate still requires CPU accounting and
peak memory to stay inside the systemd limits.

## Bybit Options collector lane

The `bybit-options-archiver` is the repo-governed Bybit v5 options market-data
collector. It subscribes to the public Bybit v5 options public-trade and ticker
WebSocket feeds, discovers the full option symbol catalog, and writes immutable
hourly segments of canonical quote events under
`/data/monday/spool/bybit-options/lake/raw/venue=bybit/market=option/dataset=options_quotes/...`
(`.ndjson` while active, `.zst` after compression). The uploader publishes the
compressed segments to
`oss://monday-lob-apne1-1045353359/lake/raw/venue=bybit/market=option/...` under
the `ecs-role` profile and verifies each object by readback before recycling the
source segment.

The lane was brought back after the 2026-08-05/06 Aliyun disk-full incident
caused by the unmanaged Bybit options archiver. Three defects caused unbounded
local growth and were fixed in this governed lane:

1. **No spool cap and no low-disk gate.** `MIN_FREE_GB` (default `20.0`) and
   `BYBIT_OPTIONS_SPOOL_MAX_BYTES` (default `53687091200`, 50 GiB) are enforced
   by the writer before opening or rotating a segment and by the uploader before
   compressing. Both bail out fail-closed, and `disk_free_gb`, `disk_warning`,
   and `spool_warning` are surfaced in `health.json`.
2. **Uploader never recycled the source segment.** The uploader now writes a
   `.uploaded.json` marker only after verified OSS readback and then recycles
   the raw `.ndjson`. The `.zst` is retained locally as a bounded fallback and
   swept after `BYBIT_OPTIONS_LOCAL_ZST_RETENTION_SECONDS` (default 2 days).
3. **Bare WS connect and fixed 2 s reconnect.** The WebSocket handshake now
   carries a `monday-bybit-options-archiver/<rev>` User-Agent plus Origin and
   app_id headers per Bybit v5 requirements, and reconnects use bounded
   exponential backoff `(backoff*2).min(30)`, reset to 1 s on success.

### Units and environment

- `bybit-options-archiver.service` — the collector, `RuntimeMaxSec=21600`,
  `AssertPathIsMountPoint=/data`,
  `ReadWritePaths=/data/monday/spool/bybit-options`,
  `CPUQuota=80%`, `MemoryHigh=1G`/`MemoryMax=1536M`.
- `bybit-options-upload.service` — `--upload-only` oneshot uploader run by
  `bybit-options-upload.timer` (5-minute cadence), same fail-closed env.
- Governed env baked into both units: `MIN_FREE_GB=20.0`,
  `BYBIT_OPTIONS_SPOOL_MAX_BYTES=53687091200`,
  `BYBIT_OPTIONS_SPOOL_DIR=/data/monday/spool/bybit-options`,
  `BYBIT_OPTIONS_LOCAL_ZST_RETENTION_SECONDS=172800`, and the OSS identity. The
  deploy lane refuses a rendered unit that drops `MIN_FREE_GB` or the spool cap.

### Promotion (staging -> shadow gate -> cutover)

1. **Stage** a digest-addressed release with
   `bybit-options-archiver-deploy.sh install <artifact-dir> <source-revision>`.
   The script stages `/opt/monday/releases/bybit-options-archiver/<sha>/`
   (binary + deployment bundle + `release.json`), renders the systemd units, and
   points `/opt/monday/bin/bybit-options-archiver-shadow` at the candidate. It
   never starts production.
2. **Gate** the candidate for at least one hour with
   `host-bybit-options-shadow-gate.sh <candidate-sha256>`. The shadow runs as a
   transient `bybit-options-shadow.service` against the isolated
   `/data/monday/spool/bybit-options-shadow`, settles to full-catalog health,
   and is observed for the full duration against the runtime health policy
   (`bybit-options-runtime-health-policy.jq`), monotonic freshness
   (`bybit_options_observe_health_freshness`), zero restarts, and a fail-closed
   drain. Passing evidence is append-only under
   `/data/monday/evidence/bybit-options-shadow-gates/<sha>/<bundle>/runs/<id>/`
   as `gate.json` plus single-line `PASSED.sha256`, validated by
   `bybit-options-shadow-gate-policy.jq`.
3. **Cut over** with `host-bybit-options-cutover.sh <candidate-sha256>`. The
   cutover revalidates the release identity, the deployment bundle digest, and
   exactly one immutable production-eligible `PASSED.sha256`, then stops the
   previous release (or starts green-field), drains the canonical spool with the
   candidate uploader, renders and installs the candidate units, clears stale
   health, starts the collector, and requires fresh full-catalog health before
   enabling the unit and the upload timer. Failure after the transition starts
   restores the previous release (or disables and masks the local unit fragments) and
   writes `cutover.json` evidence under
   `/data/monday/evidence/bybit-options-cutovers/`.

Upgrade preflight rejects historical `.ndjson.active` orphans before stopping
production; only files actually open for writing by the verified old MainPID
are admitted. Unit masks replace the `/etc/systemd/system` fragments after
verified backups, since `/run` masks cannot override those local files.
Candidate fragments are installed only after drain succeeds.

For a hash-pinned failed upgrade at `drain-old-production-with-candidate` that
never started the candidate, the same entrypoint supports:

```bash
host-bybit-options-cutover.sh resume-rollback \
  --failed-receipt "$FAILED_RECEIPT" --failed-receipt-sha256 "$FAILED_SHA" \
  --rollback-snapshot-sha256 "$OLD_SNAPSHOT_SHA" \
  --orphan-inventory "$INVENTORY" --orphan-inventory-sha256 "$INVENTORY_SHA" \
  --request-id "$REQUEST_ID"
```

The explicit `monday.bybit_orphan_inventory.v1` inventory binds the complete
historical file set, full hashes, filesystem fingerprints and failed host state.
With every unit inactive, the controller rechecks those bytes and atomically
moves the unchanged `.active` files into that failed transaction's custody
directory, then releases the spool lock before real drain and verified old-P
restoration. The original failure receipt is never overwritten; recovery runs
append beneath `rollback-recoveries/<request-id>/`. `result=restored` means the
old production was restored. Custody means retained evidence, not recovered,
uploaded or replay-eligible data. No `ignore`, forced empty spool, tail deletion,
or Rust finalization is performed.

The lane is fail-closed: the collector and uploader stop writing when the spool
mount drops below `MIN_FREE_GB` or pending raw bytes reach
`BYBIT_OPTIONS_SPOOL_MAX_BYTES`, and no release can be promoted without a
full-duration shadow gate and a verified deployment bundle. Do not run the
unmanaged legacy binary, do not start `bybit-options-archiver.service` before
its gate, and never delete a spool by hand.

## Backtesting storage boundary

Use OSS raw segments as the immutable source of truth, not as the repeated query
format. Validate `_SUCCESS`, SHA-256, snapshots, and sequence-gap status, then
materialize selected partitions as Parquet. A research host caches those Parquet
files locally and uses DuckDB for filtering, joins, feature datasets, run lineage,
and result metadata. The Rust `apps/replay` / `apps/backtest` path owns order-book
replay, fees, latency, slippage, fills, and capacity simulation.

This is a deterministic replay contract for the state captured from a Top-100
snapshot seed plus sequence-checked diffs; it is not a complete venue-depth
contract. Deep unchanged levels can move into the visible range after enough
near-book deletions without appearing in a diff, so manifests explicitly set
`venue_depth_complete=false`. Top-20/Top-50 imbalance research must validate the
acceptable snapshot age and churn window for each experiment. Strategies that
require guaranteed depth completeness or market-impact modeling need a separately
benchmarked deeper or periodically refreshed snapshot dataset.

ClickHouse is optional for always-on shared analytics, dashboards, and derived
realtime features. It is not required for the first backtest pipeline and should
not duplicate the complete raw OSS tape.

### Oversized all-market segments: slice then materialize

Production `spot_all`/`usdm_all` hour segments can decompress past the 2 GiB
market-tape seal bound, which keeps them out of
`binance-replay-parquet-materializer`. The `binance-market-tape-slicer` binary
(hft-research-materializer) rewrites one digest-verified segment into disjoint
symbol-subset segments: session rows are rewritten to the subset scope,
per-slice manifests and digests are recomputed, and every slice is re-sealed
and re-verified under the unchanged strict market-tape gate while it is still
staged — only a verified slice is published, in data -> manifest -> _SUCCESS
order. The 2 GiB bound is a deliberate resource limit and is not raised.
`deployment/aliyun/binance-lob-slice-materialize.sh` is the batch driver: it
recursively enumerates `date=/hour=` partitions under the governed lake
prefix, downloads each segment triplet, slices it for a requested symbol set,
and materializes every slice with the unchanged materializer into
content-addressed canonical parquet plus a `slice-materialization-run.json`
evidence manifest. State under `WORK_DIR/state/` makes reruns resumable
(completed segment/symbol pairs are skipped; a changed symbol set re-slices),
and any download, slice, or materialize failure, any symbol left pending, an
empty enumeration, or a run-manifest publish failure fails the run.

## Rust-only collector release workflow

The Binance collector deployment lane is Rust-only. The legacy Python collector,
its systemd unit, and its deployment tests are removed. A release has one path:
install a digest-pinned candidate without touching production, optionally sample
host and resource admission, run the formal Gate once, then cut over only by
consuming that Gate's immutable evidence.

All host operations go through Alibaba Cloud Assistant from the local Alibaba
Cloud CLI. The scripts reject regions other than Tokyo
(`ap-northeast-1`), use the configured `default` CLI profile, and never put a
credential in command content. The ECS side uses `MondayLobEcsRole`.

### 1. Install a candidate

The artifact must be a Linux x86-64 Rust binary produced by the approved build,
uploaded to private OSS, and identified by its exact SHA-256. Do not upload a
macOS `target/release` binary. The ACR collector image is a durable container
publication, but the current bare ECS collector consumes the separately pinned
OSS binary.

Run the single operator from a clean checkout at `SOURCE_REVISION`:

```bash
set -euo pipefail
./deployment/aliyun/rust-lob-control-plane.sh release \
  --instance i-REPLACE \
  --uri oss://monday-lob-apne1-1045353359/releases/binance-lob-archiver/REPLACE/binance-lob-archiver \
  --payload REPLACE_WITH_64_HEX_DIGEST \
  --source REPLACE_WITH_GIT_SHA
```

The operator verifies that `SOURCE_REVISION` is the clean current `HEAD`,
publishes a digest-addressed ControllerRelease, and leaves production unchanged.
The release binds the payload (`P`), runtime contract (`R`), deployment bundle
(`B`), and source revision (`S`) into `C = sha256(canonical release.json)`. The
host installs the immutable payload and controller directories; only a later
pair cutover may change production. Payload binaries remain staged under:

```text
/opt/monday/releases/binance-lob-archiver/<artifact-sha256>/deployment/
```

Publication refuses dirty source, mismatched bytes, and rewrites of an existing
identity. It does not start, stop, or restart any service, alter `controller/active`,
touch the data spool, or run a Gate. The controller release is stored under:

```text
/opt/monday/releases/binance-lob-controller/<controller-release-manifest-sha256>/
```

The release root also contains a deterministic payload projection to the exact
digest-addressed binary. `controller/active` is the sole runtime identity link;
installed files are derived cache and must match the active controller bytes.

The same operator invokes all later transitions. It validates exact controller
digests and delegates business checks to the host script shipped by that
controller; it never stores a second state machine or chooses a fallback path.

The committed shadow environments use `SYMBOLS=ALL` for Spot and the same
frozen 100-symbol USD-M production allowlist for Futures. Both keep five-minute
segments, isolated spools, and isolated OSS datasets:

| Market | Shadow spool | Shadow dataset |
| --- | --- | --- |
| Spot | `/data/monday/spool/binance-lob-rust-shadow/spot` | `spot_all_rust_shadow` |
| USD-M | `/data/monday/spool/binance-lob-rust-shadow/usdm` | `usdm_perpetual_top100_lob_trade_rust_shadow` |

The dataset and shard identifiers remain the canonical lane names; every
manifest's explicit symbol list and catalog digest are the authority for its
actual membership.

The formal Gate below is the only candidate correctness and stability lane. The
merged exact-frame parser E2E remains the parser evidence.

Each session proves the exact expected subscription set on every WebSocket
shard with `LIST_SUBSCRIPTIONS` before it requests snapshots. Only a
`binance.market_tape.v2` candidate is eligible for the V2 Gate; it declares its
dataset-specific per-symbol stream-type list in the manifest and every
`session_start` row. Spot keeps the full public tape, while the USD-M combined
dataset declares `depth@100ms` and `aggTrade`; coverage is verified against that
declared list. Historical `binance.market_tape.v1`
evidence remains readable for audit only; it cannot authorize a new V2 release,
Gate, or cutover.
Every segment also retains the sorted stream list returned for each shard in a
SHA-bound `stream_coverage` row, so canonical readback can recompute the exact
catalog (symbols x declared stream types for v2, symbols x 2 for v1) instead
of trusting a boolean alone. The resulting checkpoints, health, and manifests
carry the derived coverage summary; health also publishes an explicit
`full_stream_coverage_verified` decision so deploy policies can pin
full-family coverage without weakening the depth-only readiness fields. A
symbol that receives no depth or trade event during
a segment is complete only when it has an unchanged two-sided snapshot-backed
checkpoint and verified stream coverage; the collector never invents a diff or
trade for a static symbol. Every combined USD-M segment must contain real
`agg_trade` evidence, while Spot retains its stricter aggregate-trade,
raw-trade, and book-ticker checks.

### 2. Run the short production-catalog gate

Before the formal Gate, run one read-only preflight for the exact pair. The
controller release is the only source of the Gate script, helper, and policy;
the candidate supplies only the payload and runtime assets. A bootstrap uses
`direct` only when the active controller is immutable v1 and the running
payload is byte-identical to `P0`:

```bash
set -euo pipefail
./deployment/aliyun/rust-lob-control-plane.sh gate \
  --instance i-REPLACE \
  --from-controller REPLACE_WITH_ACTIVE_CONTROLLER_SHA_OR_direct \
  --candidate-controller REPLACE_WITH_CANDIDATE_CONTROLLER_SHA \
  --preflight-only
```

Preflight emits non-authoritative JSON after validating `C0/C1`, `P1`, `R1`,
`B1`, `S1`, installed production bytes, and the live production systemd/cgroup
topology and executable identity. It creates no Gate evidence and authorizes
neither Gate nor Cutover. Then run the formal Gate once:

```bash
set -euo pipefail
./deployment/aliyun/rust-lob-control-plane.sh gate \
  --instance i-REPLACE \
  --from-controller REPLACE_WITH_ACTIVE_CONTROLLER_SHA \
  --candidate-controller REPLACE_WITH_CANDIDATE_CONTROLLER_SHA
```

The Gate has no compatibility routing. Historical receipts remain readable for
audit but cannot authorize a new transition. Failed Gate attempts block only the
candidate cutover; they never rewrite a release or production state.

The command executes the Gate bytes from the candidate controller directory and
binds the receipt to `C1`, `P1`, `R1`, `B1`, and `S1`. It proves the current pair,
candidate process, market health, and Spot/USD-M OSS evidence before writing one
immutable schema-v8 receipt. A receipt from another controller or payload is
not reusable.

The host gate owns only the runtime transition. A failed Gate blocks cutover,
not Code, CI, Merge, or immutable Release publication. It verifies the candidate,
Spot `SYMBOLS=ALL`, and the exact frozen 100-symbol USD-M production allowlist,
then creates a fresh spool under
`/data/monday/spool/binance-lob-rust-shadow/gate/<run-id>/`, starts
each market sequentially with `SEGMENT_SECONDS=120`, waits at most 240 seconds for initial
configured-catalog health, freezes both session IDs and catalog digests, and then
finishes as soon as one clean segment that starts after that freeze exists. Each market has a
600-second evidence deadline; elapsed monotonic time is recorded, not used as a
minimum observation duration. It never drains or recovers an
older Shadow run. Any incomplete files left by a failed run remain confined to
that run's spool and cannot block the next Gate. During each market observation,
the Shadow uploader retains locally the triplets it has already verified from OSS
so the Gate cannot miss valid evidence between polls. The existing bounded drain
then re-verifies those identical OSS objects and removes the local copies.
The Gate's 120-second run-scoped cadence does not alter the signed production
environment; production cadence is verified independently after cutover.
After Cutover, the production lanes share the signed aggregate slice
`system-binance\\x2dlob\\x2darchiver\\x2dproduction.slice` with a 3072MiB
high watermark and 3584MiB hard limit; each production child remains bounded
at 2048MiB/2560MiB. Gate Shadow workers use a run-scoped aggregate slice and
per-market 1280MiB high watermark/1536MiB hard limit; the source Shadow unit
template remains at 1792MiB/2048MiB and is narrowed by that run-scoped parent
slice when rendered.
Five immutable passed Tokyo gates measured Spot at no more than 664,735,744 bytes
and the former 570-symbol USD-M scope at no more than 1,789,218,816 bytes; the
current USD-M Gate covers only the frozen Top 100. After each Shadow has stopped
and is confirmed inactive, its LOB, aggregate-trade and raw-trade strict
verifiers run sequentially with a 640MiB high watermark and 768MiB hard limit.
The strict phase's admission budget and actual systemd worker limit use the
same byte constant. Preflight and Shadow capture continue to reserve 1536MiB;
the shared Gate slice remains at 1280MiB/1536MiB. Candidate upload drain and
OSS readback retain their 384MiB/512MiB envelopes. Before the Gate and before
every actual phase, it reads
`MemAvailable` together with the production template's automatically assigned
`Slice` and cgroup. Spot and USD-M must share one slice; the parent control
group is `/system.slice/<Slice>` and their two cgroups must be direct children
of it. The parent `cgroup.procs` must be empty, the active child set must be
exactly those two services, and both systemd `MemoryMax` and child `memory.max`
must be exactly 2,560MiB. A stable V2 Gate also requires the active signed
aggregate limits. The one direct v1-to-V2 bootstrap instead records the legacy
aggregate as `legacy-unlimited`; it never changes that live slice. The snapshot records parent
`memory.current`, `memory.peak`, `memory.stat` (`anon` and `file`), and
`memory.events`, plus PID/executable hash and `NRestarts`; PID and restart
changes alone are audit-only, while a five-second monitor fails closed on any
membership, limit, or executable identity drift. A temporarily invalid
snapshot gets a bounded 120-second grace before the monitor fails closed.
Paired reads use the
conservative `MemAvailable`/`anon` values for admission; current, file, peak,
and events remain audit evidence. The required bytes are exactly:

```text
host reserve (1GiB) + phase memory budget +
(candidate production slice MemoryMax - parent memory.stat anon)
```

Active production usage is already reflected in `MemAvailable`; no static
two-lane growth reservation is added a second time. Each phase re-checks the
resource admission immediately before its first start or external call. The
Gate receipt stores the exact per-phase current/sum/growth/reserve/limit/required
values and the production cgroup snapshot; `MemoryPeak` is audit-only, while
`memory.events` must show no new `oom` or `oom_kill` counter. An over-limit or
malformed phase fails closed instead of increasing the host size or weakening
the reserve. A failed admission writes its two available-memory samples,
conservative available value, computed requirement, phase limit, host reserve,
production anonymous usage and production growth budget to stderr before
exiting; it does not create a passed resource sample.
The direct bootstrap Gate records the unlimited legacy slice and the signed
candidate limit separately. Cutover installs the signed slice, clears any
legacy runtime override, and verifies it before either candidate lane starts;
restore and readback re-check the permanent slice and both child memberships
before claiming a successful pair.
`io_full_psi_windows` records one advisory PSI snapshot for each of the nine
resource phases. PSI never authorizes or denies a Gate and cannot terminate a
candidate; memory reserve, OOM counters, and exact identity remain the
fail-closed controls.
The Gate fails unless all of these are true for the entire candidate run:

- both units stay active with `NRestarts=0`;
- Spot has at least 1,000 symbols and USD-M has exactly the configured 100 symbols;
- every discovered symbol has a ready two-sided snapshot, exact WebSocket stream
  coverage is verified, and sequence gaps remain zero;
- neither session nor catalog membership changes, health never stops advancing
  for more than 120 seconds, and the persistent upload-failure count is unchanged;
- queue, disk, and upload warnings are false, while the persistent upload-failure
  count does not increase during normal segment rotations;
- CPU accounting and peak memory stay inside the systemd limits;
- after stop, the candidate's `--upload-only` drain leaves no partial,
  temporary, corrupt, compressed, success-marker, or cleanup-marker artifact;
- for each market, exactly two new adjacent replay-safe manifests from the
  isolated candidate run are downloaded from OSS with their data objects and
  reproduce the local interval and SHA-256; a reconnect-boundary segment is
  skipped, while two later clean segments may qualify. Each selected manifest
  contains real aggregate trades, complete checkpoint coverage, and either
  sequence-checked diffs or explicit static-symbol evidence derived from the
  verified subscription set.

A successful production gate writes:

```text
/data/monday/evidence/shadow-gates/<controller-release-sha256>/<runtime-contract-sha256>/runs/<run-id>/run.json
/data/monday/evidence/shadow-gates/<controller-release-sha256>/<runtime-contract-sha256>/runs/<run-id>/gate.json
/data/monday/evidence/shadow-gates/<controller-release-sha256>/<runtime-contract-sha256>/runs/<run-id>/PASSED.sha256
```

Every invocation gets a new append-only run directory; prior gate evidence is
never deleted or replaced. The marker hashes exactly that run's `gate.json` and
`run.json`.
Evidence binds the binary, the controller release digest, and the content hash
of the nine production/Shadow unit, slice, and environment files. It records the clean
source revision and full deployment-bundle SHA-256 separately, so a
controller-only fix cannot reuse a prior v6 receipt; it must name the new
controller digest in a fresh Gate. Unit or environment changes likewise require
a fresh Gate. A second production
gate for an identity that already has a passing run is refused, and cutover
requires exactly one immutable passing run. The formal operator has a 40-minute
outer timeout; the host Gate receives TERM at 35 minutes and has four minutes
for bounded stop and cleanup. A short override is available only for script
testing; it writes `test_only=true`, `production_eligible=false`, and never
creates `PASSED.sha256`, so it cannot authorize cutover.

### 3. Cut over or roll back

After the production Gate succeeds, consume its exact receipt with the same
controller pair:

```bash
set -euo pipefail
./deployment/aliyun/rust-lob-control-plane.sh cutover \
  --instance i-REPLACE \
  --from REPLACE_WITH_ACTIVE_CONTROLLER_SHA_OR_direct \
  --to REPLACE_WITH_CANDIDATE_CONTROLLER_SHA \
  --gate-receipt /data/monday/evidence/shadow-gates/REPLACE/gate.json \
  --gate-sha256 REPLACE_WITH_GATE_SHA
```

The host cutover revalidates the binary, release metadata, staged deployment
files, gate JSON, marker hash, duration, configured-catalog counts, and OSS round trips.
Only then does it disable and stop the current production units. After production
is stopped, it installs the target production unit/env files. Deleted legacy
Python instance units must be inactive and disabled before the transition; they
are included in the transition mask so they cannot become a second canonical
writer.

On a failed V2 cutover after candidate instances have been enabled, rollback
rebuilds the two previously enabled production instance links against the
verified previous controller before restarting them. Switching `active` and
running `enable` alone is insufficient: systemd can retain concrete instance
links to the candidate template. Only links owned by this transition's exact
previous/candidate controllers may be replaced. Rollback checks the loaded
fragment and effective production lifetime before start; unknown links or
regular files fail closed. Existing masked, disabled and static snapshot paths
retain their state-restoration behavior.

The Linux unit-file regression uses an already available local image with
systemctl, Bash, jq and coreutils. It runs without networking or image pulls;
all system paths are private container tmpfs mounts:

```bash
MONDAY_SYSTEMD_FIXTURE_IMAGE=kindest/node:v1.36.1 \
  ./deployment/aliyun/test-rust-lob-rollback-unit-bindings.sh
```

The drain is bootstrap-safe: it runs the digest-pinned target binary against
the previous production env. Any `.jsonl.part`, `.zst.tmp`, or `.part.corrupt`
enters the recovery path; `.part.corrupt` is deliberately refused and blocks
cutover for manual inspection. For recoverable inputs, the candidate takes the
per-spool writer lock and preserves root-owned, read-only,
hash-verified copies plus a source-metadata receipt under the cutover evidence
directory before changing any part. The receipt binds the candidate digest,
deployment source revision, and deployment-bundle digest already verified by
the host. It derives the exact catalog from archived
stream-coverage evidence; the previous production env supplies market, dataset,
and shard identity. A same-stem interrupted `.jsonl.zst.tmp` is disposable
derived output: it is included in the root-owned receipt and backup, then
removed after the backup is durable. The candidate drops to the collector owner
recorded on the spool lock before removing that temporary or changing and
finalizing any segment. It then
performs streaming `--recover-parts-only` and runs
`--upload-only` with bounded OSS readback. The direct cutover drain runs in a
named transient systemd unit with `CPUQuota=80%`, `MemoryHigh=384M`,
`MemoryMax=512M`, `OOMScoreAdjust=500`, and control-group cleanup; cancellation
or failure stops that exact unit before rollback. Recovery never performs live symbol
discovery and does not depend on the old production binary supporting either
command. Rollback resumes a partial drain with the deployment environment that
owns the interrupted spool; an unproven recovery keeps production masked instead
of restarting a writer that could bypass the recovery checks. A recovered
manifest deliberately preserves its fail-closed replay and
readiness evidence; successful OSS triplet upload is not a data-quality verdict,
so cutover readback reports the recovered manifest's gaps and readiness as-is.

Normal production restart does not perform this recovery inline. Its privileged
pre-start step only locks and atomically moves the affected market spool to a
root-owned recovery queue, recreates an empty canonical spool, and lets live
acquisition start. A separate timer drains one market at a time. The original
job receipt pins its payload, controller, runtime contract and private release
environment; ordinary drain requires all of them to match the active immutable
controller. A controller mismatch produces `.stale` evidence and remains a
collector-health breach. Publishing a controller cannot silently retarget a job.
The previous
`upload-status.json` is copied into the replacement spool without advancing its
timestamp, so the existing health policy revalidates the last delivery readback
while the new hourly segment is still open. Failed or interrupted jobs stay
`.failed` or `.running` for manual inspection and are never retried in a restart
loop. Queue age and failure state are separate collector-health breaches; a
healthy live collector does not claim that a queued historical segment has been
delivered. The two production instances are each bounded at `CPUQuota=80%` and
`MemoryMax=2560M`; the globally serialized recovery worker is bounded at
`CPUQuota=25%` and `MemoryMax=768M`, keeping configured collector work below the
2-vCPU/8-GiB host boundary without increasing the ECS size. A persistent
pre-start failure is bounded to 120 seconds per start and capped at five
attempts per two hours instead of restarting forever.

An explicitly reviewed historical Spot or USD-M failure may instead be retained
without recovery. The active controller accepts one original `.failed` or
`.stale` job whose full payload digest differs from production, with no
resume/adopted attempt. A stale result must be a v2 identity rejection bound to
its actual immutable executing controller, bundle and source:

```bash
/opt/monday/bin/monday-rust-lob-recovery-queue retain "$market" \
  --job-id "$job_id" --job-sha256 "$original_job_sha256" \
  --result-sha256 "$original_terminal_result_sha256" \
  --controller "$active_controller_sha256" --request-id "$request_id" \
  --reason-code retain-unrecovered-historical-evidence
/opt/monday/bin/monday-rust-lob-recovery-queue check-retained "$market"
```

Retention leaves the `.failed` or `.stale` directory, original metadata, data and failure
counters intact. It records an append-only request, complete content-hashed
inventory and `retained_unrecovered` receipt beneath the job's evidence directory,
then commits the root-owned `retained/<market>/<job>.json` pointer. It never executes
an uploader or claims recovery, delivery or replay eligibility; a committed
retained job cannot be resumed. Exact request repetition reuses the receipt;
conflicting or incomplete evidence cannot acknowledge the failure.
Missing pointers and unfinished retention declarations also prohibit resume.
Metadata publishes through a protected, exact-content pending file and a
same-directory no-clobber rename. Repeating the same request can finish an
interrupted publication; unknown pending files or hard-link aliases are
preserved and refused, never cleaned up by the health reader.

The explicit inventory is bounded to 16 GiB, 4,096 entries and 900 seconds per job
(including original backups); metadata files are at most 4 MiB. Global drain
and existing spool locks exclude writers. Full hashing releases the market
queue lock, then a nonblocking short commit rechecks identity and fingerprints.
No original file is moved, truncated, chmodded or deleted.

Health keeps the physical `failed_count` and `stale_count` and separately reports
`retained_failed_count`, `retained_stale_count`, `undisposed_failed_count`,
`undisposed_stale_count`, `invalid_retention_count`,
retained bytes and historical job identities. Valid retention becomes a visible
historical-data warning; new failures or invalid/missing evidence still breach.
Monitor stdout keeps each job's state and receipt digest within the Cloud
Assistant output budget. `check-retained` and the immutable custody records
retain the full job/result/request/inventory digests for independent audits.
Its pure reader rehashes small metadata and checks complete membership plus
device, inode, links, bytes, owner, mode and nanosecond mtime/ctime. Payload SHA
was verified at commit: this periodic metadata guard relies on the existing
single-writer/root trust model and is not a fresh full-payload audit. It does
not change disk accounting, manifests or data/replay gates. Retention validates
each market independently and leaves undisposed stale jobs as hard breaches.
Publish and apply this policy as an immutable controller transition;
never edit the installed health or queue script in place.

After an authorized controller repair has completed release, Gate, cutover and
independent transition readback, an operator may explicitly adopt one detached
job through the active controller's existing recovery entrypoint:

```bash
/opt/monday/bin/monday-rust-lob-recovery-queue resume spot \
  --job-id "$job_id" \
  --job-sha256 "$original_job_receipt_sha256" \
  --from-controller "$original_controller_sha256" \
  --controller "$active_controller_sha256" \
  --transition-receipt "/data/monday/evidence/cutovers/$active_controller_sha256/transition.json" \
  --transition-sha256 "$transition_receipt_sha256" \
  --request-id incident-738-repair-1
```

This operation verifies both immutable controller releases, the original job and
environment hashes, and the committed target transition's authoritative Gate
chain. Payload, runtime-contract and environment hashes must remain identical;
this contract cannot migrate data to a different binary, dataset or runtime
configuration. It accepts only the explicitly named `.ready`, `.running`,
`.failed` or `.stale` job, under the market queue, global drain and spool locks.
It creates a canonical request and adoption receipt under
`/data/monday/evidence/recoveries/lob-queue/<job>/attempts/<request-sha>/`, preserves
snapshots and hashes of previous metadata, commits the resume pointer, and
requeues the original spool without rewriting `job.json`, `recovery.env`, any
original backup, or any previous result. Actual recovery remains in
`binance-lob-archiver-recovery@spot.service`, with its existing resource limits;
the resume command only prepares and starts that service.

Each attempt has its own durable `started.json`, `recovery-input` and immutable
`result.json`. Incomplete parts are recovered using the existing Rust payload;
already sealed files proceed to upload. When only metadata remains after an
interrupted upload, the controller verifies the existing upload status and
independently reads and hashes the OSS data, manifest and `_SUCCESS` without
re-running recovery or inventing a new upload timestamp. For an adopted job,
the upload cutoff is the original receipt's `queued_at`; an upload predating
that queue receipt still fails. Historical capture timestamps remain historical,
and recovery does not change any manifest's sequence-gap or readiness verdict.

Replaying the exact request is idempotent, including a crash between adoption
commit and requeue, or between result commit and archival rename. Success moves
the spool to that attempt's `spool.done`; the result distinguishes the original
controller identity from the controller that executed the attempt. A committed
failure is never overwritten or automatically retried. After its cause is
corrected, a new explicit request ID records a separate attempt and preserves
the previous evidence. A successful attempt must finish its own archival
transaction before another request can be considered. Verify each original job
hash, adoption, passed attempt result, archived spool and independent OSS
readback; queue counts alone are not delivery evidence.

A new host is accepted
only when the canonical spool contains no segment artifact. The script then
atomically changes the production symlink and starts both services without
enabling them. It verifies fresh configured-catalog health, no warnings, zero restarts,
and each process's `/proc/<pid>/exe` resolving to the requested release; only a
verified candidate is enabled for reboot.

Any failure after production stops triggers a fail-closed Rust-to-Rust restore of
the previous digest-addressed binary state. Before production stops, its deployment
assets are copied into the unique cutover evidence directory and covered by a
SHA-256 manifest; mutable `/etc` files are never written back into an old
digest-addressed release. On a normal `active=2 enabled=2` upgrade, rollback
verifies that snapshot before use, removes candidate health, starts the old units
while disabled, requires health written after that restart, and verifies full
catalog, zero restarts, and the old `/proc/<pid>/exe` targets before enabling.
On a contained `active=0 enabled=2` host, rollback restores the old digest,
deployment snapshot, and allowlisted USD-M memory drop-in bytes but leaves the
runtime disabled and masked. If a safe restore cannot be proved, both production
units remain disabled and masked. Cutover evidence is written under
`/data/monday/evidence/cutovers/`.

Rollback uses the same pair cutover operation with an explicitly named previous
controller and its own immutable Gate receipt. There is no alternate dispatcher
or manual symlink shortcut.

### 4. Restore the exact active pair after an interrupted transition

Use `restore` with the exact active controller digest when a host may have
stopped during bootstrap or cutover. Restore is anchored only in the immutable
`ControllerRelease C(P,R)` selected by the active link: it never discovers a
candidate, guesses a previous release, or scans unrelated Gate directories.
This distinction matters after a power loss: if the active link was committed
before a transition receipt was written, active `C` alone is sufficient for
recovery and no Gate receipt is required. If the deterministic receipt exists at
`/data/monday/evidence/cutovers/<controller>/transition.json`, restore validates
only the Gate path and digest named there; a production receipt must also carry
the eligible `PASSED.sha256` marker. A missing receipt is therefore not an
implicit Gate/PASSED failure, while a present but mismatched receipt is a hard
failure.

Invoke it with the exact active controller digest:

```bash
set -euo pipefail
./deployment/aliyun/rust-lob-control-plane.sh restore \
  --instance i-REPLACE \
  --controller REPLACE_WITH_ACTIVE_CONTROLLER_SHA
```

Before any unit or projection mutation, the host restore verifies the active
controller manifest and payload digest, the active production runtime contract,
all nine runtime assets (including the aggregate production slice), both controller
helper projections, and the canonical
production environment/spool paths. Every installed projection must either be
an exact active-C symlink or contain byte-for-byte active-C content; a missing
projection may be repaired from active `C`, but foreign, indirect, or drifted
content is refused. The production unit's recovery `ExecStartPre`, sandbox and
resource policy, and the exact active health-policy file are part of this
verification. The stable production link must resolve to the active payload (or
be absent/identical and safely repairable); it is never overwritten with an
unrelated target.

Restore then snapshots writer state and stops, disables, and runtime-masks the
complete allowlist of legacy, shadow, upload, and V2 production writers under
the control-plane lock. It daemon-reloads, repairs only exact active-C
projections, starts and enables both V2 production lanes, and waits for fresh
per-lane health from a new session bound to each sample. Success requires the active health policy,
zero sequence gaps, expected non-zero catalog/readiness, canonical spool,
stable `MainPID`/executable digest, zero `NRestarts`, and a final paired
Spot/USD-M re-read. The immutable restore receipt records the controller,
payload/runtime/policy digests, process and health evidence, production runtime
projection hashes, and proof that every legacy writer remains contained.

Any preflight, start, health, identity, policy, or paired re-read failure is
fail-closed: the restore stops, disables, and runtime-masks **all** allowlisted
writers and writes no success receipt. Restore never resumes a legacy writer;
only the exact V2 production pair may be enabled after the complete verification.

### Upload cleanup and failure rules

After all three OSS objects upload successfully, the Rust collector atomically
writes an uploaded-cleanup marker. Restart recovery consumes that marker first,
derives the only permitted data/manifest/success names from the marker's segment
name, validates all three before deleting any file, removes them idempotently,
fsyncs the directory, and removes the marker last. Cleanup temp files use
exclusive creation and refuse symlinks or other non-regular stale paths. An
interrupted or invalid cleanup marker makes
`--upload-only` fail closed. Normal collection and upload-only drain also share
an exclusive per-spool process lock, so they cannot mutate one market spool
concurrently even if an operator bypasses the systemd transition mask. Recursive
spool scans reject root, directory, and file symlinks rather than crossing into
another market or filesystem.

Do not manually delete a spool, repoint a release symlink, start a second
canonical writer, or bypass `PASSED.sha256`. Do not open general SSH for a
release. When a Cloud Assistant deadline expires, the local wrapper requests
cancellation and waits for a terminal invocation state; host-side `flock`
prevents a retry from racing an earlier operation.

Full-catalog symbol discovery has a 15-second HTTP request timeout, so a stalled
Binance `exchangeInfo` response fails startup instead of leaving an active but
idle service until the systemd runtime limit.

### Independent read-only collector monitor release

`collector-monitor-release.sh INSTANCE UNIT_PREIMAGE CONTROLLER_SHA` publishes
only the health program, read-only custody entrypoint, and monitor unit. It
requires a clean exact source with the three authenticated CI summaries, builds
a hash-addressed manifest/package, and installs under
`/opt/monday/monitor/releases/<monitor-sha>/`. The existing active collector
controller, binary, producer PID and invocation identities must stay unchanged.
No collector Shadow Gate or producer stop belongs to this operation.

The monitor program accepts `--monitor-release` only from that verified immutable
path. Its custody entrypoint uses the active controller's byte-verified pure
validator functions with a 300-second monitoring budget. It cannot invoke
isolate, drain, resume or retain; their code and writer authority remain owned
by the collector controller. Original retention hashes, fingerprints, membership
and unrecovered/replay semantics are still checked.

The existing atomic health-unit installer owns monitor stop/reload and automatic
failure rollback. Its receipt preserves the exact previous unit. Independently
read the new program/manifest hashes, effective unit timeout, timer, unchanged
producer identities and actual report before calling the update complete.
Global health can remain false for separately scoped problems; do not hide them.

The release command returns its Cloud Assistant InvokeId. Use
`collector-monitor-release.sh status INVOKE_ID` to query the same operation;
pending is not a failed attempt and must not cause a second install. The GitHub
OIDC monitor uses a new immutable fixed command addressed to the monitor
release; replace the role's exact command ARN and repository CommandId together,
retaining the same host/actions/trust scope. Record the previous policy version,
command and variable for rollback.
