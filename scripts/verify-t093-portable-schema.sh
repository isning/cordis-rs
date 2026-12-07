#!/usr/bin/env bash
set -euo pipefail
repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"

node crates/cordis-js-exact-prototype/scripts/generate-portable-echo.mjs --check
node crates/cordis-wasm-prototype/scripts/generate-portable-echo-wasm.mjs --check
node crates/cordis-wasm-prototype/scripts/generate-portable-abi-wit.mjs --check
node crates/cordis-executor/scripts/generate-portable-event.mjs --check
bash scripts/build-component-fixtures.sh rust --verify
node scripts/verify-t093-schema.mjs

cargo test --locked -p cordis-executor --features experimental-foreign \
  --test portable_event generated_contract_digests_match_the_canonical_event_schema -- --exact
cargo test --locked -p cordis-executor --features experimental-foreign \
  --test portable_event native_consumer_rejects_schema_invalid_output_from_external_provider -- --exact
cargo test --locked -p cordis-wasm-prototype --test component_lifecycle \
  descriptor_operation_identity_and_shape_mismatch_fail_before_activation -- --exact
cargo test --locked -p cordis-wasm-prototype --test component_lifecycle \
  malformed_native_packets_never_cross_service_or_event_guest_boundaries -- --exact
cargo test --locked -p cordis-wasm-prototype --features test-support --test portable_wasm \
  one_catalog_load_plan_owns_all_nine_generated_capability_cells -- --exact

! rg -n 'JSON\.parse|JSON\.stringify' \
  crates/cordis-js-exact-prototype/fixtures/portable/generated-*.mjs
! rg -n 'schemaSha256:\s*Array\(32\)\.fill\((9|10|48)\)|schema_sha256:\s*vec!\[(9|10|48);\s*32\]' \
  crates/cordis-js-exact-prototype/fixtures/portable/generated-* \
  crates/cordis-wasm-prototype/fixtures/rust-guest/src/generated_*
git diff --check
