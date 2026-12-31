#!/usr/bin/env bash
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
stage="${1:-all}"
run_id="${CORDIS_WASM_GATE_RUN_ID:-t092}"
log_dir="$repo_root/target/wasm-stage/$run_id"

case "$stage" in
  all|fixtures|tests|report|self-test) ;;
  *) echo "usage: $0 [all|fixtures|tests|report|self-test]" >&2; exit 2 ;;
esac
case "$run_id" in
  .*|*[!A-Za-z0-9._-]*)
    echo "verify-wasm-stage: invalid run id: $run_id" >&2
    exit 2
    ;;
esac
mkdir -p "$log_dir"

run_stage() {
  local name="$1"
  shift
  local log="$log_dir/$name.log"
  if "$@" >"$log" 2>&1; then
    printf 'PASS %s (log: %s)\n' "$name" "$log"
  else
    local status=$?
    printf 'FAIL %s (exit %d, log: %s)\n' "$name" "$status" "$log" >&2
    tail -n 20 "$log" >&2
    return "$status"
  fi
}

verify_fixtures() {
  cd "$repo_root"
  bash scripts/build-component-fixtures.sh all --verify
}

verify_tests() {
  cd "$repo_root"
  node crates/cordis-wasm-prototype/scripts/generate-portable-echo-wasm.mjs --check || return $?
  node crates/cordis-executor/scripts/generate-portable-event.mjs --check || return $?
  cargo test --locked -p cordis-wasm-prototype --features test-support \
    --test component_loader \
    --test shared_engine_store \
    --test component_lifecycle \
    --test trusted_profile_t090 \
    --test wasi_host_passthrough \
    --test portable_wasm \
    --test portable_wasm_provider \
    --test portable_matrix_t106 \
    --test portable_event_wasm \
    -- --test-threads=1 || return $?
  cargo test --locked -p cordis-wasm-prototype --lib \
    contract_registration_tests::generated_guest_registration_projects_disposed_snapshot_as_wit_stale_generation \
    -- --exact || return $?
  cargo test --locked -p cordis-wasm-prototype --lib \
    contract_registration_tests::capability_errors_preserve_core_semantic_identity_at_wit \
    -- --exact || return $?
  cargo test --locked -p cordis-wasm-prototype --lib \
    explicit_wit_ -- --test-threads=1 || return $?
  cargo test --locked -p cordis-wasm-prototype --lib \
    terminal_ -- --test-threads=1 || return $?
}

sha256_check() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum -c -
  else
    shasum -a 256 -c -
  fi
}

