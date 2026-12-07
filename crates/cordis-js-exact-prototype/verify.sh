#!/usr/bin/env bash
set -euo pipefail

repo_root=$(git rev-parse --show-toplevel)
crate_root="$repo_root/crates/cordis-js-exact-prototype"
r5_root=${R5_ROOT:-"$repo_root/../../r5"}
stage=${1:-all}
work_root="$repo_root/target/cordis-js-exact-prototype/verify"
mkdir -p "$work_root"
exec {work_lock}>"$work_root/stage.lock"
flock "$work_lock"

source_stage() {
  local changes
  test "$(git -C "$r5_root/cordis" rev-parse HEAD)" = 911b19dc13d7c48475ac015682be4d6677d31491
  changes=$(git -C "$r5_root/cordis" status --porcelain --untracked-files=no)
  if [[ -n "$changes" ]]; then
    echo "pinned R5 Core checkout has modified tracked files" >&2
    return 1
  fi
  git merge-base --is-ancestor cd540033487f62c1b574bffd39befb717afb8a35 HEAD
}

test_stage() {
  cargo fmt --all -- --check
  cargo test --locked -p cordis-js-exact-prototype
}

oracle_stage() {
  node "$crate_root/scripts/run-official-selected.mjs" \
    "$r5_root/fixtures" \
    "$work_root/official-selected-trace.json"
  cmp "$work_root/official-selected-trace.json" \
    "$crate_root/artifacts/official-selected-trace.json"
  node "$crate_root/scripts/run-official-promise-effects.mjs" \
    "$r5_root/cordis/packages/core" \
    "$crate_root/fixtures/scenarios/promise-effects.mjs" \
    "$work_root/promise-effects-oracle" \
    "$work_root/official-promise-effects.json"
  cmp "$work_root/official-promise-effects.json" \
    "$crate_root/artifacts/official-promise-effects.json"
  node "$crate_root/scripts/run-official-iterator-effects.mjs" \
    "$r5_root/cordis/packages/core" \
    "$crate_root/fixtures/scenarios/iterator-effects.mjs" \
    "$work_root/iterator-effects-oracle" \
    "$work_root/official-iterator-effects.json"
  cmp "$work_root/official-iterator-effects.json" \
    "$crate_root/artifacts/official-iterator-effects.json"
  node "$crate_root/scripts/run-official-lifecycle-cleanup.mjs" \
    "$r5_root/cordis" \
    "$work_root/official-lifecycle-cleanup.json"
  cmp "$work_root/official-lifecycle-cleanup.json" \
    "$crate_root/artifacts/official-lifecycle-cleanup.json"
  node "$crate_root/scripts/run-official-event-modes.mjs" \
    "$r5_root/cordis/packages/core" \
    "$crate_root/fixtures/scenarios/event-modes.mjs" \
    "$work_root/event-modes-oracle" \
    "$work_root/official-event-modes-trace.json"
  cmp "$work_root/official-event-modes-trace.json" \
    "$crate_root/artifacts/official-event-modes-trace.json"
  node "$crate_root/scripts/run-official-bail-waterfall.mjs" \
    "$r5_root/cordis/packages/core" \
    "$crate_root/fixtures/scenarios/bail-waterfall.mjs" \
    "$work_root/bail-waterfall-oracle" \
    "$work_root/official-bail-waterfall.json"
  cmp "$work_root/official-bail-waterfall.json" \
    "$crate_root/artifacts/official-bail-waterfall.json"
  node "$crate_root/scripts/run-official-listener-routing.mjs" \
    "$r5_root/cordis/packages/core" \
    "$crate_root/fixtures/scenarios/listener-routing.mjs" \
    "$work_root/listener-routing-oracle" \
    "$work_root/official-listener-routing.json"
  cmp "$work_root/official-listener-routing.json" \
    "$crate_root/artifacts/official-listener-routing.json"
  node "$crate_root/scripts/run-official-nested-mutation.mjs" \
    "$r5_root/cordis/packages/core" \
    "$crate_root/fixtures/scenarios/nested-mutation.mjs" \
    "$work_root/nested-mutation-oracle" \
    "$work_root/official-nested-mutation.json"
  cmp "$work_root/official-nested-mutation.json" \
    "$crate_root/artifacts/official-nested-mutation.json"
  node "$crate_root/scripts/run-official-around-next.mjs" \
    "$r5_root/cordis/packages/core" \
    "$crate_root/fixtures/scenarios/around-next.mjs" \
    "$work_root/around-next-oracle" \
    "$work_root/official-around-next.json"
  cmp "$work_root/official-around-next.json" \
    "$crate_root/artifacts/official-around-next.json"
  node "$crate_root/scripts/run-official-event-errors.mjs" \
    "$r5_root/cordis/packages/core" \
    "$crate_root/fixtures/scenarios/event-errors.mjs" \
    "$work_root/event-errors-oracle" \
    "$work_root/official-event-errors.json"
  cmp "$work_root/official-event-errors.json" \
    "$crate_root/artifacts/official-event-errors.json"
}

