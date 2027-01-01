#!/usr/bin/env bash
set -euo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
cd "$root"

stream_transfer_body=$(sed -n \
  '/async fn portable_call_moves_one_stream_half_and_cross_generation_credit_unblocks_send/,/^#\[tokio::test/p' \
  crates/cordis-core/src/capability/tests.rs)
grep -Fq 'wait_for_portable_stream_waiters(1, 0)' <<<"$stream_transfer_body"
if grep -Fq 'tokio::task::yield_now' <<<"$stream_transfer_body" \
  || grep -Fq 'for _ in 0..100' <<<"$stream_transfer_body"; then
  echo 'T131 cross-generation credit readiness regressed to polling' >&2
  exit 1
fi
core_inventory=$(cargo test --locked -p cordis-core --lib --features \
  'internal-api experimental-foreign' -- --list)
for name in \
  capability::tests::portable_call_moves_one_stream_half_and_cross_generation_credit_unblocks_send \
  fiber::era::tests::failed_successor_joins_pending_domain_retirement_before_returning
do
  grep -Fxq "$name: test" <<<"$core_inventory"
done
for name in \
  retained_retirement_is_completed_when_the_final_member_releases \
  concurrent_retirement_callers_join_one_completion \
  failure_and_panic_are_retained_for_every_joiner
do
  grep -Fq "plugin::runtime_domain_retirement_tests::$name: test" <<<"$core_inventory"
done
loader_inventory=$(cargo test --locked -p cordis-loader --test shutdown -- --list)
for name in \
  real_load_outcome_shutdown_is_reverse_attempt_all_then_domains \
  caller_cancellation_cannot_abandon_committed_harness_shutdown \
  shutdown_wins_concurrent_restart_and_dispose_and_joins_one_barrier \
  shutdown_claims_the_complete_roster_before_the_first_member_drains \
  domain_panic_is_contained_in_its_receipt_and_later_domains_still_shutdown \
  fiber_does_not_publish_disposed_before_domain_retirement_completes
do
  grep -Fq "$name: test" <<<"$loader_inventory"
done

harness_stream_body=$(sed -n \
  '/^async fn run_harness_stream_shutdown/,/^#\[tokio::test/p' \
  crates/cordis-conformance/tests/cross_backend_suite/wasm_sdk_dual_build.rs)
grep -Fq 'wait_for_portable_stream_waiters(1, 0)' <<<"$harness_stream_body"
if grep -Fq 'tokio::task::yield_now' <<<"$harness_stream_body" \
  || grep -Fq 'while snapshot' <<<"$harness_stream_body"; then
  echo 'T131 harness stream readiness regressed to polling' >&2
  exit 1
fi

matrix_inventory=$(cargo test --locked -p cordis-executor --features experimental-foreign \
  --test portable_wasm -- --list)
for name in \
  harness_shutdown_joins_zero_credit_sender \
  harness_shutdown_joins_pending_source_control_receive_after_zero_credit_checkpoint \
  one_catalog_load_plan_owns_all_nine_generated_capability_cells
do
  grep -Fq "$name: test" <<<"$matrix_inventory"
done

v8_inventory=$(cargo test --locked -p cordis-js-exact-prototype --features test-support \
  --test t129_v8_park_lifecycle -- --list)
grep -Fq \
  "harness_shutdown_joins_real_parked_v8_callback_before_domain_shutdown: test" \
  <<<"$v8_inventory"
grep -Fq \
  "shared_v8_domain_retires_only_after_every_outcome_and_direct_member_end: test" \
  <<<"$v8_inventory"

cargo test --locked -p cordis-core --lib --features 'internal-api experimental-foreign' \
  runtime_domain_retirement_tests
cargo test --locked -p cordis-core --lib --features 'internal-api experimental-foreign' \
  capability::tests::portable_call_moves_one_stream_half_and_cross_generation_credit_unblocks_send -- --exact
cargo test --locked -p cordis-core --lib --features 'internal-api experimental-foreign' \
  fiber::era::tests::failed_successor_joins_pending_domain_retirement_before_returning -- --exact
cargo test --locked -p cordis-loader --test shutdown -- --test-threads=1
cargo test --locked -p cordis-executor --features experimental-foreign --test portable_wasm \
  harness_shutdown_joins_zero_credit_sender -- --exact
cargo test --locked -p cordis-executor --features experimental-foreign --test portable_wasm \
  harness_shutdown_joins_pending_source_control_receive_after_zero_credit_checkpoint -- --exact
cargo test --locked -p cordis-executor --features experimental-foreign --test portable_wasm \
  one_catalog_load_plan_owns_all_nine_generated_capability_cells -- --exact
cargo test --locked -p cordis-js-exact-prototype --features test-support \
  --test t129_v8_park_lifecycle \
  harness_shutdown_joins_real_parked_v8_callback_before_domain_shutdown -- --exact
cargo test --locked -p cordis-js-exact-prototype --features test-support \
  --test t129_v8_park_lifecycle \
  shared_v8_domain_retires_only_after_every_outcome_and_direct_member_end -- --exact
