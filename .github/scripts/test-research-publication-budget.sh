#!/usr/bin/env bash
# Exercise offline admission and deny insufficient or renewable approvals.
set -euo pipefail
script_dir=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$script_dir/../.." && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
real_source_sha=$(git -C "$root" rev-parse HEAD)
products=cex-runner,controller,prediction-runner
bash "$script_dir/research-publication-budget.sh" estimate "$real_source_sha" "$products" 744 "$work/real-estimate.json"
jq -e '
 .basis=="catalog-static-upper-bound" and .source_archive.bytes>0 and
 [.allocations[].executable_count]==[8,1,5] and [.allocations[].build_count]==[5,1,3] and
 [.allocations[].native_requests]==[78,21,51] and
 .total.object_count==44 and .total.oss_requests==138 and .total.native_requests==150 and
 .total.request_body_bytes==(.allocations|map(.request_body_bytes)|add) and
 .total.response_body_bytes==(.allocations|map(.response_body_bytes)|add) and
 .pricing.estimated_micro_cny==(.pricing.request_micro_cny+.pricing.egress_micro_cny+.pricing.storage_micro_cny) and
 .pricing.invoice_hard_cap==false and .pricing.storage_horizon_is_deletion==false
' "$work/real-estimate.json" >/dev/null
# Freeze only the test clock and fixture commit timestamp inside the reviewed
# 2026-10-11..2026-11-10 model window; production admission reads the runner clock.
fixture_repo="$work/fixture-repo"
mkdir -p "$fixture_repo/.github/scripts"
cp "$root/.github/scripts/research-release-products.json" "$fixture_repo/.github/scripts/"
git -C "$fixture_repo" init -q
git -C "$fixture_repo" add .github/scripts/research-release-products.json
GIT_AUTHOR_DATE='1791680100 +0000' GIT_COMMITTER_DATE='1791680100 +0000' \
  git -C "$fixture_repo" -c user.name='CI contract' -c user.email=ci@example.invalid \
  commit -qm 'frozen budget fixture source'
cd "$fixture_repo"
source_sha=$(git rev-parse HEAD)
bash "$script_dir/research-publication-budget.sh" estimate "$source_sha" "$products" 744 "$work/estimate.json"
mkdir "$work/tools"
cat >"$work/tools/date" <<'EOF'
#!/usr/bin/env bash
test "$*" = '-u +%s'
printf '%s\n' "${OPERATIONS_TEST_NOW:-1791680400}"
EOF
chmod +x "$work/tools/date"
jq -n --arg products "$products" '{oss_by_product:($products|split(",")|
 map({key:.,value:{bucket:"fixture-bucket",region:"ap-northeast-1",endpoint:"https://fixture-bucket.oss-ap-northeast-1.aliyuncs.com/"}})|from_entries)}' >"$work/oss-policy.json"
jq '{schema:"monday.research-publication-budget-policy.v1", repository,source_sha,products,
 publisher_run_number:123,publisher_run_attempt:1,publisher_workflow:".github/workflows/acr-publish.yml",
 expires_at:1791684000,currency:"CNY",price_model:.pricing.model,storage_hours:.pricing.storage_hours,
 max_estimated_micro_cny:.pricing.estimated_micro_cny,max_oss_requests:.total.oss_requests,
 max_request_body_bytes:.total.request_body_bytes,max_response_body_bytes:.total.response_body_bytes,
 max_new_storage_bytes:.total.new_storage_bytes}' "$work/estimate.json" >"$work/policy.json"
run_admit() {
  PATH="$work/tools:$PATH" RUNNER_TEMP="$work" GITHUB_REPOSITORY=proerror77/monday GITHUB_RUN_ID=456 \
    GITHUB_RUN_NUMBER="${2:-123}" GITHUB_RUN_ATTEMPT="${3:-1}" \
    GITHUB_WORKFLOW_REF="${4:-proerror77/monday/.github/workflows/acr-publish.yml@refs/heads/main}" \
    MONDAY_RESEARCH_PUBLICATION_BUDGET="$(cat "$1")" \
    MONDAY_RELEASE_POLICY_JSON="$(cat "$work/oss-policy.json")" \
    bash "$script_dir/research-publication-budget.sh" admit "$source_sha" "$products" 744 "$work/admission.json" \
      >"$work/out" 2>"$work/err"
}
run_admit "$work/policy.json"
jq -e '.admission.single_run and .admission.publisher_run_id==456 and .admission.publisher_run_number==123' \
  "$work/admission.json" >/dev/null
