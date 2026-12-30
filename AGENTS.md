# Monday Agent Instructions

## Authority

- Monday is one multi-venue system in a single unified Rust workspace (`rust_hft/Cargo.toml`): acquisition (`rust_hft/tools/collector`), foundry seam (`rust_hft/tools/foundry-seam` bridging to `proerror77/monday-foundry-solution`), prediction adapters (`rust_hft/data-pipelines`, `rust_hft/execution-gateway`), and runtime/risk/execution (`rust_hft/apps/live`, `rust_hft/risk-control`, `rust_hft/execution-gateway`). The legacy `rust_hft/prediction-markets` workspace, `rust_hft/alpha-harness` + `rust_hft/research-core/Cargo.toml`, bundled DuckDB (`libduckdb-sys`), `rust_hft/research-core/{platform,worker-contracts,worker-io}` (stateless release tools and PG/CH control-plane platform), `rust_hft/infra-services/core/metrics` (`prometheus`), and `rust_hft/apps/backtest` + `rust_hft/research-core/{cex-input,manifest}` + `rust_hft/data-pipelines/core` (`parquet`) are retired.
- Research emits typed candidates and signed envelopes only; it never imports execution adapters, broadcasts transactions, submits orders, changes risk limits, or resumes a paused runtime. Hot-path isolation (`hft-live` excludes `hft-foundry-seam`, ClickHouse, Redis, DuckDB, SQLx, and research crates; `hft-foundry-seam` stays leaf-only) is enforced mechanically by [test-rust-workspaces.sh](.github/scripts/test-rust-workspaces.sh), [check-structural-ratchets.sh](.github/scripts/check-structural-ratchets.sh), and `rust_hft/clippy.toml`.
- Live stays disabled until a reviewed runtime contract proves every gate; `LiveSmall` enforces envelope order-size and slippage limits on every order path.
- Research and `MondayV3` run outside the live hot path in `proerror77/monday-foundry-solution` (ADR-0005) and Python/Rust workflows ([ADR-0006](docs/architecture/ADR-0006-python-allowed.md)), crossing into Monday only via `hft-foundry-seam` (`monday-export-manifests`, `monday-executor`, `monday-bundle-sign`) and signed `monday.runtime_bundle.v1` envelopes.
- Production code may use Rust or Python ([ADR-0006](docs/architecture/ADR-0006-python-allowed.md)); venues share market-data, order, and risk seams.
- Standing authorization covers assigned tasks across turns/sessions (code, validation, PR/CI, merge, publication, bounded research, deployment/cutover, task cleanup, readback) within goal, budgets, and exclusions. Never re-ask at stage transitions; never bypass grants, revocations, holdout isolation, or trading gates.
- Follow nearest nested `AGENTS.md` (`CLAUDE.md` delegates here). Explicit user instructions take precedence; skills grant no extra authority.

## Working context

- Resolve routine choices from task/evidence; ask only on unresolved scope or authority. Preserve unrelated changes and resume from existing evidence after interruption.
- Architecture/ownership: [README.md](README.md), [ARCHITECTURE.md](rust_hft/ARCHITECTURE.md), [REPOSITORY_LAYOUT.md](docs/architecture/REPOSITORY_LAYOUT.md). Tracked work: [issue-tracker.md](docs/agents/issue-tracker.md), [triage-labels.md](docs/agents/triage-labels.md), [domain.md](docs/agents/domain.md), [cursor-codex-handoff.md](docs/agents/cursor-codex-handoff.md) (Monk routes packets; no agent chat bus).
- No backward-compatibility shims/fallbacks: delete obsolete paths; keep applied migrations and audit history read-only.

## Default delivery loop

- For discussion, preliminary screening or a ledger question, answer from the closest sufficient evidence. State limits without starting a full audit or delivery cycle.
- Repository changes follow `Code -> focused validation -> review -> PR/CI -> merge`. Continue assigned publication, research or production work through publication, run/cutover and readback as applicable. Honor explicit narrower stops.
- Review the actual diff. Require current-head checks, resolved blocking reviews, base compatibility, and repo merge rules before merge; bind published artifacts to verified source and read back identity ([publication.md](docs/agents/publication.md)).
- Collector/runtime transitions follow `release -> one Gate -> cutover -> Runtime -> Readback`. A failed Gate blocks only its cutover; re-run only after cause/input changes with a new hypothesis. Keep one controller, exact target/rollback identities, stop rules, pre-cutover identity re-read (drift pauses writes), and task-scoped cleanup armed before the first mutation.
- Classify behavior before selecting CI or a Gate: read-only monitoring/reports deploy and read back independently without a collector Shadow Gate or acquisition restart; writes, locks, upload, recovery, risk, signatures, revocations, holdout, and trading controls keep mandatory contracts. Separate Governance from transitions; verify terminal research results even when negative.