actor_stage() {
  node "$crate_root/scripts/run-official-actor.mjs" \
    "$work_root/official-actor-trace.json"
  cmp "$work_root/official-actor-trace.json" \
    "$crate_root/artifacts/official-actor-trace.json"
}

module_stage() {
  node "$crate_root/scripts/run-official-module-identity.mjs" \
    "$work_root/official-module-identity.json"
  cmp "$work_root/official-module-identity.json" \
    "$crate_root/artifacts/official-module-identity.json"
  cargo test --locked -p cordis-js-exact-prototype --test v8_actor_lifecycle \
    distinct_entries_share_exact_esm_singletons_and_cycle_identity -- --exact
  cargo test --locked -p cordis-js-exact-prototype --test v8_actor_lifecycle \
    module_identity_failure_retains_the_exact_phase_and_terminal_state -- --exact
}

tla_stage() {
  node "$crate_root/scripts/run-official-tla-dynamic.mjs" \
    "$work_root/official-tla-dynamic.json"
  cmp "$work_root/official-tla-dynamic.json" \
    "$crate_root/artifacts/official-tla-dynamic.json"
  cargo test --locked -p cordis-js-exact-prototype --test v8_actor_lifecycle \
    top_level_await_and_literal_dynamic_import_match_official_order -- --exact
  cargo test --locked -p cordis-js-exact-prototype --test v8_actor_lifecycle \
    denied_environment_import_reports_profile_phase_and_terminal -- --exact
}

domain_stage() {
  node "$crate_root/scripts/run-official-domain-lease.mjs" \
    "$r5_root/cordis" \
    "$work_root/official-domain-lease-trace.json"
  cmp "$work_root/official-domain-lease-trace.json" \
    "$crate_root/artifacts/official-domain-lease-trace.json"
}

virtual_stage() {
  node "$crate_root/scripts/run-official-virtual-cordis.mjs" \
    "$r5_root/cordis" \
    "$crate_root/src/host.js" \
    "$work_root/official-virtual-cordis.json"
  cmp "$work_root/official-virtual-cordis.json" \
    "$crate_root/artifacts/official-virtual-cordis.json"
  cargo test --locked -p cordis-js-exact-prototype --test virtual_cordis_module
}

function_stage() {
  node "$crate_root/scripts/run-official-function-plugin.mjs" \
    "$r5_root/cordis" \
    "$work_root/official-function-plugin.json"
  cmp "$work_root/official-function-plugin.json" \
    "$crate_root/artifacts/official-function-plugin.json"
  cargo test --locked -p cordis-js-exact-prototype --test function_plugin
}

component_stage() {
  node "$crate_root/scripts/run-official-component-shapes.mjs" \
    "$r5_root/cordis" \
    "$work_root/official-component-shapes.json"
  cmp "$work_root/official-component-shapes.json" \
    "$crate_root/artifacts/official-component-shapes.json"
  cargo test --locked -p cordis-js-exact-prototype --test component_shapes
}

