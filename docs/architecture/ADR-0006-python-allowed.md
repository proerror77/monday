# ADR-0006: Python is allowed in research, training and runtime code

- **Status:** Accepted on 2026-12-04 by the owner.
- **Date:** 2026-12-04
- **Scope:** The languages that Monday code can use. This record changes no research,
  governance, risk, execution or release behavior.
- **Supersedes:** The language rule in [Research and model boundary](RESEARCH_MODEL_BOUNDARY.md),
  set by the 2026-07-15 Rust-only cutover, and the [ADR-0005](ADR-0005-foundry-ontology.md)
  consequence that Rust-only research does not change.
- **Preserves:** Every holdout, signing, risk, execution and evidence invariant.

## Problem

Since the 2026-07-15 cutover, all research, training, evaluation and runtime code had to be
Rust. CI rejected tracked Python files, Python commands, and Cargo dependencies on PyTorch or
Python bindings. Model training is native Rust: Ridge, CART and Burn on CPU.

The owner wants to train deep models with PyTorch on GPUs. Under the Rust-only rule, each new
model family must first be ported to Burn. On 2026-12-04 the owner decided to end the rule for
both production and training code.

## Decision

- Research, acquisition, training, evaluation and runtime code can use Rust or Python.
- CI does not reject Python. This change removes three checks:
  - the `ci.yml` step "Enforce Rust-only research and runtime source";
  - the `ploy-ci.yml` step "Enforce Rust-only research surface";
  - the Python scan in the prediction-markets test `workspace_is_rust_only_outside_the_frontend`,
    now `workspace_has_no_nested_historical_workflows`.
- The rules that protect authority do not depend on language. Rust and Python code obey them:
  - Research cannot import execution adapters, submit orders, change risk limits, or resume a
    paused runtime.
  - A trainer cannot mark its own artifact ready for promotion.
  - A model path fails closed. It has no silent, synthetic or mock fallback.
  - Holdout isolation, signed grants and approval revocation stay in force. Live trading stays
    disabled until its runtime contract proves every gate.
  - Evidence stays content-addressed or append-only.

## Considered options

- **Keep Rust-only and port each model to Burn.** Each new model family waits for a port. The
  current Burn `ndarray` backend has no GPU training path.
- **Allow Python only for research and training.** This keeps one runtime language. The owner
  chose to allow Python in runtime code as well.

## Consequences

- Existing Rust code does not change. The CEX Campaign trainer on ACK is still Burn `ndarray` on
  CPU. A Python trainer in a Campaign needs its own reviewed runner, image and
  [accelerator admission](../research/ACK_RESEARCH_ACCELERATOR.md).
- This change does not restore the Python paths that the cutover removed.
- CI has no Python lint or test job yet. Add one in the first PR that tracks Python code.
- Service contracts that reject named retired Python scripts stay. They protect those services,
  not a language rule.
