# Multi-League Basketball Prediction, Shadow Settlement & Backtest Engine (`nba_backtest`)

Pure-stdlib ADR-0006 Python package owning multi-league basketball (`NBA`,
`NCAAM`, `NCAAW`) pre-game schedule prediction, RFC-8785 JCS hash-chained
snapshot settlement, local NCAA research exports, and strict-PIT NBA
historical backtesting (`SHADOW_ONLY_ZERO_REAL_MONEY`).
`rust_hft/tools/collector/src/nba_cross_market` remains the NBA-scoped live
Polymarket CLOB scanner.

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

3. **Live In-Play Dead-Ball Backtest (`fetch-inplay` + `backtest-inplay`)**
   - Extracts stopped-clock NBA checkpoints (`halftime`, `quarter_break`, `timeout`)
     from ESPN Play-by-Play UTC `wallclock` timestamps and aligns Polymarket 1-minute
     `prices-history` and Kalshi 1-minute candlesticks strictly inside the dead-ball
     window (`checkpoint_wallclock_s + 60 <= ts <= next_play_wallclock_s - 60`).
   - Evaluates Stern (1994) + Gabel & Redner (2012) win probability, live Kalshi + L2
     shrinkage, scoring-run/halftime overreaction fade, and an unguided raw-Kalshi
     control arm on chronological game-disjoint splits (`INPLAY_1M_BARS_NO_L2_DEPTH`).

## Usage

```bash
# 1. Settle a recorded Shadow scanner state directory
python3 -m python.nba_backtest.cli settle --state-dir /path/to/nba-state --fetch-live-outcomes --output-json /tmp/nba-settled.json

# 2. Fetch real historical finalized NBA games (strict PIT pre-tipoff)
python3 -m python.nba_backtest.cli fetch-history --start-date 2026-12-13 --end-date 2026-12-22 --out /tmp/nba-history.jsonl

# 3. Run chronological trade-only pre-game backtest with slippage stress & control arm
python3 -m python.nba_backtest.cli backtest-history --dataset /tmp/nba-history.jsonl --slippage-bps 50,100,150 --output-json /tmp/nba-bt.json

# 4. Fetch & backtest live in-play NBA dead-ball checkpoints (halftime/quarter-break/timeout)
python3 -m python.nba_backtest.cli fetch-inplay --start-date 2026-12-10 --end-date 2026-12-22 --out /tmp/nba-inplay.jsonl
python3 -m python.nba_backtest.cli backtest-inplay --dataset /tmp/nba-inplay.jsonl --slippage-bps 0,50,100,150 --output-json /tmp/nba-inplay-bt.json

# 5. Multi-month Kalshi 1m top-of-book falsification study (200-400+ NBA games)
python3 -m python.nba_backtest.cli fetch-inplay-kalshi --start-date 2026-11-01 --end-date 2026-12-22 --out /tmp/nba-kalshi-study.jsonl
python3 -m python.nba_backtest.cli backtest-inplay-kalshi --dataset /tmp/nba-kalshi-study.jsonl --sigma-full-pts 14.0 --output-json /tmp/nba-kalshi-report.json

# 6. Outer-loop study: pre-game T-6h..T-15m shock drift/reversion & halftime non-score features
python3 -m python.nba_backtest.cli fetch-alpha-study --start-date 2026-11-01 --end-date 2026-12-22 --out /tmp/nba-alpha-study.jsonl
python3 -m python.nba_backtest.cli backtest-alpha-study --dataset /tmp/nba-alpha-study.jsonl --output-json /tmp/nba-alpha-report.json

# 7. Independent NBA prediction model (PIT MOV Elo + rest/B2B) & trailing dip-buying study
python3 -m python.nba_backtest.cli fetch-prediction-dip --season-start-date 2026-10-18 --eval-start-date 2026-11-01 --end-date 2026-12-22 --out /tmp/nba-pred-dip.jsonl
python3 -m python.nba_backtest.cli backtest-prediction-dip --dataset /tmp/nba-pred-dip.jsonl --output-json /tmp/nba-pred-dip-report.json

# 8. Strict-PIT Player Rolling Impact + Official NBA 30m Injury Report PDF Brier Challenge
python3 -m python.nba_backtest.cli fetch-player-injury --season-start-date 2026-10-18 --eval-start-date 2026-11-01 --end-date 2026-12-22 --out /tmp/nba-player-injury.jsonl
python3 -m python.nba_backtest.cli backtest-player-injury --dataset /tmp/nba-player-injury.jsonl --output-json /tmp/nba-player-injury-report.json

# 9. Strict-PIT Q3->Q4 dead-ball Ontology causal subgraph study & L2 artifact export
python3 -m python.nba_backtest.cli fetch-q4-ontology --season-start-date 2026-10-18 --eval-start-date 2026-11-01 --end-date 2026-12-22 --out /tmp/nba-q4-ont.jsonl
python3 -m python.nba_backtest.cli backtest-q4-ontology --dataset /tmp/nba-q4-ont.jsonl --artifact-out /tmp/nba-q4-model.json --output-json /tmp/nba-q4-report.json

# 10. Cross-Season (2025-26 Prior -> 2026-27 OOS) Boxscore-Prior Ridge RAPM + Official Injury PDF Study
python3 -m python.nba_backtest.cli fetch-cross-season-rapm --out /tmp/nba-cross-season-rapm.jsonl
python3 -m python.nba_backtest.cli backtest-cross-season-rapm --dataset /tmp/nba-cross-season-rapm.jsonl --output-json /tmp/nba-cross-season-rapm-report.json

# 11. NCAA Division I Men's (`NCAAM`) & Women's (`NCAAW`) Pre-Game Prediction & Outcome Backfill
python3 -m python.nba_backtest.cli predict-ncaa --league NCAAM --date 2026-12-28 --state-dir /tmp/ncaam-state --print-table
python3 -m python.nba_backtest.cli predict-ncaa --league NCAAW --date 2026-12-28 --state-dir /tmp/ncaaw-state --print-table
python3 -m python.nba_backtest.cli settle --state-dir /tmp/ncaam-state --fetch-live-outcomes --output-json /tmp/ncaam-settled.json
python3 -m python.nba_backtest.cli backfill-ncaa --state-dir /tmp/ncaaw-state --fetch-live-outcomes --output-json /tmp/ncaaw-backfill.json
python3 -m python.nba_backtest.cli backtest-ncaa --league NCAAM --season-start-date 2026-11-02 --eval-start-date 2026-12-01 --end-date 2026-12-25 --output-json /tmp/ncaam-bt.json
python3 -m python.nba_backtest.cli backtest-ncaa --league NCAAW --season-start-date 2026-11-02 --eval-start-date 2026-12-01 --end-date 2026-12-25 --output-json /tmp/ncaaw-bt.json
```

