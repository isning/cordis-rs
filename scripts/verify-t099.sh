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
run_exact() {
  local name="$1"
  shift
  local log="$out/${name##*::}.log"
  cargo test --locked "$@" "$name" -- --exact 2>&1 | tee "$log"
  node --input-type=module - "$log" "$name" <<'NODE'
import { readFileSync } from 'node:fs'
import { assertExactResult } from './scripts/exact-conformance-evidence.mjs'
assertExactResult(readFileSync(process.argv[2], 'utf8'), process.argv[3])
NODE
}
run_exact successful_provider_result_is_retained_as_completed_not_cancellation \
  -p cordis-executor --features experimental-foreign --test portable_capability_native
cargo test --locked -p cordis-core --features 'internal-api experimental-foreign' \
  --lib terminal_ 2>&1 | tee "$out/core-terminal.log"
for name in terminal_readiness_observed_after_publication_cannot_lose_wakeup \
  terminal_finalizer_claim_has_exactly_one_winner \
  terminal_receipt_freezes_at_barrier_and_ignores_late_contenders \
  terminal_receipt_waits_for_cleanup_and_journal_replacement_release; do
  grep -Fxq "test capability::tests::$name ... ok" "$out/core-terminal.log"
done
for name in release_winning_between_precheck_and_child_admission_refuses_the_child \
  stale_serialized_generation_wins_over_reentry_for_start_and_stream \
  stream_bilateral_admission_refusal_retains_typed_zero_contender_terminal; do
  run_exact "capability::tests::$name" \
    -p cordis-core --features 'internal-api experimental-foreign' --lib
done

node scripts/verify-t099-receipt.mjs "$out/matrix.log" "$out/lifecycle.log" "$out/provenance.log" | tee "$out/receipt.log"
node crates/cordis-js-exact-prototype/scripts/generate-portable-echo.mjs --check
node crates/cordis-wasm-prototype/scripts/generate-portable-echo-wasm.mjs --check
node crates/cordis-wasm-prototype/scripts/generate-portable-abi-wit.mjs --check
node crates/cordis-executor/scripts/generate-portable-event.mjs --check
bash -n scripts/verify-t099.sh
node --check scripts/verify-t099-receipt.mjs
grep -Fq 'Core-owned' docs/prototypes/t099-backpressure-cancellation.md
git diff --check