context_proxy_stage() {
  node "$crate_root/scripts/run-official-context-proxy.mjs" \
    "$r5_root/cordis" \
    "$work_root/official-context-proxy.json"
  cmp "$work_root/official-context-proxy.json" \
    "$crate_root/artifacts/official-context-proxy.json"
  cargo test --locked -p cordis-js-exact-prototype --test context_proxy
}

service_identity_stage() {
  node "$crate_root/scripts/run-official-service-object-identity.mjs" \
    "$r5_root/cordis" \
    "$work_root/official-service-object-identity.json"
  cmp "$work_root/official-service-object-identity.json" \
    "$crate_root/artifacts/official-service-object-identity.json"
  cargo test --locked -p cordis-js-exact-prototype --test service_object_identity
}

service_reentry_stage() {
  node "$crate_root/scripts/run-official-service-reentry.mjs" \
    "${CORDIS_OFFICIAL_KERNEL:-$r5_root/cordis/packages/core/lib/index.js}" \
    "$work_root/official-service-reentry.json"
  cmp "$work_root/official-service-reentry.json" \
    "$crate_root/artifacts/official-service-reentry.json"
  node "$crate_root/scripts/generate-portable-echo.mjs" --check
  cargo test --locked -p cordis-js-exact-prototype --test service_reentry
}

service_shapes_stage() {
  node "$crate_root/scripts/run-official-service-value-shapes.mjs" \
    "$r5_root/cordis" \
    "$work_root/official-service-value-shapes.json"
  cmp "$work_root/official-service-value-shapes.json" \
    "$crate_root/artifacts/official-service-value-shapes.json"
  cargo test --locked -p cordis-js-exact-prototype --test service_value_shapes
}

mixin_inject_stage() {
  node "$crate_root/scripts/run-official-mixin-configured-inject.mjs" \
    "$r5_root/cordis" \
    "$work_root/official-mixin-configured-inject.json"
  cmp "$work_root/official-mixin-configured-inject.json" \
    "$crate_root/artifacts/official-mixin-configured-inject.json"
  cargo test --locked -p cordis-js-exact-prototype --test mixin_configured_inject
}

service_replacement_stage() {
  node "$crate_root/scripts/run-official-service-withdrawal-replacement.mjs" \
    "$r5_root/cordis" \
    "$work_root/official-service-withdrawal-replacement.json"
  cmp "$work_root/official-service-withdrawal-replacement.json" \
    "$crate_root/artifacts/official-service-withdrawal-replacement.json"
  cargo test --locked -p cordis-js-exact-prototype --test service_withdrawal_replacement
}

context_construction_stage() {
  node "$crate_root/scripts/run-official-context-construction.mjs" \
    "$r5_root/cordis" \
    "$work_root/official-context-construction.json"
  cmp "$work_root/official-context-construction.json" \
    "$crate_root/artifacts/official-context-construction.json"
  cargo test --locked -p cordis-js-exact-prototype --test context_construction
}

child_registry_stage() {
  node "$crate_root/scripts/run-official-child-registry.mjs" \
    "$r5_root/cordis" \
    "$work_root/official-child-registry.json"
  cmp "$work_root/official-child-registry.json" \
    "$crate_root/artifacts/official-child-registry.json"
  cargo test --locked -p cordis-js-exact-prototype --test child_registry
}

child_update_replace_stage() {
  node "$crate_root/scripts/run-official-child-update-replace.mjs" \
    "$r5_root/cordis" \
    "$work_root/official-child-update-replace.json"
  cmp "$work_root/official-child-update-replace.json" \
    "$crate_root/artifacts/official-child-update-replace.json"
  cargo test --locked -p cordis-js-exact-prototype --test child_update_replace
}

child_self_dispose_stage() {
  node "$crate_root/scripts/run-official-child-self-dispose.mjs" \
    "$r5_root/cordis" \
    "$work_root/official-child-self-dispose.json"
  cmp "$work_root/official-child-self-dispose.json" \
    "$crate_root/artifacts/official-child-self-dispose.json"
  cargo test --locked -p cordis-js-exact-prototype --test child_self_dispose
}

