# Aliyun Tokyo `xs_multi_alpha` LiveSmall Operator Runbook

This runbook activates the standalone ADR-0006 `python/xs_multi_alpha` runtime in gated `LiveSmall` mode on Alibaba Cloud Tokyo (`bybit-100usd-paper-tokyo`). GCP runs zero-money `Shadow` and `MondayV3` read-only observation only; private exchange keys never touch GCP or Git.

## Prerequisites

1. Verify at least one closed cross-day UTC cycle (`00:05 UTC` rebalance + 8h funding settlements) on GCP Shadow (`monday-control-plane-gcp`).
2. Create an isolated Bybit Unified Trading Account (UTA) sub-account:
   - Set **One-Way Mode** (`positionIdx=0`); Hedge Mode fails closed.
   - Hold zero manual positions and zero open orders.
   - Fund **`$2,000`–`$5,000` USDT** for full 40-coin `main_b_allweather_4f` (`$2,000` is the clean Canon-40 minimum for `BTCUSDT` lot size), **`$70`–`$2,000` USDT** for 1x 10-coin `main_b_micro_10c` (`0.94x` gross, `-6%/-15%` risk), or **`$50`–`$2,000` USDT** for 3x 10-coin `main_b_micro_10c_3x` (`2.82x` gross, `20%` coin stop / `-12%` halve / `-25%` kill-switch).
3. Create a least-privilege Bybit V5 API key on that sub-account:
   - Grant Contract/UTA read + trade only; disable withdrawals.
   - Restrict IP whitelist to the Alibaba Cloud Tokyo execution host IP.

## Step 1 — Sign the `LiveSmallEnvelope` Offline (Operator Mac)

Keep the HMAC signing key (`>= 32` random hex chars, mode `0600`) strictly offline on the workstation.

```bash
# Generate once if absent (mode 0600)
umask 077 && openssl rand -hex 32 > ~/.monday-secrets/xs-envelope.key

# Sign a 14-day bounded envelope bound to the exact Bybit sub-account UID
# (Use `--profile main_b_micro_10c --max-nav-usd 150 --max-order-usd 18` for $70-$150 micro live)
python3 -m python.xs_multi_alpha.envelope sign \
  --profile main_b_allweather_4f \
  --account-id "<BYBIT_SUBACCOUNT_UID>" \
  --max-nav-usd 2500 \
  --max-order-usd 250 \
  --ttl-days 14 \
  --hmac-key-file ~/.monday-secrets/xs-envelope.key \
  --output /tmp/xs_livesmall_envelope.json

# Verify locally before copying
python3 -m python.xs_multi_alpha.envelope verify \
  --envelope /tmp/xs_livesmall_envelope.json \
  --nav-usd 2000 \
  --expected-account-id "<BYBIT_SUBACCOUNT_UID>" \
  --hmac-key-file ~/.monday-secrets/xs-envelope.key
```

## Step 2 — Package and Stage on Alibaba Cloud Tokyo (Timers Stay Disabled)

```bash
# On operator workstation from clean merged main
GIT_SHA=$(git rev-parse HEAD)
git archive --format=tar.gz --output="/tmp/xs_multi_alpha_${GIT_SHA:0:9}.tar.gz" "$GIT_SHA" -- python/__init__.py python/xs_multi_alpha
TAR_SHA=$(shasum -a 256 "/tmp/xs_multi_alpha_${GIT_SHA:0:9}.tar.gz" | awk '{print $1}')

# On Aliyun Tokyo host (does NOT start or enable timers; leaves existing Tokyo Paper untouched)
# Pass `--profile main_b_micro_10c` for $70-$2,000 micro live (default: main_b_allweather_4f)
sudo deployment/aliyun/xs-multi-alpha-hostctl.sh stage \
  --profile main_b_allweather_4f \
  "/tmp/xs_multi_alpha_${GIT_SHA:0:9}.tar.gz" "$TAR_SHA" "$GIT_SHA"
```

## Step 3 — Place Secrets and Run Read-Only Preflight

Install `/etc/monday-xs-live-small/secrets.env` (`root:root`, mode `0400` — systemd loads `EnvironmentFile=` as root before dropping to `mondayxs`) with three unquoted lines (`BYBIT_API_KEY`, `BYBIT_API_SECRET`, `MONDAY_ENVELOPE_HMAC_KEY`), and `/etc/monday-xs-live-small/envelope.json` (`root:mondayxs`, mode `0440`).

```bash
# Strictly read-only: checks permissions, HMAC signature, spec_sha256, account UID,
# One-Way Mode on BTCUSDT, equity in [$2000, max_nav_usd], 0 open positions, 0 open orders.
sudo deployment/aliyun/xs-multi-alpha-hostctl.sh preflight
```

## Step 4 — Activate or Emergency Pause

```bash
# Activate (re-runs fail-closed preflight before enabling timers)
sudo deployment/aliyun/xs-multi-alpha-hostctl.sh activate --confirm-activate

# Emergency pause / rollback (stops and disables both timers immediately)
sudo deployment/aliyun/xs-multi-alpha-hostctl.sh pause
```

## Read-Only `MondayV3` Export

`sudo deployment/aliyun/xs-multi-alpha-hostctl.sh readonly-export` emits release metadata, `state.json`, `ledger.jsonl` (latest 250 records), and SHA-256 digests without reading `/etc/monday-xs-live-small/`. Wire it into the Aliyun forced-command SSH reader so GCP `MondayV3` projects `LiveSmall` telemetry read-only alongside GCP `Shadow`.
