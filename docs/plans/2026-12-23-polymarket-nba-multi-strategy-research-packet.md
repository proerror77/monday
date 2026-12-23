# Polymarket NBA Multi-Strategy Consolidation And Research Packet

Status: Baseline Ontology V3 projection and Shadow ETL boundary are implemented
in `proerror77/monday-foundry-solution` (`main` `12467e4`, PRs `#123` and
`#132`). The pure-Rust pre-game scanner and `MondayV3 3.5.9` pusher is in flight
in `proerror77/monday` PR `#1600` (`feat/polymarket-nba-cross-market-rust`,
`0978e32c0`). All expansion tracks below (Track 0 through Track 4, including
live in-play NBA research) are proposed research and engineering contracts. Live
trading remains disabled (`SHADOW_ONLY_ZERO_REAL_MONEY`).

## Goal

Consolidate Monday's existing NBA Polymarket architecture into one authoritative
research roadmap. Align the Rust collector with `MondayV3` storage boundaries.
Define fail-closed research tracks for sharper pre-game anchors, event-driven
injury shocks, live in-play NBA trading, and combinatorial or NegRisk markets.

## Current Baseline Inventory

| Layer | Status | Source identity | Owns |
| --- | --- | --- | --- |
| `MondayV3 3.5.9` Ontology schema and native scanner (`ScanCrossVenuePredictionOpportunities`, `QueryPredictionParityOpportunities`) | Implemented | `monday-foundry-solution` `main` (`12467e4`, PR `#123`) | Cross-venue `Underlying`, `Instrument` (`parityPeerRefs`, `predictionSpec`), `Market`, PIT `MarketRegime`, `TimeSeries`, and non-executable `Opportunity` evaluation (`executable: false`) |
| Shadow ETL storage boundary (`shadow_etl_boundary.mjs`, `nba_cross_market_to_v3.mjs`) | Implemented | `monday-foundry-solution` `main` (`12467e4`, PR `#132`) | Blocks simulated Shadow accounts, balances, portfolios, mandates, receipts, and telemetry from entering Live `MondayV3` Ontology; writes them to append-only Research ETL snapshots |
| Pure-Rust pre-game NBA scanner and Shadow ledger (`polymarket-nba-cross-market`) | In-Flight | `monday` PR `#1600` (`0978e32c0`) | Polymarket V2 CLOB + Kalshi `KXNBAGAME` + ESPN Pickcenter/BPI/injuries ingestion, Logit-Offset L2 shrinkage, V2 parabolic fee model, pre-tipoff clock freeze, and SHA-256 hash-chained `snapshots.jsonl` |
| Live Polymarket tape acquisition (`polymarket-market-recorder`) | Implemented | `monday` `main` (`rust_hft/tools/collector`) | Continuous L2 order-book and trade recording for offline PIT replay |
| Canonical live runtime, risk, OMS, and Polymarket adapters | Implemented | `monday` `main` (`rust_hft/data-pipelines`, `rust_hft/execution-gateway`, `rust_hft/risk-control`, `rust_hft/apps/live`) | Sole authority for future real-money order submission behind signed `monday.runtime_bundle.v1` envelopes |

### Current Core Pre-Game Strategy (PR `#1600`)

The baseline strategy trades single-venue Polymarket NBA full-game winner
markets before tipoff (`PreGameSafe`) using external real-money anchors:

1. **Logit-Offset L2 shrinkage**: starts from Polymarket midpoint logit
   `logit(p_poly)` and shrinks weighted residuals from Kalshi (`w = 0.55`),
   devigged sportsbook moneyline (`w = 0.55`), injury-gated ESPN BPI
   (`w = 0.25`), and team Out-count difference (`0.07` penalty) with ridge
   `lambda = 1.0`. The Foundry native query also includes the complementary
   outcome residual via `parityPeerRefs`.
2. **Fail-closed safety gates**:
   - Mutes positive BPI residuals when the team has more confirmed `Out` players
     than the opponent; blocks decisions if injury feeds are unverified.
   - Cancels resting quotes and blocks new entries inside
     `tipoff_freeze_seconds = 180`, during `InPlayLive`, or under
     `UnknownClock`.
   - Requires explicit overtime settlement alignment between Polymarket and
     Kalshi and hashes full rule texts (`rules_sha256`).
   - Requires two-sided Polymarket book, 24h volume `>= $2,000`, and at least
     one valid real-money anchor (`kalshi_mid` or `sportsbook_prob`).
