#!/usr/bin/env bash
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
stage="${1:-all}"

require_test() {
  local inventory="$1"
  local name="$2"
  grep -Fxq "$name: test" <<<"$inventory" || {
    echo "T128 required test is absent: $name" >&2
    return 1
  }
}

verify_inventory() {
  cd "$repo_root"
  local wasm_inventory v8_inventory native_inventory core_inventory
  wasm_inventory="$(cargo test --locked -p cordis-wasm-prototype --features test-support \
    --test portable_wasm -- --list)"
  v8_inventory="$(cargo test --locked -p cordis-js-exact-prototype --features test-support \
    --test portable_capability_v8 -- --list)"
  native_inventory="$(cargo test --locked -p cordis-executor --features experimental-foreign \
    --test portable_capability_native -- --list)"
  core_inventory="$(cargo test --locked -p cordis-core \
    --features 'internal-api experimental-foreign' --lib -- --list)"
  test "$(grep -c ': test$' <<<"$wasm_inventory")" -eq 32
  test "$(grep -c ': test$' <<<"$v8_inventory")" -eq 5
  test "$(grep -c ': test$' <<<"$native_inventory")" -eq 25
  require_test "$core_inventory" \
    capability::tests::portable_call_moves_one_stream_half_and_cross_generation_credit_unblocks_send
  grep -Fq 'every transferred stream task and half joins before provider release' \
    crates/cordis-core/src/capability/tests.rs || {
    echo "T128 stream-transfer join barrier assertion is absent" >&2
    return 1
  }
  for name in \
    generated_capability_adapters_complete_all_nine_provider_consumer_cells \
    one_catalog_load_plan_owns_all_nine_generated_capability_cells \
    wasm_source_callback_ledger_rejects_extra_or_wrong_entry \
    generated_wasm_stream_waiting_sender_joins_provider_disposal \
    generated_wasm_stream_hard_interrupt_joins_waiting_sender_and_preserves_peer \
    generated_wasm_stream_restart_stales_old_sender_without_rebinding \
    generated_wasm_stream_controller_restart_and_interrupt_require_fresh_bootstrap \
    generated_rust_stream_controller_restart_and_interrupt_require_fresh_bootstrap \
    generated_v8_stream_controller_restart_and_interrupt_require_fresh_bootstrap \
    generated_wasm_stream_caller_cancel_releases_waiting_send \
    harness_shutdown_joins_zero_credit_sender \
    harness_shutdown_joins_pending_source_control_receive_after_zero_credit_checkpoint \
    provider_restart_stales_retained_wasm_capability_representations_without_rebinding \
    real_wasm_operation_cancellation_and_provider_teardown_share_one_terminal_outcome \
    generated_wasm_cleanup_error_reaches_the_core_terminal_receipt \
    generated_wasm_cleanup_trap_reaches_the_core_terminal_receipt \
    hard_interrupt_closes_generated_operation_state \
    hard_interrupt_closes_generated_zero_credit_stream_state; do
    require_test "$wasm_inventory" "$name"
  done
  node scripts/verify-t130-stream-control.mjs
  for name in \
    same_actor_capability_recursion_is_rejected_before_callback_work \
    matrix_source_transfers_into_retaining_provider_and_completes_after_trigger \
    callback_failures_return_exact_receipts_and_outer_turn_recovers; do
    require_test "$v8_inventory" "$name"
  done
  for name in \
    native_capability_move_future_stream_and_terminal_cleanup_are_core_owned \
    generated_adapter_cleanup_uses_the_production_occurrence_seam \
    provider_restart_stales_the_old_occurrence_without_rebinding \
    caller_cancel_and_provider_teardown_have_one_terminal_winner; do
    require_test "$native_inventory" "$name"
  done
}

verify_bindings() {
  cd "$repo_root"
  node crates/cordis-js-exact-prototype/scripts/generate-portable-echo.mjs --check
  node crates/cordis-wasm-prototype/scripts/generate-portable-echo-wasm.mjs --check
  bash scripts/build-component-fixtures.sh rust --verify
  if command -v sha256sum >/dev/null 2>&1; then
    sha256_check=(sha256sum -c -)
  else
    sha256_check=(shasum -a 256 -c -)
  fi
  "${sha256_check[@]}" <<'HASHES'
6e2b38940b6a1b52ffbde6064c26e57db60becd01eead4ce60bf69802581c027  crates/cordis-js-exact-prototype/fixtures/portable/echo.contract.json
af2985ce527c5fa45d56bbeb253253dd2582113b9b1729d61e273b29660aeca6  crates/cordis-js-exact-prototype/fixtures/portable/generated-echo.mjs
c30fee12a94739d58589dadd3d1f98483de5efb646d9c5893b2d5128bade9ff7  crates/cordis-js-exact-prototype/fixtures/portable/generated_echo.rs
15e0f5eb44255954b224f8c2dfc2fb7ed53f3906bd7785736b90c0109e8ce870  crates/cordis-wasm-prototype/fixtures/rust-guest/src/generated_echo.rs
8cc23fd02080d5f2b81ed0c30305d6783778d896dc5a9514ed036b104d297687  crates/cordis-wasm-prototype/tests/fixtures/rust-guest.component.wasm
HASHES
}