lifecycle_cleanup_stage() {
  node "$crate_root/scripts/run-official-lifecycle-cleanup.mjs" \
    "$r5_root/cordis" \
    "$work_root/official-lifecycle-cleanup.json"
  cmp "$work_root/official-lifecycle-cleanup.json" \
    "$crate_root/artifacts/official-lifecycle-cleanup.json"
  cargo test --locked -p cordis-core --features experimental-foreign --test effect_group
  cargo test --locked -p cordis-js-exact-prototype --test lifecycle_cleanup_differential
}

config_stage() {
  node "$crate_root/scripts/run-official-config-standard-schema.mjs" \
    "$r5_root/cordis" \
    "$work_root/official-config-standard-schema.json"
  cmp "$work_root/official-config-standard-schema.json" \
    "$crate_root/artifacts/official-config-standard-schema.json"
  cargo test --locked -p cordis-js-exact-prototype --test config_standard_schema
}

error_shapes_stage() {
  node "$crate_root/scripts/run-official-error-shapes.mjs" \
    "$r5_root/cordis" \
    "$work_root/official-error-shapes.json"
  cmp "$work_root/official-error-shapes.json" \
    "$crate_root/artifacts/official-error-shapes.json"
  cargo test --locked -p cordis-js-exact-prototype --test error_shapes_differential
}

source_map_diagnostics_stage() {
  node "$crate_root/scripts/run-official-source-map-diagnostics.mjs" \
    "$r5_root/cordis" \
    "$work_root/official-source-map-diagnostics.json"
  cmp "$work_root/official-source-map-diagnostics.json" \
    "$crate_root/artifacts/official-source-map-diagnostics.json"
  cargo test --locked -p cordis-js-exact-prototype --test source_map_diagnostics
}

probe_stage() {
  cargo run --locked --release -p cordis-js-exact-prototype \
    --bin cordis-js-exact-probe -- \
    "$work_root/performance.json" 30
  jq -e '
    .schemaVersion == 1 and
    .profile == "release" and
    .iterations == 30 and
    .traceStable == true and
    .allImplementedLeakCountersZero == true and
    ([.counters[] | .live_runtimes, .live_context_handles] | all(. == 0)) and
    .unmeasured == ["firstApply", "asyncBridge", "interruptLatency"]
  ' "$work_root/performance.json" >/dev/null
}

matrix_stage() {
  official_trace="$crate_root/artifacts/official-selected-trace.json"
  probe="$crate_root/artifacts/performance.json"
  if [[ -f "$work_root/official-selected-trace.json" ]]; then
    official_trace="$work_root/official-selected-trace.json"
  fi
  if [[ -f "$work_root/performance.json" ]]; then
    probe="$work_root/performance.json"
  fi
  node "$crate_root/scripts/generate-deviation.mjs" \
    "$r5_root/artifacts/public-compatibility-matrix.json" \
    "$official_trace" \
    "$probe" \
    "$work_root/deviation-matrix.json"
  cmp "$work_root/deviation-matrix.json" \
    "$crate_root/artifacts/deviation-matrix.json"
  jq -e '
    .publishable == false and
    .summary.totalRows == 300 and
    .summary.mandatoryRows == 293 and
    .summary.exactPassed == 0 and
    .summary.subsetTracePassedNotExact == 12 and
    .summary.notExecuted == 281 and
    .summary.documentedExclusions == 7 and
    .summary.officialTraceEqualsCompatibilityTrace == true and
    .summary.allImplementedLeakCountersZero == true and
    .stopCondition.reached == true and
    ([.rows[].id] | unique | length) == 300
  ' "$work_root/deviation-matrix.json" >/dev/null
  jq -e '
    .publishable == false and
    .moduleDomain.staticEsm == "differential-pass" and
    .moduleDomain.bareCordis == "differential-pass-host-facade" and
    .moduleDomain.bareLoader == "not-implemented" and
    .environments.minimalEcmascript.status == "partial" and
    .environments.node.installed == false and
    .environments.web.installed == false
  ' "$crate_root/artifacts/module-environment-matrix.json" >/dev/null
}