3. **Cost-matched Polymarket Protocol V2 tiers**:
   - Models V2 parabolic taker fee `0.05 * p * (1 - p)` (`1.25c/share` peak at
     `p = 0.50`).
   - **Tier 1 `TakerShockSnipe`**: walks actual ask L2 depth for level-weighted
     VWAP + V2 fee; requires net edge `>= 180 bps` confirmed by a live anchor.
   - **Tier 2 `MakerZeroFeeBid`**: exploits `0` maker fee; requires net maker
     edge `>= 160 bps` and midpoint alpha `>= 120 bps`.
   - Sizes with `0.25x` fractional Kelly (Foundry query default `0.15x`), capped
     at `$150` per game on `$5,000` reference capital.

## Architecture And Ownership Rules

- **Strict hot-path airgap**: `rust_hft/tools/collector` and
  `monday-foundry-solution` remain read-only/Shadow. They never submit live
  orders, sign wallet transactions, or bypass `rust_hft/risk-control`.
- **Single Ontology storage boundary**: Live `MondayV3` Ontology accepts only
  real cross-venue market observations (`ExecutionVenue`, `Underlying`,
  `SettlementUnit`, `Instrument`, `Market`, `MarketRegime`, `market-mid-price`
  `TimeSeries`), `PlaybookProgram` metadata, and non-executable `Opportunity` /
  `OpportunityLeg` records (`executable: false`). Simulated Shadow ledger
  objects stay strictly in Research ETL (`evidence/local/shadow-etl/`).
- **One active research lane at a time**: validate each track on recorded real
  tapes with chronological out-of-sample splits and zero-fit attribution before
  opening the next schema or execution layer.
- **No fabricated data**: missing books, missing clocks, missing play-by-play
  state, or unverified injury feeds must fail closed (`NoTrade` / cancel quotes)
  and never substitute default `0.50` prices or zero injuries.

## Consolidated Expansion Tracks

### Track 0: Immediate Consolidation (Align Rust Pusher To PR `#132` Storage Boundary)

**Prerequisite**: wait for `monday` PR `#1600` to merge under its owning writer
(`antigravity-ee48d584`). Do not edit the PR `#1600` worktree concurrently.

**Problem**: PR `#1600`'s `rust_hft/tools/collector/src/nba_cross_market/foundry_v3.rs`
currently builds 15 stream batches, including simulated `PortfolioSource`,
`MarginAccountSource`, `BalanceSource`, `TradingMandateSource`,
`ExecutionReceiptSource`, and `ExecutionTelemetrySource`, plus two simulated
TimeSeries (`portfolio-equity-usd`, `mandate-net-bps`). `monday-foundry-solution`
PR `#132` explicitly prohibits writing simulated Shadow ledger sources into Live
`MondayV3` Ontology.

**Required change (follow-up PR after `#1600`)**:

1. Partition `BuiltMondayV3Projection` into `ontology_batches` (9 real market,
   program, and non-executable opportunity sources) and `shadow_etl_batches`
   (6 simulated trading/account/telemetry sources).
2. Restrict `push_projection_to_foundry` to `ontology_batches` and real
   `market-mid-price` `TimeSeries` only; fail closed if any blocked Shadow
   source appears in `ontology_batches`.
3. Write `shadow_etl_batches` and simulated equity/mandate TimeSeries to
   content-addressed local Research ETL JSON snapshots under `--etl-dir`
   (schema `monday.shadow_etl_snapshot.v1`), matching `shadow_etl_boundary.mjs`.
4. Limit `RelateV3DomainRecords` calls to `Market`, `Opportunity`, and
   `Strategy` (`PlaybookProgram`) domains for live pushes.

### Track 1: Pre-Game Sharp Book Real-Time Anchor Upgrade

