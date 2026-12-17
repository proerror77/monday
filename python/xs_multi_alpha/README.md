# `python/xs_multi_alpha` — Cross-Sectional Multi-Alpha Shadow & LiveSmall Runtime

Standalone Python stdlib runtime (ADR-0006) for Monday's 5-year validated daily mid-frequency
multi-alpha strategy on Bybit V5 linear perpetuals (`Canon-40`, zero external Python packages).

## Strategy profiles (`monday.xs_multi_alpha.v1`)

- `main_a_signalnet_3f`: 100% dollar-neutral 3-alpha rank-netted core (`50% DualCarry7d + 30% SpotLed_RetMinusOIU7 + 20% HighProx_30d`), `1.0x` gross cap (`0.5x` Long / `0.5x` Short), `10%` single-coin cap.
- `main_b_allweather_4f` (default): `85% main_a_signalnet_3f + 15% TSMOM_14_30_60d` all-weather hybrid.
- `solo_carry7d`: single-factor `DualCarry7d` benchmark.

## Safety and authority invariants

- **Shadow default**: `--mode shadow` runs by default without credentials or venue mutation.
- **Gated `live_small`**: requires `--mode live_small`, `--confirm-live-small`, a matching unexpired signed `LiveSmallEnvelope` JSON (verified against `spec_sha256` and `MONDAY_ENVELOPE_HMAC_KEY`), and `BYBIT_API_KEY` / `BYBIT_API_SECRET`.
- **Fail-closed risk controls**: rejects stale data (`> 900s`), degraded universe (`< 24/40`), gross leverage `> 1.0x`, single-coin weight `> 12%`, or spreads `> 25 bp`.
- **Intraday sentinel**: enforces `25%` single-coin reduce-only hard stop, `-5%` daily drawdown emergency halve, and `-10%` hard kill-switch that flattens and latches `paused = true` (never auto-resumes).
- **Strictly causal bars**: daily signals use only CLOSED UTC candles (`bar_open_ms + 86_400_000 <= now_utc_ms`).

## Commands

```bash
# Run full unit test suite (pure stdlib, zero pip dependencies)
python3 -m unittest discover -s python/xs_multi_alpha/tests -v

# Print frozen spec and SHA-256 digest
python3 -m python.xs_multi_alpha.runner verify-spec --profile main_b_allweather_4f

# Execute daily Shadow rebalance (safe, zero real orders)
python3 -m python.xs_multi_alpha.runner rebalance --state-dir /tmp/xs_shadow --nav-usd 5000

# Run intraday risk monitor and inspect Shadow status
python3 -m python.xs_multi_alpha.runner monitor --state-dir /tmp/xs_shadow
python3 -m python.xs_multi_alpha.runner status  --state-dir /tmp/xs_shadow

# Offline LiveSmallEnvelope signing, verification, and read-only sub-account preflight
python3 -m python.xs_multi_alpha.envelope sign --profile main_b_allweather_4f \
  --account-id "<BYBIT_UID>" --max-nav-usd 2500 --max-order-usd 250 --ttl-days 14 \
  --hmac-key-file ~/.monday-secrets/xs-envelope.key --output /tmp/xs_envelope.json
python3 -m python.xs_multi_alpha.envelope verify --envelope /tmp/xs_envelope.json --nav-usd 2000
python3 -m python.xs_multi_alpha.envelope preflight-account --envelope /tmp/xs_envelope.json
```

See [XS_MULTI_ALPHA_LIVESMALL_RUNBOOK.md](../../deployment/aliyun/XS_MULTI_ALPHA_LIVESMALL_RUNBOOK.md) for isolated Aliyun Tokyo `LiveSmall` staging, preflight, activation, and emergency pause.