jq -e '.schema=="monday.oss-publication-budget.v1" and .limits.requests==150 and
 .publisher_run_id==456 and .publisher_run_attempt==1 and .expires_at_ms==1791684000000 and
 .publication_namespaces==["research/builds/","research/sources/"] and
 .limits.requests==(.allocations|map(.limits.requests)|add) and
 .limits.request_payload_bytes==(.allocations|map(.limits.request_payload_bytes)|add) and
 .limits.response_payload_bytes==(.allocations|map(.limits.response_payload_bytes)|add)' \
 "$work/research-publication-native-budget.json" >/dev/null
reject() {
  rm -f "$work/admission.json" "$work/research-publication-native-budget.json"
  if run_admit "$@"; then echo 'unsafe budget admitted' >&2; exit 1; fi
  test ! -e "$work/admission.json"
  test ! -e "$work/research-publication-native-budget.json"
}
negatives=0
for expression in \
  'null' '[]' '.unexpected=true' 'del(.max_new_storage_bytes)' \
  '.schema="foreign"' '.repository="foreign/repo"' '.source_sha=("a"*40)' \
  '.products=["cex-runner"]' '.products|=reverse' '.currency="USD"' \
  '.price_model="cheaper"' '.storage_hours=1' '.publisher_run_number=124' \
  '.publisher_run_number="123"' '.publisher_run_attempt=2' '.publisher_workflow=".github/workflows/ci.yml"' \
  '.expires_at=1791680400' '.expires_at=1792288801' '.expires_at=null' '.expires_at=1794268801' \
  '.max_estimated_micro_cny-=1' '.max_estimated_micro_cny=0' '.max_estimated_micro_cny=0.5' \
  '.max_estimated_micro_cny=1000000001' '.max_oss_requests-=1' '.max_oss_requests=1001' \
  '.max_request_body_bytes-=1' '.max_response_body_bytes-=1' '.max_new_storage_bytes-=1' \
  '.max_request_body_bytes=107374182401' '.max_response_body_bytes=0' '.max_new_storage_bytes=-1'; do
  jq "$expression" "$work/policy.json" >"$work/invalid.json"
  reject "$work/invalid.json"
  negatives=$((negatives+1))
done
printf '{invalid\n' >"$work/invalid.json"
reject "$work/invalid.json"
cat "$work/policy.json" "$work/policy.json" >"$work/invalid.json"
reject "$work/invalid.json"
reject "$work/policy.json" 124
reject "$work/policy.json" 123 2
reject "$work/policy.json" 123 1 proerror77/monday/.github/workflows/acr-publish.yml@refs/heads/develop
for selection in none controller,cex-runner cex-runner,cex-runner foreign; do
  if bash "$script_dir/research-publication-budget.sh" estimate "$source_sha" "$selection" 744 "$work/invalid-estimate.json" \
    >"$work/out" 2>"$work/err"; then echo 'unsafe catalog selection admitted' >&2; exit 1; fi
done
# Ongoing operating approval is independent of future workflow numbers and
# sources. Each native envelope captures the actual runtime IDs; attempts do
# not gain a fresh allowance. The history gate separately rejects prior writes.
source_committed_at=$(git show -s --format=%ct "$source_sha")
operations_now=$((source_committed_at+300))
jq --argjson source_time "$source_committed_at" --argjson now "$operations_now" '
 .schema="monday.research-publication-operations-policy.v1" | .not_before=($source_time-60) | .expires_at=($now+3600) |
 .history_anchor_run_id=99 | .history_anchor_run_number=1 | .history_retention_required=true |
 del(.source_sha,.publisher_run_number,.publisher_run_attempt)' "$work/policy.json" >"$work/operations.json"
