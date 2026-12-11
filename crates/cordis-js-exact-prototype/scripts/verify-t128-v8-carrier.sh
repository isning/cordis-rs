#!/usr/bin/env bash
set -euo pipefail

repo_root="$(git rev-parse --show-toplevel)"
cd "$repo_root"

node crates/cordis-js-exact-prototype/scripts/generate-portable-echo.mjs --check
cargo test --locked -p cordis-js-exact-prototype \
  --test portable_capability_v8 \
  capability_call_crosses_two_v8_actors_with_core_owned_transfer_and_credit \
  -- --exact
cargo check --locked -p cordis-js-exact-prototype --all-targets
git diff --check