**Hypothesis (H1)**: replacing slow ESPN Pickcenter moneyline consensus with
low-latency devigged Sharp Book feeds (Pinnacle / Circa via authorized odds
feed) improves pre-game Brier score and increases post-fee `MakerZeroFeeBid`
realized edge without raising adverse selection.

**Design**:

- Add a pluggable `SharpSportsbookAnchor` adapter behind the collector data seam
  that preserves per-book timestamp (`book_updated_utc_ms`), two-way odds, and
  explicit devig method (`power` or `shin` alongside proportional normalization).
- Keep ESPN Pickcenter only as a labeled secondary diagnostic source, never as a
  silent fallback that masks Sharp Book staleness.
- Record `anchor_age_ms = decision_utc_ms - book_updated_utc_ms` in every
  snapshot and fail closed when `anchor_age_ms` exceeds the configured freshness
  limit.
- **Disproving check**: compare event-disjoint closing-line value (CLV) and
  Brier score of `fair_prob_l2(SharpBook + Kalshi)` vs baseline
  `fair_prob_l2(ESPN + Kalshi)` over at least 50 recorded real NBA games.

### Track 2: Event-Driven Injury And Lineup Shock Pipeline (`TakerShockSnipe`)

**Hypothesis (H2)**: 120-second polling cannot capture genuine breaking injury
dislocations before market makers pull quotes; an event-driven injury pipeline
with deterministic parsing and strict multi-source verification unlocks positive
post-V2-fee EV on Tier 1 `TakerShockSnipe`.

**Design**:

- Separate **fast event triggers** (authorized real-time feeds for beat
  reporters / aggregators such as Underdog NBA and official NBA hourly injury
  PDFs) from the slow pre-game polling loop.
- Use deterministic entity and status parsing (regex + canonical roster/player
  impact table mapping player tier -> expected spread/logit shift), never an LLM
  on the critical latency path.
- Classify status strictly: `OUT`, `DOUBTFUL`, `QUESTIONABLE`,
  `MINUTES_RESTRICTION`, `AVAILABLE`. Reject ambiguous text fail-closed.
- **Anti-whipsaw and fake-report gates**:
  - Require allowlisted source IDs and cryptographic or platform-verified author
    identity.
  - Require either (a) confirmation from a moving real-money anchor (Sharp Book
    or Kalshi jumping in the same direction within `<= 5s`) or (b) high-trust
    official/tier-1 reporter match with hard per-event notional cap.
  - Record exact `source_event_utc_ms`, `ingested_utc_ms`, and `book_utc_ms` so
    offline replay proves true PIT latency without look-ahead.
- **Disproving check**: measure markout at `+5s`, `+30s`, `+5m`, and final
  settlement net of Polymarket V2 taker fees (`0.05 * p * (1 - p)`) and actual
  walked ask depth on recorded real shock events.

### Track 3: Live In-Play NBA Research (State-Gated Mean Reversion & Play-By-Play Pricing)

**Why baseline blocks live play**: continuous in-play passive quoting on
Polymarket faces severe court-siding and broadcast-delay adverse selection.
Broadcast video lags court action by `5-30s`, while automated arena/official
feeds react in sub-second windows.

**Core architectural shift — split `InPlayLive` into explicit sub-regimes**:

| Clock / Game Sub-Regime | Court-Siding Risk | Permitted Shadow / Research Action |
| --- | --- | --- |
| `InPlayActiveBall` | Extreme (live possessions, 3pt shots, fast breaks) | **Hard cancel all passive makers.** Taker allowed only in offline research if verified sub-second sharp live anchor leads Polymarket by `> V2_fee + buffer`. |
| `InPlayDeadBallTimeout` | Low-to-moderate (clock stopped, TV/coach timeout) | Bounded zero-fee maker or mean-reversion probe; **must auto-cancel on play-resume signal or max TTL (`<= 45s`)**. |
| `QuarterBreak` | Low (`2-3 min` locked score between Q1/Q2 and Q3/Q4) | Re-anchor fair value against live Play-by-Play model + Sharp live book; evaluate overreaction fade. |
| `HalftimeIntermission` | Lowest (`~15 min` locked score, deep liquidity reset) | Primary in-play research target: full model re-anchoring (first-half shooting luck vs baseline strength, star foul trouble, pace, second-half sharp lines). |
| `InPlayLateClose` (`Q4 <= 3:00` or `OT`, `|margin| <= 8`) | Extreme jump variance per possession | Block passive maker quotes; study separately for combinatorial/late-game repricing only. |
| `UnknownLiveState` / stale play-by-play feed (`> 3s`) | Unbounded | Fail-closed cancel-all and `NoTrade`. |