run_operations() {
  PATH="$work/tools:$PATH" OPERATIONS_TEST_NOW="$operations_now" RUNNER_TEMP="$work" GITHUB_REPOSITORY=proerror77/monday \
    GITHUB_RUN_ID="${2:-456}" GITHUB_RUN_NUMBER="${3:-123}" GITHUB_RUN_ATTEMPT="${4:-1}" \
    GITHUB_WORKFLOW_REF=proerror77/monday/.github/workflows/acr-publish.yml@refs/heads/main \
    MONDAY_RESEARCH_PUBLICATION_OPERATIONS_POLICY="$(cat "$1")" \
    MONDAY_RELEASE_POLICY_JSON="$(cat "$work/oss-policy.json")" \
    bash "$script_dir/research-publication-budget.sh" admit-operations "$source_sha" "${5:-$products}" 744 "$work/operations-admission.json" \
    >"$work/out" 2>"$work/err"
}
run_operations "$work/operations.json"
jq -e '.admission.approval_kind=="software-operating-allowance" and .admission.publisher_run_id==456 and
 .admission.aggregate_invoice_cap==false' "$work/operations-admission.json" >/dev/null
run_operations "$work/operations.json" 987 654
jq -e '.publisher_run_id==987 and .publisher_run_attempt==1' "$work/research-publication-native-budget.json" >/dev/null
# Fixed-source authorization uses the same real archive/history lane. A new
# native envelope cannot widen it to any other source, even inside its window.
jq --arg source "$source_sha" '.schema="monday.research-publication-source-policy.v1" |
 .source_sha=$source' "$work/operations.json" >"$work/source-policy.json"
run_operations "$work/source-policy.json"
jq -e --arg source "$source_sha" '.source_sha==$source and
 .admission.approval_kind=="single-source-software-allowance" and
 .admission.operating_policy.source_sha==$source and
 .admission.approved_limits.source_sha==$source and .admission.aggregate_invoice_cap==false' \
 "$work/operations-admission.json" >/dev/null
PATH="$work/tools:$PATH" OPERATIONS_TEST_NOW="$operations_now" GITHUB_REPOSITORY=proerror77/monday \
 MONDAY_RESEARCH_PUBLICATION_OPERATIONS_POLICY="$(cat "$work/source-policy.json")" \
 bash "$script_dir/research-publication-budget.sh" check-operations-scope "$source_sha" "$products" 744 "$work/source-scope.json"
jq -e '.archive_scope.scheduling_only and (has("admission")|not)' "$work/source-scope.json" >/dev/null
for expression in '.source_sha=("a"*40)' '.source_sha=null' '.source_sha=123' \
 '.source_sha=("A"*40)' 'del(.source_sha)' \
 '.schema="monday.research-publication-operations-policy.v1"'; do
  jq "$expression" "$work/source-policy.json" >"$work/invalid-source-policy.json"
  rm -f "$work/operations-admission.json" "$work/research-publication-native-budget.json"
  if run_operations "$work/invalid-source-policy.json"; then echo 'fixed-source approval admitted wrong source/schema' >&2; exit 1; fi
  test ! -e "$work/operations-admission.json"
  test ! -e "$work/research-publication-native-budget.json"
done
# The original broader schema must not silently acquire or ignore a source key.
jq --arg source "$source_sha" '.source_sha=$source' "$work/operations.json" >"$work/invalid-source-policy.json"
if run_operations "$work/invalid-source-policy.json"; then echo 'operating schema ignored unexpected source restriction' >&2; exit 1; fi
rm -f "$work/operations-admission.json" "$work/research-publication-native-budget.json"
if run_operations "$work/source-policy.json" 456 123 2; then echo 'fixed-source policy renewed a retry' >&2; exit 1; fi
test ! -e "$work/operations-admission.json"
test ! -e "$work/research-publication-native-budget.json"
# Each source reserves the whole authorized set, even when different runs
# publish one product at a time. The fixed shares sum to the same caps in either
# order, including separate per-product currency/storage rounding.
pair=cex-runner,controller
bash "$script_dir/research-publication-budget.sh" estimate "$source_sha" "$pair" 744 "$work/pair-estimate.json"
jq --slurpfile estimate "$work/pair-estimate.json" '
 .products=$estimate[0].products | .max_estimated_micro_cny=$estimate[0].pricing.estimated_micro_cny |
 .max_oss_requests=$estimate[0].total.oss_requests |
 .max_request_body_bytes=$estimate[0].total.request_body_bytes |
 .max_response_body_bytes=$estimate[0].total.response_body_bytes |
 .max_new_storage_bytes=$estimate[0].total.new_storage_bytes' "$work/operations.json" >"$work/pair-policy.json"
