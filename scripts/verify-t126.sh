#!/usr/bin/env bash
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"

assert_test_inventory() {
  local inventory="$1"
  shift
  local expected
  for expected in "$@"; do
    if ! grep -Fqx "$expected: test" <<<"$inventory"; then
      printf 'missing required T126 test: %s\n' "$expected" >&2
      exit 1
    fi
  done
}

matrix_inventory="$(cargo test --locked -p cordis-executor --features experimental-foreign \
  --test portable_event_matrix_t106 -- --list)"
assert_test_inventory "$matrix_inventory" \
  one_loader_graph_exercises_all_nine_real_event_query_adapter_cells \
  one_loader_graph_exercises_all_nine_real_around_adapter_cells

native_inventory="$(cargo test --locked -p cordis-executor \
  --features experimental-foreign --test portable_event -- --list)"
assert_test_inventory "$native_inventory" \
  suspended_foreign_waterfall_is_generation_owned_and_cancelled_by_disposal \
  cancelled_suspend_cancels_and_joins_without_poisoning_the_generation \
  restart_joins_the_old_suspension_before_the_replacement_generation_runs

v8_inventory="$(cargo test --locked -p cordis-js-exact-prototype \
  --features test-support --test portable_event_v8 -- --list)"
assert_test_inventory "$v8_inventory" \
  generated_v8_query_domain_and_plain_throw_keep_distinct_kinds_and_exact_receipts \
  active_v8_query_actor_termination_keeps_panic_receipt_and_healthy_peer \
  unavailable_and_closed_v8_query_around_ports_keep_lifecycle_diagnostics_and_receipts \
  active_generated_v8_waterfall_hard_interrupt_joins_the_suspended_generation \
  active_generated_v8_waterfall_caller_cancellation_drains_its_suspension \
  active_generated_v8_waterfall_restart_joins_the_suspended_generation \
  active_generated_v8_waterfall_dispose_joins_the_suspended_generation \
  active_generated_v8_waterfall_shutdown_joins_the_suspended_generation \
  cancelling_an_in_flight_v8_listener_releases_the_actor_and_generation \
  cancelling_an_in_flight_v8_around_listener_releases_its_continuation \
  v8_listener_control_is_stale_after_restart_and_replacement_is_distinct_and_usable \
  same_domain_v8_around_reentry_is_refused_instead_of_deadlocking

wasm_inventory="$(cargo test --locked -p cordis-executor --features experimental-foreign \
  --features test-support --test portable_event_wasm -- --list)"
assert_test_inventory "$wasm_inventory" \
  active_generated_wasm_waterfall_caller_cancellation_drains_its_suspension \
  active_generated_wasm_waterfall_restart_joins_the_suspended_generation \
  active_generated_wasm_waterfall_dispose_joins_the_suspended_generation \
  active_generated_wasm_waterfall_hard_interrupt_joins_the_suspended_generation \
  active_generated_wasm_waterfall_shutdown_joins_the_suspended_generation \
  wasm_around_listener_uses_core_next_once_and_releases_its_continuation \
  caller_cancellation_reclaims_the_wasm_continuation_without_disposing_its_generation \
  hard_interrupt_reclaims_an_in_flight_wasm_continuation_and_tail \
  cancelling_wasm_query_releases_event_work_and_store_generation

cargo test --locked -p cordis-executor --features experimental-foreign \
  --test portable_event_matrix_t106 \
  one_loader_graph_exercises_all_nine_real_event_query_adapter_cells \
  -- --exact --test-threads=1

cargo test --locked -p cordis-executor --features experimental-foreign \
  --test portable_event \
  suspended_foreign_waterfall_is_generation_owned_and_cancelled_by_disposal \
  -- --exact --test-threads=1

cargo test --locked -p cordis-executor --features experimental-foreign \
  --test portable_event \
  cancelled_suspend_cancels_and_joins_without_poisoning_the_generation \
  -- --exact --test-threads=1

cargo test --locked -p cordis-executor --features experimental-foreign \
  --test portable_event \
  restart_joins_the_old_suspension_before_the_replacement_generation_runs \
  -- --exact --test-threads=1

cargo test --locked -p cordis-js-exact-prototype --features test-support \
  --test portable_event_v8 \
  generated_v8_query_domain_and_plain_throw_keep_distinct_kinds_and_exact_receipts \
  -- --exact --test-threads=1

cargo test --locked -p cordis-js-exact-prototype --features test-support \
  --test portable_event_v8 \
  active_v8_query_actor_termination_keeps_panic_receipt_and_healthy_peer \
  -- --exact --test-threads=1

cargo test --locked -p cordis-js-exact-prototype --features test-support \
  --test portable_event_v8 \
  unavailable_and_closed_v8_query_around_ports_keep_lifecycle_diagnostics_and_receipts \
  -- --exact --test-threads=1

