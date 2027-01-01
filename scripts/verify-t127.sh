#!/usr/bin/env bash
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
stage="${1:-all}"

verify_bindings() {
  cd "$repo_root"
  node crates/cordis-foreign/scripts/generate-portable-event.mjs --check
  bash scripts/build-component-fixtures.sh rust --verify
}

verify_tests() {
  cd "$repo_root"
  cargo test --locked -p cordis-js-exact-prototype --features test-support \
    --test portable_event_v8
  cargo test --locked -p cordis-executor --features experimental-foreign \
    --test portable_event_wasm \
    --test portable_event_matrix_t106 -- --test-threads=1
}

verify_report() {
  cd "$repo_root"
  node scripts/verify-t127-structured.mjs
  rg -F 'own<listener-registration>' crates/cordis-plugin-abi/wit/cordis-plugin.wit
  rg -F 'resume_invocation' crates/cordis-foreign/src/foreign.rs
  rg -F 'v8_listener_control_is_stale_after_restart_and_replacement_is_distinct_and_usable' \
    crates/cordis-backend-v8/tests/v8_runtime_suite/portable_event_v8.rs
  rg -F 'wasm_listener_capability_removes_exact_occurrence_and_repeated_remove_is_typed' \
    crates/cordis-backend-wasm/tests/wasm_runtime_suite/wasm_component_executor.rs
}

case "$stage" in
  bindings) verify_bindings ;;
  tests) verify_tests ;;
  report) verify_report ;;
  all)
    verify_bindings
    verify_tests
    verify_report
    ;;
  *) echo "usage: $0 [all|bindings|tests|report]" >&2; exit 2 ;;
esac
