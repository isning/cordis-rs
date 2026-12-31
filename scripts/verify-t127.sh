#!/usr/bin/env bash
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
stage="${1:-all}"

verify_bindings() {
  cd "$repo_root"
  node crates/cordis-executor/scripts/generate-portable-event.mjs --check
  bash scripts/build-component-fixtures.sh rust --verify
  if command -v sha256sum >/dev/null 2>&1; then
    sha256_check=(sha256sum -c -)
  else
    sha256_check=(shasum -a 256 -c -)
  fi
  "${sha256_check[@]}" <<'HASHES'
e384f25a454c83b0ea4d51248df1f36d71addc8d2de39953077ac6306626c73f  crates/cordis-wasm-prototype/wit/world.wit
8f56adf744f9f3974002d75ffb804a8a5472092a6b0d38fbe8e272c770441a40  crates/cordis-executor/fixtures/portable/generated_lookup.rs
6ddbf5086424b1eab3f5cb17a3639b1ef9d27da9dd90291a335c36c6863da9c3  crates/cordis-js-exact-prototype/fixtures/portable/generated-lookup.mjs
e9373bb7dbee2a0895663ba3f94996adef7405882bd73f9a109b9a8cdbadfd37  crates/cordis-wasm-prototype/fixtures/rust-guest/src/generated_lookup_event.rs
8cc23fd02080d5f2b81ed0c30305d6783778d896dc5a9514ed036b104d297687  crates/cordis-wasm-prototype/tests/fixtures/rust-guest.component.wasm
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
