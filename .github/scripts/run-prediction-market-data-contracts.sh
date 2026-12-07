#!/usr/bin/env bash
# Run market-data contracts for the slim live-recorder prediction-markets workspace.
set -euo pipefail
SECONDS=0
cd "$(dirname "$0")/../../rust_hft/prediction-markets"

cargo check --locked -p ploy-market-data --features live --lib
cargo test --locked -p ploy-market-data --features live --lib
cargo test --locked -p ploy-market-data --features audit --lib --examples

echo "### Rust market-data ops lane" >> "$GITHUB_STEP_SUMMARY"
echo "Elapsed seconds: ${SECONDS}" >> "$GITHUB_STEP_SUMMARY"