**Live Win-Probability Model (Proposed Baseline)**:

1. **Pre-game sharp prior**: drift parameter `mu` derived from closing devigged
   Sharp Book / Kalshi pre-tipoff probability (not static preseason BPI).
2. **Continuous score diffusion with restoring force**:
   - Start from Stern (1994) Brownian motion win probability given current score
     margin `D(t)` and remaining game time `tau = T - t`.
   - Add Gabel & Redner (2012) mean-reverting restoring term for large leads
     (bench rotations, defensive intensity shifts, garbage-time dynamics).
3. **Play-by-Play discrete state adjustments**:
   - Current ball possession and shot clock.
   - Team foul / bonus state and key-player foul trouble (`>= 3` fouls in 1H,
     `>= 4` in Q3, `>= 5` in Q4).
   - Shooting-variance regression (e.g., unsustainable 3PT% streak in Q1/Q2
     relative to season/lineup prior).
   - Live Sharp Book anchor residual blended via L2 logit shrinkage (same
     mathematical family as pre-game, keeping parameters small and auditable).

**Testable Live In-Play Hypotheses**:

- **H3a (Halftime & Quarter-Break Overreaction Reversion)**: when an underdog or
  favorite builds a first-half margin driven by anomalous 3PT% or a short
  `10-0+` scoring run, Polymarket retail midpoints overreact relative to
  `(Play-by-Play + Pre-Game Prior + Live Sharp Book)`. Fading during
  `HalftimeIntermission` / `QuarterBreak` via zero-fee `MakerZeroFeeBid` (or
  strictly vetted `TakerShockSnipe`) yields positive post-cost EV and positive
  markout into Q3 start.
- **H3b (Timeout Dead-Ball Re-Anchoring)**: during `InPlayDeadBallTimeout`
  immediately following a sudden scoring run, stale retail quotes on Polymarket
  lag live sharp books for `2-15s`. Capturing these dislocations requires
  verified play-by-play state timestamps (`knownAt`) and automatic cancel-all
  before inbound play resumes.
- **H3c (Garbage-Time / Late-Game Compression)**: in high-margin Q4 states where
  win probability approaches `0.95-0.99`, Polymarket V2 taker fees shrink
  parabolically (`0.05 * 0.96 * 0.04 = 0.19c/share`), making tail convergence
  cheaper than `p = 0.50` trades; verify whether tail mispricings survive
  comeback tail risk and lockup duration.

**Mandatory Live Data Collection & Zero-Fit Verification (Before Any Live Shadow Engine)**:

1. Record synchronized real-time NBA tapes using existing
   `polymarket-market-recorder` alongside timestamped Play-by-Play (NBA live
   JSON / authorized sports feed) and live Sharp Book / Kalshi snapshots across
   at least 30 real NBA games.
2. Run offline zero-fit attribution first:
   - Measure actual Polymarket adverse selection (markout at `+1s`, `+5s`,
     `+30s`, `+120s`) segmented by `InPlayActiveBall` vs `InPlayDeadBallTimeout`
     vs `HalftimeIntermission`.
   - Verify whether dead-ball clock detection arrives early enough to cancel
     resting orders before the first post-timeout basket.
   - Confirm positive out-of-sample Brier skill and positive net return after
     actual L2 depth walk and V2 taker fees on chronologically held-out games.
3. Keep live in-play research isolated from the pre-game Shadow ledger until
   offline replay passes all calibration, markout, and cancel-latency gates.

### Track 4: Combinatorial And NegRisk NBA Markets

Empirical analysis of Polymarket NBA LOB snapshots (75M+ snapshots across 173
NBA games) shows pure single-market `Yes + No < 1` arbitrage is nearly extinct
(7 episodes, median 3.6s), whereas cross-market combinatorial mispricings
(full-game winner vs 1H / quarter / spread / total markets, and championship /
division NegRisk baskets) occur much more frequently (~290 episodes) but suffer
from shallow top-of-book depth (76%+ constrained to small retail sizing).