conformance_stage() {
  source_matrix="$r5_root/artifacts/public-compatibility-matrix.json"
  fixture_manifest="$r5_root/artifacts/fixture-manifest.json"
  generated="$work_root/exact-conformance-matrix.json"
  node "$crate_root/scripts/generate-exact-conformance.mjs" \
    "$source_matrix" "$fixture_manifest" "$r5_root" \
    "$crate_root/artifacts/exact-evidence-manifest.json" \
    "$work_root/exact-evidence-receipt.json" "$generated"
  cmp "$generated" "$crate_root/artifacts/exact-conformance-matrix.json"
  node "$crate_root/scripts/validate-exact-conformance.mjs" \
    "$source_matrix" "$fixture_manifest" "$r5_root" \
    "$crate_root/artifacts/exact-evidence-manifest.json" \
    "$work_root/exact-evidence-receipt.json" "$generated" structure
  jq -e '
    .exactClaim == true and
    .summary.mandatoryRows == 293 and
    .summary.includedRows == 193 and
    .summary.minimalRuntimeRows == 167 and
    .summary.minimalTypeRows == 26 and
    .summary.outOfProfile == 100 and
    .summary.nodeRuntimeRows == 91 and
    .summary.nodeTypeRows == 9 and
    .summary.exactPassed == 193 and
    .summary.partialEvidence == 0 and
    .summary.notExecuted == 0 and
    .stopCondition.reached == false and
    .stopCondition.remainingIncludedRows == 0
  ' "$generated" >/dev/null
}

types_stage() {
  cmp "$crate_root/fixtures/type-contract.ts" "$r5_root/fixtures/type-contract.ts"
  local official_config="$work_root/tsconfig.official.json"
  node --input-type=module - "$crate_root" "$r5_root" "$official_config" <<'NODE'
import { writeFileSync } from 'node:fs'
import { resolve } from 'node:path'

const [crateRoot, r5Root, config] = process.argv.slice(2)
writeFileSync(config, JSON.stringify({
  extends: resolve(crateRoot, 'tsconfig.official.json'),
  compilerOptions: {
    paths: {
      cordis: [resolve(r5Root, 'cordis/packages/core/lib/index.d.ts')],
      '@cordisjs/loader': [resolve(r5Root, 'cordis/packages/loader/lib/index.d.ts')],
    },
  },
}))
NODE
  local official_root compiler input_manifest
  official_root=$(realpath "$r5_root/cordis")
  compiler="$official_root/node_modules/typescript/lib/_tsc.js"
  input_manifest="$crate_root/artifacts/r5-type-input-sha256.txt"
  (cd "$official_root" && sha256sum --check --quiet "$input_manifest")
  node "$compiler" -p "$official_config" --listFiles > "$work_root/r5-official-type-files.log"
  {
    awk -v root="$official_root" -v fixture="$crate_root/fixtures/type-contract.ts" '
      $0 == fixture { count++; next }
      index($0, root "/") == 1 { print substr($0, length(root) + 2); next }
      { print "unexpected official type input: " $0 > "/dev/stderr"; exit 1 }
      END { if (count != 1) exit 1 }
    ' "$work_root/r5-official-type-files.log" | sort
  } > "$work_root/r5-official-type-files.txt"
  awk '$2 !~ /\/_tsc\.js$/ { print $2 }' "$input_manifest" | sort \
    | diff -u - "$work_root/r5-official-type-files.txt"
  node "$compiler" -p "$crate_root/tsconfig.target.json"
}

full_public_stage() {
  cmp "$r5_root/fixtures/official-trace.json" "$crate_root/artifacts/official-full-public-trace.json"
  env -u R5_SCENARIO cargo test --locked -p cordis-js-exact-prototype --test full_public_surface
}