jq -e '.total.oss_requests==91' "$work/pair-estimate.json" >/dev/null
for order in 'cex-runner controller' 'controller cex-runner'; do
  run=500
  for product in $order; do
    run_operations "$work/pair-policy.json" "$run" "$run" 1 "$product"
    cp "$work/operations-admission.json" "$work/$product-admission.json"
    cp "$work/research-publication-native-budget.json" "$work/$product-native.json"
    jq -e --arg product "$product" '.products==[$product] and
      .admission.allocation_basis=="fixed-approved-products-per-source" and
      .admission.source_allocation.products==["cex-runner","controller"] and
      .admission.approved_limits.max_oss_requests==.total.oss_requests and
      .admission.approved_limits.max_estimated_micro_cny==.pricing.estimated_micro_cny' \
      "$work/$product-admission.json" >/dev/null
    run=$((run+1))
  done
  jq -es --slurpfile estimate "$work/pair-estimate.json" '
    (map(.total.oss_requests)|add)==$estimate[0].total.oss_requests and
    (map(.total.request_body_bytes)|add)==$estimate[0].total.request_body_bytes and
    (map(.total.response_body_bytes)|add)==$estimate[0].total.response_body_bytes and
    (map(.total.new_storage_bytes)|add)==$estimate[0].total.new_storage_bytes and
    (map(.pricing.estimated_micro_cny)|add)==$estimate[0].pricing.estimated_micro_cny' \
    "$work/cex-runner-admission.json" "$work/controller-admission.json" >/dev/null
  jq -es --slurpfile estimate "$work/pair-estimate.json" '
    all(.[]; (.allocations|length)==1) and
    (map(.limits.requests)|add)==$estimate[0].total.native_requests and
    (map(.limits.request_payload_bytes)|add)==$estimate[0].total.request_body_bytes and
    (map(.limits.response_payload_bytes)|add)==$estimate[0].total.response_body_bytes' \
    "$work/cex-runner-native.json" "$work/controller-native.json" >/dev/null
done
# Both single-product estimates individually fit these underfunded source caps;
# neither may spend until the complete fixed set fits. A failed sibling does not
# return its reserved share to the other product.
for expression in '.max_oss_requests=90' '.max_estimated_micro_cny-=1' \
 '.max_request_body_bytes-=1' '.max_response_body_bytes-=1' '.max_new_storage_bytes-=1'; do
  jq "$expression" "$work/pair-policy.json" >"$work/undersized-pair-policy.json"
  for product in cex-runner controller; do
    rm -f "$work/operations-admission.json" "$work/research-publication-native-budget.json"
    if run_operations "$work/undersized-pair-policy.json" 600 600 1 "$product"; then
      echo 'subset acquired a fresh full-source budget' >&2; exit 1
    fi
    test ! -e "$work/operations-admission.json"
    test ! -e "$work/research-publication-native-budget.json"
  done
done
# CI scheduling proves the full source allocation without any publisher
# identity, native budget or OSS credentials. It is not native admission.
PATH="$work/tools:$PATH" OPERATIONS_TEST_NOW="$operations_now" GITHUB_REPOSITORY=proerror77/monday \
  MONDAY_RESEARCH_PUBLICATION_OPERATIONS_POLICY="$(cat "$work/pair-policy.json")" \
  bash "$script_dir/research-publication-budget.sh" check-operations-scope "$source_sha" "$pair" 744 "$work/scope.json"
jq -e '.archive_scope.scheduling_only and (has("admission")|not)' "$work/scope.json" >/dev/null
test ! -e "$work/research-publication-native-budget.json"
for expression in 'null' '.unexpected=true' '.not_before=1794268800' '.expires_at=1791680400' \
 '.history_anchor_run_id=0' '.history_anchor_run_number="1"' '.history_retention_required=false' \
 '.expires_at=.not_before+604801' '.not_before+=61' '.products=["cex-runner"]' '.schema="foreign"' \
 '.max_estimated_micro_cny-=1' '.max_oss_requests-=1' '.max_request_body_bytes-=1' \
 '.max_response_body_bytes-=1' '.max_new_storage_bytes-=1'; do
  jq "$expression" "$work/operations.json" >"$work/invalid.json"
  rm -f "$work/operations-admission.json" "$work/research-publication-native-budget.json"
  if run_operations "$work/invalid.json"; then echo 'unsafe operating allowance admitted' >&2; exit 1; fi
  test ! -e "$work/operations-admission.json"
  test ! -e "$work/research-publication-native-budget.json"