cargo test --locked -p cordis-js-exact-prototype --features test-support \
  --test portable_event_v8 \
  active_generated_v8_waterfall_hard_interrupt_joins_the_suspended_generation \
  -- --exact --test-threads=1

cargo test --locked -p cordis-js-exact-prototype --features test-support \
  --test portable_event_v8 \
  active_generated_v8_waterfall_caller_cancellation_drains_its_suspension \
  -- --exact --test-threads=1

cargo test --locked -p cordis-js-exact-prototype --features test-support \
  --test portable_event_v8 \
  active_generated_v8_waterfall_restart_joins_the_suspended_generation \
  -- --exact --test-threads=1

cargo test --locked -p cordis-js-exact-prototype --features test-support \
  --test portable_event_v8 \
  active_generated_v8_waterfall_dispose_joins_the_suspended_generation \
  -- --exact --test-threads=1

cargo test --locked -p cordis-js-exact-prototype --features test-support \
  --test portable_event_v8 \
  active_generated_v8_waterfall_shutdown_joins_the_suspended_generation \
  -- --exact --test-threads=1

cargo test --locked -p cordis-js-exact-prototype --features test-support \
  --test portable_event_v8 \
  cancelling_an_in_flight_v8_listener_releases_the_actor_and_generation \
  -- --exact --test-threads=1

cargo test --locked -p cordis-js-exact-prototype --features test-support \
  --test portable_event_v8 \
  cancelling_an_in_flight_v8_around_listener_releases_its_continuation \
  -- --exact --test-threads=1

cargo test --locked -p cordis-js-exact-prototype --features test-support \
  --test portable_event_v8 \
  v8_listener_control_is_stale_after_restart_and_replacement_is_distinct_and_usable \
  -- --exact --test-threads=1

cargo test --locked -p cordis-js-exact-prototype --features test-support \
  --test portable_event_v8 \
  same_domain_v8_around_reentry_is_refused_instead_of_deadlocking \
  -- --exact --test-threads=1

cargo test --locked -p cordis-executor --features experimental-foreign \
  --test portable_event_matrix_t106 \
  one_loader_graph_exercises_all_nine_real_around_adapter_cells \
  -- --exact --test-threads=1

cargo test --locked -p cordis-executor --features experimental-foreign \
  --test portable_event_wasm \
  active_generated_wasm_waterfall_caller_cancellation_drains_its_suspension \
  -- --exact --test-threads=1

cargo test --locked -p cordis-executor --features experimental-foreign \
  --test portable_event_wasm \
  active_generated_wasm_waterfall_restart_joins_the_suspended_generation \
  -- --exact --test-threads=1

cargo test --locked -p cordis-executor --features experimental-foreign \
  --test portable_event_wasm \
  active_generated_wasm_waterfall_dispose_joins_the_suspended_generation \
  -- --exact --test-threads=1

cargo test --locked -p cordis-executor --features experimental-foreign \
  --test portable_event_wasm \
  active_generated_wasm_waterfall_hard_interrupt_joins_the_suspended_generation \
  -- --exact --test-threads=1

cargo test --locked -p cordis-executor --features experimental-foreign \
  --test portable_event_wasm \
  active_generated_wasm_waterfall_shutdown_joins_the_suspended_generation \
  -- --exact --test-threads=1

cargo test --locked -p cordis-executor --features experimental-foreign \
  --test portable_event_wasm \
  wasm_around_listener_uses_core_next_once_and_releases_its_continuation \
  -- --exact --test-threads=1

cargo test --locked -p cordis-executor --features experimental-foreign \
  --test portable_event_wasm \
  caller_cancellation_reclaims_the_wasm_continuation_without_disposing_its_generation \
  -- --exact --test-threads=1

cargo test --locked -p cordis-executor --features experimental-foreign \
  --test portable_event_wasm \
  hard_interrupt_reclaims_an_in_flight_wasm_continuation_and_tail \
  -- --exact --test-threads=1

cargo test --locked -p cordis-executor --features experimental-foreign \
  --test portable_event_wasm \
  cancelling_wasm_query_releases_event_work_and_store_generation \
  -- --exact --test-threads=1

rg -q 'portable_event_waterfall_next_already_used' \
  crates/cordis-loader/tests/loader_polyglot_suite/polyglot_conformance_matrix.rs
rg -Uq 'assert_eq!\(\s*receipt\.codec_failure\.receipt,\s*receipt\.replacement_provider_id\s*\)' \
  crates/cordis-loader/tests/loader_polyglot_suite/polyglot_conformance_matrix.rs
rg -Uq 'assert_eq!\(\s*receipt\.panic_failure\.receipt,\s*receipt\.replacement_provider_id\s*\)' \
  crates/cordis-loader/tests/loader_polyglot_suite/polyglot_conformance_matrix.rs
rg -q 'old_control_stale' \
  crates/cordis-loader/tests/loader_polyglot_suite/polyglot_conformance_matrix.rs

bash scripts/verify-t127.sh bindings

git diff --check