## Evidence and safety

- Keep dataset, candidate, evaluation, approval, policy, feedback, and deployment evidence content-addressed or append-only. Verify input hashes and PIT availability; keep signing keys and LLM credentials out of DuckDB and logs.
- Separate `Code`, `CI`, `merge`, `release`, `runtime`, and `readback` evidence with exact identities (uncommitted Code cites base SHA and working-tree/untracked diff). Keep changes independently testable/rollbackable; never mix Research, Governance, and Runtime.
- Never replace missing real data with fixtures, fabricate completeness, weaken fail-closed gates, or report preparation as terminal evidence. Read back requested identities/properties and terminal async outputs (not just submission).
- Rust builds follow [ci.yml](.github/workflows/ci.yml), [test-rust-workspaces.sh](.github/scripts/test-rust-workspaces.sh), and `monday-remote-build` (no retired ACK receipt redirection; explicit executor/profile for remote builds; verified Builds only for compute; no toolchains/targets on `ack-system`).
- CEX research storage uses `gs://monday-oi-research-2026` ([ADR-0009](docs/architecture/ADR-0009-gcs-cex-research-storage-boundary.md)); keep `oss://eigos-tokyo-pg-backup-6weg94e` for Postgres backups only and never recreate Aliyun OSS research buckets. Any ACK CEX compute defaults to CPU Spot `workload=backtest` and requires `ResearchAcceleratorV1::CudaGpu` for GPU ([ACK_RESEARCH_ACCELERATOR.md](docs/research/ACK_RESEARCH_ACCELERATOR.md)).

## Research progression

- Start with the smallest authorized check that could disprove the hypothesis. Add infrastructure only to resolve a demonstrated blocker or meet an explicit requirement.
- Keep one active real-data CEX research lane. Finish bounded execution and readback before starting another track, cutover or schema layer.
- Advance via outer-loop hypotheses (data readiness, representation, horizon, calibration, model family, cost-matched decision rules), not shallow AST mutation when returns miss costs. After zero-trade/negative runs, run zero-fit attribution on existing artifacts before requesting new trials.
- Feed score-guided search only train-only or inner-dev feedback—never walk-forward `fold.validation`, independent selection, or sealed holdout—and require an unguided control arm. Claim self-improvement only after an adopted change improves independent-period results on a bounded real-data run under the same budget.

## Scope and ownership

- One active contract has one writer. Use a recorded worktree for concurrent/published/multi-session work via [agent-worktree-preflight.sh](.github/scripts/agent-worktree-preflight.sh) (`git rev-parse --git-path agent-worktree.yml`).
- Refresh branch, `HEAD`, status, PR head, and live identities before publishing or merging; pause only on writer overlap. Preserve dirty/active/unique worktrees; sync originating checkout after merge only without overwriting unrelated work.
- One independently reviewable behavior per PR (use PR template) and one behavior/runtime outcome per issue. Runtime/tracking issues close from runtime evidence, never a PR.

## Focused validation

- For Rust changes, start with the fastest disproving check (<15 min) in the unified workspace (`cargo test --manifest-path rust_hft/Cargo.toml -p <crate> --locked <filter>`, scoped Clippy; `cargo metadata --manifest-path rust_hft/Cargo.toml --locked --no-deps` on graph changes). Reuse caches.
- For docs, workflow, or shell edits, run `git diff --check`, [check-docs-hygiene.sh](.github/scripts/check-docs-hygiene.sh), and the closest contract test.
- CI planning, cancellation, and gating are enforced by [select-rust-ci-scope.sh](.github/scripts/select-rust-ci-scope.sh) and [ci.yml](.github/workflows/ci.yml).
- Track outcome, source identity, completed checks, pending op IDs, and next step across sessions. Reattach pending remote ops by ID, reuse valid checks on unchanged inputs, and stop after 3 identical failures with unchanged inputs until cause changes.
- Report exact identities, checks, results, and limitations, separating facts from inference/unknowns.

## Communication

- Lead with the result in concise Chinese unless another language is requested; use plain paragraphs, plus lists/tables for comparison.
- Write technical docs, PRs, and comments in [Karpathy's style](https://x.com/karpathy/status/2105819303471976479) (~80% ASD-STE100: short active sentences, one term per concept, <=20 words/instruction, <=25 words/description in English; keep exact identifiers/commands/evidence; never claim formal STE compliance).
- Pick the clearest format (prose, Mermaid, HTML, or 3b1b-style videos from concrete examples), keeping written contracts authoritative, distinguishing implemented/proposed/verified states, and staying within budget and local/authorized tools.