verify_report() {
  cd "$repo_root"
  local rust_sha256="${CORDIS_WASM_EXPECTED_RUST_SHA256:-8cc23fd02080d5f2b81ed0c30305d6783778d896dc5a9514ed036b104d297687}"
  local wit_sha256="${CORDIS_WASM_EXPECTED_WIT_SHA256:-e384f25a454c83b0ea4d51248df1f36d71addc8d2de39953077ac6306626c73f}"
  sha256_check <<HASHES || return $?
a52a2c8a80b013b8375456b5cb278089c1ef369b35faee1f1211be3ee5e7ba9f  crates/cordis-wasm-prototype/tests/fixtures/c-guest.component.wasm
$rust_sha256  crates/cordis-wasm-prototype/tests/fixtures/rust-guest.component.wasm
307124554b3d0890f4358e990b0b0c56a9480b7fead13d44be5479c9a3f09323  crates/cordis-wasm-prototype/tests/fixtures/wasi-guest.component.wasm
$wit_sha256  crates/cordis-wasm-prototype/wit/world.wit
HASHES
  local inventory
  inventory="$(cargo test --locked -p cordis-wasm-prototype --features test-support \
    --test component_loader \
    --test shared_engine_store \
    --test component_lifecycle \
    --test trusted_profile_t090 \
    --test wasi_host_passthrough \
    --test portable_wasm \
    --test portable_wasm_provider \
    --test portable_matrix_t106 \
    --test portable_event_wasm \
    -- --list)" || return $?
  test "$(grep -c ': test$' <<<"$inventory")" -eq 99 || return $?
  for evidence in \
    actor_bridges_real_core_services_query_and_waterfall \
    c_component_uses_the_same_wit_and_cordis_lifecycle \
    trusted_profile_configuration_has_no_policy_or_budget_inputs \
    workload_above_the_removed_packet_node_budget_succeeds \
    trusted_wasi_imports_prepare_without_a_cordis_authorization_layer \
    network_error_probe_preserves_the_exact_official_wasi_error_code \
    cancelled_wasi_activation_releases_its_real_resource_table \
    hard_interrupt_reclaims_only_the_target_generation \
    harness_shutdown_disposes_the_roster_and_reclaims_every_store \
    wasm_query_consumer_reaches_native_listener_through_core_event_store \
    store_local_listener_representation_cannot_remove_a_peer_store_registration \
    wasm_generated_contract_mismatch_preserves_core_refusal \
    wasm_query_preserves_generated_listener_failure_identity \
    wasm_generated_codec_rejects_forbidden_output_with_exact_identity \
    wasm_around_listener_uses_core_next_once_and_releases_its_continuation \
    wasm_listener_capability_removes_exact_occurrence_and_repeated_remove_is_typed \
    wasm_retained_listener_is_stale_during_roster_shutdown_and_reaches_zero \
    stale_remove_withdraws_observation_before_the_store_drops \
    wasm_around_preserves_downstream_domain_panic_and_generated_codec_failures \
    wasm_waterfall_tail_failure_resumes_and_releases_the_suspension \
    wasm_waterfall_tail_trap_settles_core_panic_and_releases_the_suspension \
    wasm_waterfall_consumer_resumes_its_tail_with_the_around_transformed_packet \
    hard_interrupt_reclaims_an_in_flight_wasm_continuation_and_tail \
    caller_cancellation_reclaims_the_wasm_continuation_without_disposing_its_generation \
    cancelling_wasm_query_releases_event_work_and_store_generation \
    active_component_callback_uses_its_retained_generation_context \
    hard_interrupt_revokes_a_retained_context_and_drains_its_active_callback \
    active_generated_wasm_waterfall_caller_cancellation_drains_its_suspension \
    active_generated_wasm_waterfall_restart_joins_the_suspended_generation \
    active_generated_wasm_waterfall_dispose_joins_the_suspended_generation \
    active_generated_wasm_waterfall_hard_interrupt_joins_the_suspended_generation \
    active_generated_wasm_waterfall_shutdown_joins_the_suspended_generation \
    active_generated_wasm_waterfall_second_resume_is_typed_already_used; do
    grep -Fxq "$evidence: test" <<<"$inventory" || return $?
  done
  local v8_inventory
  v8_inventory="$(cargo test --locked -p cordis-js-exact-prototype \
    --features test-support --test portable_event_v8 -- --list)" || return $?
  for evidence in \
    active_generated_v8_waterfall_caller_cancellation_drains_its_suspension \
    active_generated_v8_waterfall_restart_joins_the_suspended_generation \
    active_generated_v8_waterfall_shutdown_joins_the_suspended_generation \
    active_generated_v8_waterfall_hard_interrupt_joins_the_suspended_generation \
    active_generated_v8_waterfall_second_resume_is_typed_already_used; do
    grep -Fxq "$evidence: test" <<<"$v8_inventory" || return $?
  done
  grep -Fq "v8_listener_control_is_stale_after_restart_and_replacement_is_distinct_and_usable: test" <<<"$v8_inventory" || return $?
  grep -Fq "v8_around_preserves_the_original_downstream_invocation_failure: test" <<<"$v8_inventory" || return $?
  grep -Fq "wasm_consumer_retains_one_exact_native_occurrence: test" <<<"$inventory" || return $?
  grep -Fq "two_stores_share_one_executor_without_blocking_each_other: test" <<<"$inventory" || return $?
  grep -Fq "one_store_refuses_self_reentry_instead_of_deadlocking: test" <<<"$inventory" || return $?
  grep -Fq "generated_wasm_binding_matches_the_canonical_contract_digest: test" <<<"$inventory" || return $?
  grep -Fq "generated_wasm_cleanup_error_reaches_the_core_terminal_receipt: test" <<<"$inventory" || return $?
  grep -Fq "generated_wasm_cleanup_trap_reaches_the_core_terminal_receipt: test" <<<"$inventory" || return $?
  grep -Fq "generated_wasm_waterfall_consumer_hard_interrupt_reclaims_its_adapter_ledger: test" <<<"$inventory" || return $?
  grep -Fq "wasm_waterfall_tail_failure_resumes_and_releases_the_suspension: test" <<<"$inventory" || return $?
  grep -Fq "wasm_waterfall_tail_trap_settles_core_panic_and_releases_the_suspension: test" <<<"$inventory" || return $?
  grep -Fq "real_wasm_operation_cancellation_and_provider_teardown_share_one_terminal_outcome: test" <<<"$inventory" || return $?
  grep -Fq "provider_restart_stales_retained_wasm_capability_representations_without_rebinding: test" <<<"$inventory" || return $?
  grep -Fq "provider_restart_stales_retained_wasm_stream_halves_without_rebinding: test" <<<"$inventory" || return $?
  grep -Fq "wasm_provider_publishes_one_exact_occurrence_for_native_consumers: test" <<<"$inventory" || return $?
  grep -Fq "hard_interrupt_reclaims_an_in_flight_wasm_provider_callback: test" <<<"$inventory" || return $?
  grep -Fq "wasm_listener_trap_retains_core_panic_classification: test" <<<"$inventory" || return $?
  grep -Fq "hard_interrupt_reclaims_an_in_flight_wasm_event_listener: test" <<<"$inventory" || return $?
  local search_status=0
  rg -n \
    'PortableInvocationOrigin|admit_invocation|downcast_ref::<[^>]*Invocation' \
    crates/cordis-core crates/cordis-executor crates/cordis-js-exact-prototype \
    crates/cordis-wasm-prototype || search_status=$?
  if [[ "$search_status" -eq 0 ]]; then
    echo "verify-wasm-stage: endpoint-visible invocation topology escaped Core" >&2
    return 1
  fi
  [[ "$search_status" -eq 1 ]] || return "$search_status"
  for ticket in T083 T084 T085 T086 T087 T088 T089 T090 T091 T092; do
    grep -q "$ticket" docs/prototypes/t092-wasm-stage-gate.md || return $?
  done
  grep -q '^## Stop conditions$' docs/prototypes/t092-wasm-stage-gate.md || return $?
}

verify_self_test() {
  cd "$repo_root"
  local wrong_sha="0000000000000000000000000000000000000000000000000000000000000000"
  if CORDIS_WASM_GATE_RUN_ID="${run_id}-negative" \
    CORDIS_WASM_EXPECTED_RUST_SHA256="$wrong_sha" \
    bash "$repo_root/scripts/verify-wasm-stage.sh" report >/dev/null 2>&1; then
    echo "verify-wasm-stage: wrong report hash unexpectedly passed" >&2
    return 1
  fi
  local report_log="$repo_root/target/wasm-stage/${run_id}-negative/report.log"
  grep -Fxq 'crates/cordis-wasm-prototype/tests/fixtures/rust-guest.component.wasm: FAILED'     "$report_log"
}

case "$stage" in
  fixtures) run_stage fixtures verify_fixtures ;;
  tests) run_stage tests verify_tests ;;
  report) run_stage report verify_report ;;
  self-test) run_stage self-test verify_self_test ;;
  all)
    run_stage fixtures verify_fixtures
    run_stage tests verify_tests
    run_stage report verify_report
    run_stage self-test verify_self_test
    ;;
esac
