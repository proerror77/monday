#!/usr/bin/env bash
# Static artifact definitions; Cargo impact flags come from the shared selector.
set -euo pipefail
live=${1:?} paper=${2:?} collector=${3:?} event=${4:?}
[[ $live,$paper,$collector =~ ^(true|false),(true|false),(true|false)$ ]] || exit 2
core=$live
if [[ $event == workflow_dispatch ]]; then
  core=true
fi
while IFS= read -r path; do
  case "$path" in
    rust_hft/deployment/docker/Dockerfile.trading|rust_hft/.dockerignore) core=true ;;
  esac
done
jq -cn --argjson core "$core" '
  {include:[
    {name:"hft-core",context:"rust_hft",dockerfile:"rust_hft/deployment/docker/Dockerfile.trading",build_args:"",selected:$core}
  ]|map(select(.selected)|del(.selected))}'