exact_stage() {
  source_stage
  cmp "$r5_root/fixtures/official-trace.json" "$crate_root/artifacts/official-full-public-trace.json"
  unset R5_SCENARIO
  node "$crate_root/scripts/assert-exact-environment.mjs"
  cargo test --locked -p cordis-js-exact-prototype -- --test-threads=1
  types_stage
  source_stage
  node "$crate_root/scripts/write-exact-evidence-receipt.mjs" \
    "$crate_root/artifacts/exact-evidence-manifest.json" \
    "$work_root/exact-evidence-receipt.json" \
    "$crate_root" "$r5_root/artifacts/fixture-manifest.json" "$r5_root" \
    specialty-suite-t036-t053 unchanged-r5-full-public \
    loader-public-behavior type-contract-differential
  conformance_stage
  node "$crate_root/scripts/validate-exact-conformance.mjs" \
    "$r5_root/artifacts/public-compatibility-matrix.json" \
    "$r5_root/artifacts/fixture-manifest.json" \
    "$r5_root" \
    "$crate_root/artifacts/exact-evidence-manifest.json" \
    "$work_root/exact-evidence-receipt.json" \
    "$work_root/exact-conformance-matrix.json" \
    require-exact
  node "$crate_root/scripts/test-exact-evidence-gate.mjs" \
    "$crate_root/scripts/validate-exact-conformance.mjs" \
    "$r5_root/artifacts/public-compatibility-matrix.json" \
    "$r5_root/artifacts/fixture-manifest.json" "$r5_root" \
    "$crate_root/artifacts/exact-evidence-manifest.json" \
    "$work_root/exact-evidence-receipt.json" \
    "$work_root/exact-conformance-matrix.json" \
    "$work_root/evidence-negative"
  if R5_SCENARIO=surface node "$crate_root/scripts/assert-exact-environment.mjs" 2>/dev/null; then
    echo "exact environment guard accepted inherited R5_SCENARIO" >&2
    return 1
  fi
}

case "$stage" in
  source) source_stage ;;
  test) test_stage ;;
  oracle) oracle_stage ;;
  actor) actor_stage ;;
  module) module_stage ;;
  tla) tla_stage ;;
  domain) domain_stage ;;
  virtual) virtual_stage ;;
  function) function_stage ;;
  component) component_stage ;;
  context-proxy) context_proxy_stage ;;
  service-identity) service_identity_stage ;;
  service-reentry) service_reentry_stage ;;
  service-shapes) service_shapes_stage ;;
  mixin-inject) mixin_inject_stage ;;
  service-replacement) service_replacement_stage ;;
  context-construction) context_construction_stage ;;
  child-registry) child_registry_stage ;;
  child-update-replace) child_update_replace_stage ;;
  child-self-dispose) child_self_dispose_stage ;;
  lifecycle-cleanup) lifecycle_cleanup_stage ;;
  config) config_stage ;;
  error-shapes) error_shapes_stage ;;
  source-map-diagnostics) source_map_diagnostics_stage ;;
  probe) probe_stage ;;
  matrix) matrix_stage ;;
  conformance) conformance_stage ;;
  types) types_stage ;;
  full-public) full_public_stage ;;
  exact) exact_stage ;;
  all)
    source_stage
    test_stage
    oracle_stage
    actor_stage
    module_stage
    tla_stage
    domain_stage
    virtual_stage
    function_stage
    component_stage
    context_proxy_stage
    service_identity_stage
    service_reentry_stage
    service_shapes_stage
    mixin_inject_stage
    service_replacement_stage
    context_construction_stage
    child_registry_stage
    child_update_replace_stage
    child_self_dispose_stage
    lifecycle_cleanup_stage
    config_stage
    error_shapes_stage
    source_map_diagnostics_stage
    probe_stage
    matrix_stage
    exact_stage
    ;;
  *)
    echo "unknown stage: $stage" >&2
    exit 2
    ;;
esac
