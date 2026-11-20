#!/usr/bin/env bash
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
stage="${1:-all}"

verify_bindings() {
  cd "$repo_root"
  node crates/cordis-executor/scripts/generate-portable-event.mjs --check
  bash scripts/build-component-fixtures.sh rust --verify
  sha256sum -c - <<'HASHES'
2f50d1670fbf5a0cbf8e69d429d766291a2ffc46d8d49cf710365837d38107c6  crates/cordis-wasm-prototype/wit/world.wit
3107492f6f191347a471c386649e7db6d23f6355d9e41e0461860cdde1e130c3  crates/cordis-executor/fixtures/portable/generated_lookup.rs
4e162c4473f3e4aab6af0f5b6eb3d384546fa78ca85efc86716274548c75e136  crates/cordis-js-exact-prototype/fixtures/portable/generated-lookup.mjs
4172715f0d2a2ca8d6e0f7c28118ae151c821713e19fb2e5d7e1f622cfbe22bc  crates/cordis-wasm-prototype/fixtures/rust-guest/src/generated_lookup_event.rs
405df3b5d4a2d1b533c3f8a8617f98a55800c837e1a56be3c5a63d58d5f64f06  crates/cordis-wasm-prototype/tests/fixtures/rust-guest.component.wasm
HASHES
}

verify_tests() {
  cd "$repo_root"
  cargo test --locked -p cordis-js-exact-prototype --features test-support \
    --test portable_event_v8
  cargo test --locked -p cordis-wasm-prototype --features test-support \
    --test portable_event_wasm \
    --test portable_event_matrix_t106 -- --test-threads=1
}

verify_report() {
  cd "$repo_root"
  node scripts/verify-t127-structured.mjs
  rg -F 'own<listener-registration>' crates/cordis-wasm-prototype/wit/world.wit
  rg -F 'resume_invocation' crates/cordis-executor/src/foreign.rs
  rg -F 'v8_listener_control_is_stale_after_restart_and_replacement_is_distinct_and_usable' \
    crates/cordis-js-exact-prototype/tests/portable_event_v8.rs
  rg -F 'wasm_listener_capability_removes_exact_occurrence_and_repeated_remove_is_typed' \
    crates/cordis-wasm-prototype/tests/portable_event_wasm.rs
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
