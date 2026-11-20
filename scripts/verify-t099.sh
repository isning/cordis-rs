#!/usr/bin/env bash
set -euo pipefail
repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"
out="$repo_root/target/t099"
mkdir -p "$out"

# T099 reuses the fixed T098 provenance gate rather than rebuilding a
# self-consistent receipt from mutable local metadata.
bash scripts/verify-t098.sh
cp target/t098/manifest.log "$out/matrix.log"
cp target/t098/receipt.log "$out/provenance.log"

: > "$out/lifecycle.log"
for name in \
  generated_wasm_stream_waiting_sender_joins_provider_disposal \
  generated_wasm_stream_hard_interrupt_joins_waiting_sender_and_preserves_peer \
  generated_wasm_stream_caller_cancel_releases_waiting_send \
  harness_shutdown_joins_pending_source_control_receive_after_zero_credit_checkpoint; do
  cargo test --locked -p cordis-wasm-prototype --features test-support --test portable_wasm \
    "$name" -- --exact --nocapture 2>&1 | tee -a "$out/lifecycle.log"
done
cargo test --locked -p cordis-executor --features experimental-foreign \
  --test portable_capability_native caller_cancel_and_provider_teardown_have_one_terminal_winner \
  -- --exact --nocapture 2>&1 | tee -a "$out/lifecycle.log"
cargo test --locked -p cordis-executor --features experimental-foreign \
  --test portable_capability_native successful_provider_result_is_retained_as_completed_not_cancellation \
  -- --exact
cargo test --locked -p cordis-core --features 'internal-api experimental-foreign' --lib terminal_
cargo test --locked -p cordis-core --features 'internal-api experimental-foreign' \
  --lib release_winning_between_precheck_and_child_admission_refuses_the_child
cargo test --locked -p cordis-core --features 'internal-api experimental-foreign' \
  --lib stale_serialized_generation_wins_over_reentry_for_start_and_stream
cargo test --locked -p cordis-core --features 'internal-api experimental-foreign' --lib \
  capability::tests::stream_bilateral_admission_refusal_retains_typed_zero_contender_terminal \
  -- --exact

node scripts/verify-t128-manifest.mjs "$out/matrix.log"
node scripts/verify-t099-receipt.mjs "$out/matrix.log" "$out/lifecycle.log" "$out/provenance.log" | tee "$out/receipt.log"
node crates/cordis-js-exact-prototype/scripts/generate-portable-echo.mjs --check
node crates/cordis-wasm-prototype/scripts/generate-portable-echo-wasm.mjs --check
node crates/cordis-wasm-prototype/scripts/generate-portable-abi-wit.mjs --check
node crates/cordis-executor/scripts/generate-portable-event.mjs --check
bash -n scripts/verify-t099.sh
node --check scripts/verify-t099-receipt.mjs
grep -Fq 'Core-owned' docs/prototypes/t099-backpressure-cancellation.md
git diff --check
