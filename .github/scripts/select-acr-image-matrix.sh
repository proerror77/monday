#!/usr/bin/env bash
set -euo pipefail
: "${TARGET:?}" "${GITHUB_OUTPUT:?}"
matrix=$(jq -cn --arg target "$TARGET" '
  [{repository:"hft-trading",context:"rust_hft",file:"rust_hft/deployment/docker/Dockerfile.trading",target:"runtime",research_artifact:false},
   {repository:"binance-lob-archiver",context:"rust_hft",file:"rust_hft/deployment/docker/Dockerfile.binance-lob-archiver",target:"runtime",research_artifact:false},
   {repository:"polymarket-evidence-compiler",context:"rust_hft",file:"rust_hft/deployment/docker/Dockerfile.polymarket-evidence-compiler",target:"runtime",research_artifact:false},
   {repository:"polymarket-market-recorder",context:"rust_hft",file:"rust_hft/deployment/docker/Dockerfile.polymarket-market-recorder",target:"runtime",research_artifact:false}]
  | {include: map(select($target == "all" or .repository == $target))}')
echo "matrix=$matrix" >> "$GITHUB_OUTPUT"
echo "ordinary_matrix=$matrix" >> "$GITHUB_OUTPUT"