**Design constraints**:

- Model multi-contract relationships explicitly in `MondayV3` via
  `Underlying` -> multiple `Instrument` nodes with typed payoff constraints
  (winner, spread, half-time, NegRisk basket).
- Require exact L2 depth walking across every leg and explicit NegRisk
  placeholder / unmapped-outcome rejection (fail closed if outcome space is
  incomplete or convertible shares carry settlement-rule basis risk).
- Treat Track 4 as opportunistic small-notional capacity or maker-quote
  coherence monitoring, never as a high-capacity standalone arbitrage engine.

## Explicitly Rejected Patterns

Do not allocate engineering or capital budget to these patterns:

1. **On-chain whale copy-trading bots**: Polygon settlement and broadcast lag
   plus Polymarket V2 taker fees (`up to 1.25c/share`) and thin NBA depth turn
   followers into late exit liquidity.
2. **Manual X/Twitter injury clicking**: sub-second automated desks reprice
   lines before human reaction.
3. **Midpoint-only or unwalked top-of-book edge claims**: every executable claim
   must walk real L2 depth and include exact V2 fee and slippage accounting.
4. **Live trading from `hft-collector` or Foundry**: real-money execution is
   permanently forbidden outside `rust_hft/apps/live` + `rust_hft/risk-control`
   + signed `monday.runtime_bundle.v1` envelopes.

## Phased Delivery Plan

| Phase | Target repo & seam | Deliverable | Gate to close phase |
| --- | --- | --- | --- |
| **Phase 0** | `monday` (`rust_hft/tools/collector/src/nba_cross_market/foundry_v3.rs`) | After PR `#1600` merges, align Rust pusher with PR `#132` Shadow ETL boundary (`9` live Ontology batches + local Research ETL snapshot for `6` simulated sources) | Scoped `cargo test -p hft-collector --locked nba_cross_market`, zero forbidden Shadow sources in live batches, live Foundry readback |
| **Phase 1** | `monday` (`rust_hft/tools/collector`) + `monday-foundry-solution` | Add synchronized NBA tape recording (Polymarket L2 + Kalshi + Sharp Book + Play-by-Play clock/score events) with strict `eventAt` / `knownAt` timestamps | 30+ real games recorded with verified completeness, zero fabricated prices, zero look-ahead violations |
| **Phase 2** | `monday` (`rust_hft/tools/collector/src/nba_cross_market/`) | Upgrade pre-game anchor to real-time Sharp Book (Track 1) and add event-driven injury shock feed for `TakerShockSnipe` (Track 2) | Event-disjoint OOS CLV/Brier beats ESPN baseline; shock markouts positive net of V2 fees and walked depth |
| **Phase 3** | `monday-foundry-solution` (research / offline replay) -> `monday` (`rust_hft/tools/collector`) | Implement Live In-Play state-machine (`HalftimeIntermission`, `QuarterBreak`, `InPlayDeadBallTimeout`) + Stern/Gabel-Redner Play-by-Play model (Track 3) | Zero-fit attribution passes dead-ball cancel-latency gate and chronological OOS net EV > 0 on recorded tapes |
| **Phase 4** | `monday` (`rust_hft/strategy-framework`, `rust_hft/apps/live`) | Only after Shadow OOS proof: package reviewed strategy into signed `monday.runtime_bundle.v1` for canonical `hft-live` Paper -> Shadow -> gated `LiveSmall` | Reviewed runtime contract, canonical OMS/Risk reconciliation, and explicit operator promotion approval |

## Validation Commands

For this documentation contract:

```bash
git diff --check
.github/scripts/check-docs-hygiene.sh
```

For Track 0 Rust implementation once PR `#1600` merges into `main`:

```bash
cargo test --manifest-path rust_hft/Cargo.toml -p hft-collector --locked nba_cross_market
cargo clippy --manifest-path rust_hft/Cargo.toml -p hft-collector --all-targets --locked -- -D warnings
```