`predict-ncaa --monday-v3-out PATH` writes a local `monday.ncaa_research_etl_snapshot.v1` file.
Read per-game records from `research_tables` and counts from `row_counts`.
The file sets `ontology_write_blocked` to true and omits live stream batches.
Use separate paths for `--monday-v3-out`, `--output-json`, and the state directory’s `snapshots.jsonl`.

## Offline quote archive

Read historical NBA quotes from immutable UTC Parquet partitions. Use the source
frame hash to join a quote to `MarketRegime.evidenceDigest`. The archive covers
collector observations only. Foundry can apply a frame later or skip it.
Use the original index receipt to establish when a decision could see it.

Run on a research host with Python 3.12+ and DuckDB 2.0.1 in an isolated environment.
Obtain the tail hash from the verified shadow ledger or an applied NBA projection.
Use the same writer's append-only snapshots. The reader verifies the chain from
genesis and stops exactly at that hash. Keep sealed holdouts out of this workflow.

```bash
uv run --no-project --with duckdb==2.0.1 python -m python.nba_backtest.quote_archive seal \
  --snapshots "$SNAPSHOTS" --tail-sha256 "$TAIL_SHA256" --output "$ARCHIVE"
uv run --no-project --with duckdb==2.0.1 python -m python.nba_backtest.quote_archive at \
  --manifest "$MANIFEST" --as-of-ms "$CAPTURE_MS" --max-age-ms 60000
uv run --no-project --with duckdb==2.0.1 python -m unittest python.nba_backtest.tests.test_quote_archive
```

Keep the manifest path printed by `seal` and its independently recorded digest.
The writer compares each partition to its typed rows and commits the manifest last.
When publishing to the private `nba_prediction_lake/quote_archive/v1/` prefix,
copy each `YYYY-MM-DD/<sha256>.parquet` first with a create-only precondition.
Verify every object digest before copying `<sha256>.json` with the same precondition.
Readers use only the selected manifest. Never glob successive snapshots together.
A later manifest can share immutable days with earlier manifests.

`at` selects the last frame captured by the requested millisecond. It rejects
stale frames or times outside the archive. Empty and failed frames return no quotes.
Conflicting market keys remain in Parquet and appear in `excluded_markets`.
A missing or crossed book has no midpoint. Archive creation and queries leave the
collector, the execution ledger, Foundry history and trading gates unchanged.
