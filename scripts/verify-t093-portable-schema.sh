#!/usr/bin/env bash
set -euo pipefail
repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"

node crates/cordis-js-exact-prototype/scripts/generate-portable-echo.mjs --check
node crates/cordis-executor/scripts/generate-portable-echo-wasm.mjs --check
node crates/cordis-executor/scripts/generate-portable-abi-wit.mjs --check
node crates/cordis-executor/scripts/generate-portable-event.mjs --check
bash scripts/build-component-fixtures.sh rust --verify

run_exact() {
  local name="$1"
  shift
  local output
  output="$(cargo test --locked "$@" "$name" -- --exact)" || return
  printf '%s\n' "$output"
  grep -Fxq "test $name ... ok" <<<"$output" || {
    echo "T093 required test did not pass: $name" >&2
    return 1
  }
}

run_exact generated_contract_digests_match_the_canonical_event_schema \
  -p cordis-executor --features experimental-foreign --test portable_event
run_exact native_consumer_rejects_schema_invalid_output_from_external_provider \
  -p cordis-executor --features experimental-foreign --test portable_event
run_exact descriptor_operation_identity_and_shape_mismatch_fail_before_activation \
  -p cordis-executor --features experimental-foreign --test component_lifecycle
run_exact malformed_native_packets_never_cross_service_or_event_guest_boundaries \
  -p cordis-executor --features experimental-foreign --test component_lifecycle
run_exact one_catalog_load_plan_owns_all_nine_generated_capability_cells \
  -p cordis-executor --features experimental-foreign --test portable_wasm

expect_no_match() {
  local status=0
  rg -n "$@" || status=$?
  [[ "$status" -eq 1 ]]
}

expect_no_match 'JSON\.parse|JSON\.stringify' \
  crates/cordis-js-exact-prototype/fixtures/portable/generated-*.mjs
expect_no_match 'schemaSha256:\s*Array\(32\)\.fill\((9|10|48)\)|schema_sha256:\s*vec!\[(9|10|48);\s*32\]' \
  crates/cordis-js-exact-prototype/fixtures/portable/generated-* \
  crates/cordis-executor/fixtures/rust-guest/src/generated_*
git diff --check
node scripts/verify-t093-schema.mjs
