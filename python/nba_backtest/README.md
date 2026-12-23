# Polymarket NBA Shadow Settlement And Backtest Engine (`nba_backtest`)

Pure-stdlib ADR-0006 Python package for read-only NBA Shadow ledger settlement,
deterministic RFC-8785 JCS hash-chain verification, and strict-PIT historical
trade-only backtesting (`SHADOW_ONLY_ZERO_REAL_MONEY`).

## Modes

1. **Authoritative Shadow Replay & Settlement (`settle`)**
   - Verifies `snapshots.jsonl` RFC-8785 JCS SHA-256 hash chain from
     `polymarket-nba-cross-market` fail-closed.
   - Resolves official NBA game winners via ESPN Scoreboard + Polymarket Gamma
     cross-check (or an offline verified outcomes JSON), failing closed on venue
     disagreement or unsettled games.
   - Computes exact share-level PnL net of Polymarket V2 fees (`realized_pnl_usd`),
     ROI, max drawdown, maker/taker breakdown, and pre-game Brier / Log-Loss.
2. **Historical Trade-Only Exploratory Backtest (`fetch-history` + `backtest-history`)**
   - Fetches real finalized NBA games across ESPN Scoreboard/Summary, Kalshi
     `KXNBAGAME` candlesticks, and Polymarket Gamma + Data API v2 1-minute
     `prices-history` with strict PIT cutoffs (`timestamp <= tipoff_utc_s - 180`).
   - Explicitly stamped `TRADE_ONLY_NO_HISTORICAL_L2_DEPTH`: evaluates pure
     forecasting accuracy (Brier / Log-Loss) and conservative Taker-only stress
     tiers (`50/100/150 bps` slippage + V2 fees) against an unguided raw-Kalshi
     control arm. Never fabricates L2 depth or Maker queue fills.

## Usage

```bash
# 1. Settle a recorded Shadow scanner state directory
python3 -m python.nba_backtest.cli settle --state-dir /path/to/nba-state --fetch-live-outcomes --output-json /tmp/nba-settled.json

# 2. Fetch real historical finalized NBA games (strict PIT pre-tipoff)
python3 -m python.nba_backtest.cli fetch-history --start-date 2026-12-13 --end-date 2026-12-22 --out /tmp/nba-history.jsonl

# 3. Run chronological trade-only backtest with slippage stress & control arm
python3 -m python.nba_backtest.cli backtest-history --dataset /tmp/nba-history.jsonl --slippage-bps 50,100,150 --output-json /tmp/nba-bt.json
```
