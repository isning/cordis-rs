#!/usr/bin/env bash
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"
cd "$repo_root"

test_file="crates/cordis-js-exact-prototype/tests/portable_capability_v8.rs"
lifecycle_file="crates/cordis-js-exact-prototype/tests/t129_v8_park_lifecycle.rs"
scheduler_files=(
  crates/cordis-js-exact-prototype/src/actor/portable_provider.rs
  crates/cordis-js-exact-prototype/src/actor/run_loop/portable_calls.rs
)

rg -q 'tokio::select!' "${scheduler_files[@]}"
if rg -n '@v8-receipt|String\(error\.receipt\)' crates/cordis-js-exact-prototype/src; then
  echo 'T129 receipts must use the structured portable envelope' >&2
  exit 1
fi
if rg -n 'sleep\(|interval\(|recv_timeout|try_recv' "${scheduler_files[@]}"; then
  echo 'T129 scheduler must not use polling or timeout correctness' >&2
  exit 1
fi
if rg -n 'block_on\(evaluate_portable_provider_callback' "${scheduler_files[@]}"; then
  echo 'T129 nested callbacks must use the event-driven turn scheduler' >&2
  exit 1
fi

main_tests=(
  capability_call_crosses_two_v8_actors_with_core_owned_transfer_and_credit
  callback_failures_return_exact_receipts_and_outer_turn_recovers
  one_domain_reports_actor_local_representations_for_two_runtimes
  same_actor_capability_recursion_is_rejected_before_callback_work
)
lifecycle_tests=(
  cancelled_spawn_does_not_orphan_the_parked_callback
  dispose_joins_parked_callback_and_new_source_replaces_stale_occurrence
  hard_interrupt_claims_parked_generation_and_keeps_actor_healthy
  restart_joins_parked_callback_and_replacement_remains_healthy
  shutdown_joins_parked_callback_before_actor_terminal_barrier
  unrelated_close_waits_behind_parked_turn_without_cancelling_it
  unrelated_read_waits_behind_parked_turn_without_cancelling_it
)

main_inventory="$(cargo test -p cordis-js-exact-prototype \
  --test portable_capability_v8 -- --list)"
lifecycle_inventory="$(cargo test -p cordis-js-exact-prototype --features test-support \
  --test t129_v8_park_lifecycle -- --list)"
[[ "$(grep -c ': test$' <<<"$main_inventory")" -eq "${#main_tests[@]}" ]]
[[ "$(grep -c ': test$' <<<"$lifecycle_inventory")" -eq "${#lifecycle_tests[@]}" ]]

for test_name in "${main_tests[@]}"; do
  grep -qx "$test_name: test" <<<"$main_inventory"
  cargo test -p cordis-js-exact-prototype --test portable_capability_v8 \
    "$test_name" -- --exact --test-threads=1
done
for test_name in "${lifecycle_tests[@]}"; do
  grep -qx "$test_name: test" <<<"$lifecycle_inventory"
  cargo test -p cordis-js-exact-prototype --features test-support \
    --test t129_v8_park_lifecycle "$test_name" -- --exact --test-threads=1
done
cargo test -p cordis-executor --features experimental-foreign \
  --test generation_handles \
  cloned_generation_waiters_broadcast_replacement_and_disposal_claims \
  -- --exact --test-threads=1
cargo test -p cordis-executor --features experimental-foreign \
  --test generation_handles \
  late_old_generation_subscriber_observes_completed_replacement \
  -- --exact --test-threads=1