verify_tests() {
  cd "$repo_root"
  cargo test --locked -p cordis-wasm-prototype --features test-support \
    --test portable_wasm \
    generated_capability_adapters_complete_all_nine_provider_consumer_cells \
    -- --exact
  local manifest_log="$repo_root/target/t128-capability-manifest.log"
  cargo test --locked -p cordis-wasm-prototype --features test-support \
    --test portable_wasm \
    one_catalog_load_plan_owns_all_nine_generated_capability_cells \
    -- --exact --nocapture 2>&1 | tee "$manifest_log"
  node scripts/verify-t128-manifest.mjs "$manifest_log"
  cargo test --locked -p cordis-wasm-prototype --features test-support \
    --test portable_wasm \
    wasm_source_callback_ledger_rejects_extra_or_wrong_entry \
    -- --exact
  cargo test --locked -p cordis-core \
    --features 'internal-api experimental-foreign' --lib \
    capability::tests::portable_call_moves_one_stream_half_and_cross_generation_credit_unblocks_send \
    -- --exact
  cargo test --locked -p cordis-wasm-prototype --features test-support \
    --test portable_wasm \
    generated_wasm_stream_waiting_sender_joins_provider_disposal \
    -- --exact
  cargo test --locked -p cordis-wasm-prototype --features test-support \
    --test portable_wasm \
    generated_wasm_stream_hard_interrupt_joins_waiting_sender_and_preserves_peer \
    -- --exact
  cargo test --locked -p cordis-wasm-prototype --features test-support \
    --test portable_wasm \
    generated_wasm_stream_restart_stales_old_sender_without_rebinding \
    -- --exact
  cargo test --locked -p cordis-wasm-prototype --features test-support \
    --test portable_wasm \
    generated_wasm_stream_caller_cancel_releases_waiting_send \
    -- --exact
  cargo test --locked -p cordis-wasm-prototype --features test-support \
    --test portable_wasm \
    generated_wasm_stream_controller_restart_and_interrupt_require_fresh_bootstrap \
    -- --exact
  for name in \
    generated_rust_stream_controller_restart_and_interrupt_require_fresh_bootstrap \
    generated_v8_stream_controller_restart_and_interrupt_require_fresh_bootstrap; do
    cargo test --locked -p cordis-wasm-prototype --features test-support \
      --test portable_wasm "$name" -- --exact
  done
  cargo test --locked -p cordis-wasm-prototype --features test-support \
    --test portable_wasm \
    harness_shutdown_joins_zero_credit_sender \
    -- --exact
  cargo test --locked -p cordis-wasm-prototype --features test-support \
    --test portable_wasm \
    harness_shutdown_joins_pending_source_control_receive_after_zero_credit_checkpoint \
    -- --exact
  for name in \
    provider_restart_stales_retained_wasm_capability_representations_without_rebinding \
    real_wasm_operation_cancellation_and_provider_teardown_share_one_terminal_outcome \
    generated_wasm_cleanup_error_reaches_the_core_terminal_receipt \
    generated_wasm_cleanup_trap_reaches_the_core_terminal_receipt \
    hard_interrupt_closes_generated_operation_state \
    hard_interrupt_closes_generated_zero_credit_stream_state; do
    cargo test --locked -p cordis-wasm-prototype --features test-support \
      --test portable_wasm "$name" -- --exact
  done
  for name in \
    same_actor_capability_recursion_is_rejected_before_callback_work \
    matrix_source_transfers_into_retaining_provider_and_completes_after_trigger \
    callback_failures_return_exact_receipts_and_outer_turn_recovers; do
    cargo test --locked -p cordis-js-exact-prototype --features test-support \
      --test portable_capability_v8 "$name" -- --exact
  done
  for name in \
    native_capability_move_future_stream_and_terminal_cleanup_are_core_owned \
    generated_adapter_cleanup_uses_the_production_occurrence_seam \
    provider_restart_stales_the_old_occurrence_without_rebinding \
    caller_cancel_and_provider_teardown_have_one_terminal_winner; do
    cargo test --locked -p cordis-executor --features experimental-foreign \
      --test portable_capability_native "$name" -- --exact
  done
}

case "$stage" in
  inventory) verify_inventory ;;
  bindings) verify_bindings ;;
  tests) verify_inventory; verify_tests ;;
  all)
    verify_inventory
    verify_bindings
    verify_tests
    ;;
  *) echo "usage: $0 [all|inventory|bindings|tests]" >&2; exit 2 ;;
esac