done
rm -f "$work/operations-admission.json" "$work/research-publication-native-budget.json"
if run_operations "$work/operations.json" 456 123 2; then echo 'retry received new allowance' >&2; exit 1; fi
test ! -e "$work/operations-admission.json"
test ! -e "$work/research-publication-native-budget.json"
# Production price-model expiry on 2026-11-10T00:00:00Z (1794268800) must still fail closed.
rm -f "$work/admission.json" "$work/operations-admission.json" "$work/research-publication-native-budget.json"
jq '.expires_at=1794272400' "$work/policy.json" >"$work/post-expiry-policy.json"
if OPERATIONS_TEST_NOW=1794268800 run_admit "$work/post-expiry-policy.json"; then
  echo 'expired price model admitted single-run budget' >&2; exit 1
fi
grep -Fq 'budget approval or price model expired' "$work/err"
test ! -e "$work/admission.json"
test ! -e "$work/research-publication-native-budget.json"
jq '.not_before=1794268740 | .expires_at=1794272400' "$work/operations.json" >"$work/post-expiry-operations.json"
if operations_now=1794268800 run_operations "$work/post-expiry-operations.json"; then
  echo 'expired price model admitted operating allowance' >&2; exit 1
fi
grep -Fq 'operating allowance or price model expired' "$work/err"
test ! -e "$work/operations-admission.json"
test ! -e "$work/research-publication-native-budget.json"
# Empty/invalid/expired/insufficient approval stops at archive readiness. No GH
# or OSS request is permitted, while the OCI lane has no readiness dependency.
cat >"$work/tools/gh" <<'MOCK'
#!/usr/bin/env bash
printf 'unapproved archive made a network request\n' >>"$READINESS_NETWORK_LOG"
exit 91
MOCK
chmod +x "$work/tools/gh"
archive_signer_present=true
for expression in 'null' '.expires_at=1791680400' '.max_estimated_micro_cny=1' '.max_oss_requests=1' \
 '.schema="monday.research-publication-source-policy.v1" | .source_sha=("a"*40)'; do
  jq "$expression" "$work/operations.json" >"$work/invalid.json"
  : >"$work/readiness-output"
  PATH="$work/tools:$PATH" OPERATIONS_TEST_NOW="$operations_now" READINESS_NETWORK_LOG="$work/network-log" RUNNER_TEMP="$work" \
    GITHUB_REPOSITORY=proerror77/monday GITHUB_RUN_ID=456 GITHUB_RUN_NUMBER=123 GITHUB_RUN_ATTEMPT=1 \
    GITHUB_WORKFLOW_REF=proerror77/monday/.github/workflows/acr-publish.yml@refs/heads/main \
    MONDAY_RESEARCH_PUBLICATION_OPERATIONS_POLICY="$(cat "$work/invalid.json")" \
    MONDAY_RESEARCH_AUTOMATIC_PUBLICATION='{}' MONDAY_RESEARCH_RELEASE_POLICY="$(cat "$work/oss-policy.json")" \
    MONDAY_RELEASE_SIGNING_KEY_PRESENT="$archive_signer_present" \
    bash "$script_dir/research-archive-readiness.sh" "$source_sha" "$products" '{"include":[]}' "$work/readiness-output" \
    >"$work/out" 2>"$work/err"
  grep -Fqx ready=false "$work/readiness-output"
  test ! -e "$work/network-log"
done
cp "$work/oss-policy.json" "$work/valid-oss-policy.json"
for expression in '.oss_by_product.controller.region="cn-hangzhou"' \
  '.oss_by_product.controller.endpoint="https://fixture-bucket.oss-accelerate.aliyuncs.com/"' \
  '.oss_by_product.controller.endpoint="https://foreign.invalid/"'; do
  jq "$expression" "$work/valid-oss-policy.json" >"$work/oss-policy.json"
  reject "$work/policy.json"
done
cat "$work/valid-oss-policy.json" "$work/valid-oss-policy.json" >"$work/oss-policy.json"
reject "$work/policy.json"
printf '{invalid\n' >"$work/oss-policy.json"
reject "$work/policy.json"
printf 'Budget: same-source static inventory, exact-boundary admission and %s negative approvals passed\n' "$((negatives+5))"
printf 'Operating allowance: automatic runtime binding, denied renewal and archive-only readiness passed\n'
printf 'Fixed-source allowance: exact source/schema, native binding, retry and network-free foreign-source rejection passed\n'
printf 'Foreign regions, accelerated endpoints, malformed and multiple price targets rejected\n'
