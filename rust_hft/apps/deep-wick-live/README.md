# `hft-deep-wick-live` (`monday-deep-wick-live`)

Native Rust fail-closed Bybit V5 linear perpetual runtime (`monday.deep_wick_live.v1`).

## Behavior

- Consumes Bybit V5 linear public WebSocket tickers and confirmed 1m klines for `BTCUSDT` plus 36 altcoins (`CANONICAL_UNIVERSE_36`).
- Evaluates two-stage passive flash-wick entries (`-105 bp` arm trigger, `-180 bp` `PostOnly` Buy limit) gated by a cross-market waterfall circuit breaker (`btc_r15m`, `btc_r60m`, cross-sectional breadth, 15m wick count).
- Enforces signed HMAC-SHA256 `LiveSmallEnvelope` caps on every order path (`max_nav_usd`, `max_order_usd`, `max_concurrent`, `daily_new_entry_halt_usd`, `max_slippage_bps`, expiry wind-down).
- Reconciles live positions every 2 seconds, attaches `reduceOnly` `PostOnly` take-profit orders (`+180 bp`), executes chunked `reduceOnly` IOC exits on `-800 bp` stop loss or 60-minute TTL, and retries only explicit Bybit `retCode=10002` timestamp errors with a fresh signature.

## CLI

```bash
monday-deep-wick-live verify-spec --profile deep_wick_180_3x_lev
monday-deep-wick-live preflight --profile deep_wick_180_3x_lev --envelope /etc/monday-deep-wick-live-small/envelope.json --state-dir /var/lib/monday-deep-wick-live-small/deep_wick_180_3x_lev
monday-deep-wick-live run --mode live_small --profile deep_wick_180_3x_lev --state-dir /var/lib/monday-deep-wick-live-small/deep_wick_180_3x_lev --envelope /etc/monday-deep-wick-live-small/envelope.json --confirm-live-small
monday-deep-wick-live flatten --profile deep_wick_180_3x_lev --envelope /etc/monday-deep-wick-live-small/envelope.json --state-dir /var/lib/monday-deep-wick-live-small/deep_wick_180_3x_lev --confirm-live-small
```

## Validation

```bash
cargo test --manifest-path rust_hft/Cargo.toml -p hft-deep-wick-live --locked
cargo clippy --manifest-path rust_hft/Cargo.toml -p hft-deep-wick-live --all-targets --locked --no-deps -- -D warnings
bash deployment/aliyun/test-deep-wick-hostctl.sh
```
