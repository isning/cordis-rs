#!/usr/bin/env bash
set -euo pipefail
script=$(realpath "${BASH_SOURCE[0]}")

[[ $# -eq 1 ]] || { echo "usage: $0 <pinned-deepseek-harness-checkout>" >&2; exit 2; }
upstream=$(realpath "$1")
cd "$(dirname "$script")/../../.."
expected=fcc0ad462172522aaf5c93a7b2e01f6b9f0b0159
[[ $(git -C "$upstream" rev-parse HEAD) == "$expected" ]] || { echo "unexpected DSH commit" >&2; exit 1; }
checkout_status=$(git -C "$upstream" status --porcelain)
[[ -z $checkout_status ]] || { echo "pinned DSH checkout is dirty" >&2; exit 1; }

addon="$upstream/native/system/packages/linux-x64/bin/glibc/system.node"
source "$(dirname "$script")/t074-t077-addon-authority.sh"
addon_before=$(sha256sum "$addon")
[[ ${addon_before%% *} == "$expected_addon_sha256" ]] || {
  echo "unexpected pinned system.node digest" >&2
  exit 1
}

verify_unchanged() {
  local addon_after checkout_status
  addon_after=$(sha256sum "$addon") || return 1
  [[ $addon_after == "$addon_before" ]] || { echo "T074 changed system.node" >&2; return 1; }
  checkout_status=$(git -C "$upstream" status --porcelain) || return 1
  [[ -z $checkout_status ]] || { echo "T074 dirtied pinned DSH" >&2; return 1; }
}

if [[ ${CORDIS_T074_NIX_SHELL:-0} != 1 ]]; then
  rust_overlay=github:oxalica/rust-overlay/67f1944c7c99d8dbb57fa3d83043bc0a92cbcc56
  nixpkgs=github:NixOS/nixpkgs/5d2b81a7a3be3e2f832879028e4d60abbf58e9a0
  libclang_root=$(nix eval --raw "$nixpkgs#libclang.lib")
  exec nix shell "$rust_overlay#rust_1_98_1" "$nixpkgs#clang" "$nixpkgs#libclang" "$nixpkgs#chromium" -c \
    env CORDIS_T074_NIX_SHELL=1 LIBCLANG_PATH="$libclang_root/lib" \
    bash "$script" "$upstream"
fi

[[ $(rustc --version) == 'rustc 1.98.1 '* ]] || {
  echo "T074 verifier requires repository Rust 1.98.1" >&2
  exit 1
}
[[ $(cargo --version) == 'cargo 1.98.1 '* ]] || {
  echo "T074 verifier requires repository Cargo 1.98.1" >&2
  exit 1
}

if ! rg -q 'fn default_cordis_module_omits_the_dispatch_abandonment_control\(' \
    crates/cordis-js-exact-prototype/src/v8_host.rs ||
   ! rg -q 'fn closed_once_response_channels_return_the_original_error_and_retire_exact_metadata\(' \
    crates/cordis-js-exact-prototype/tests/listener_routing_differential.rs; then
  echo 'T074_FAILURE stage=listener-regression-input missing=historical-default-surface-or-closed-once-probe' >&2
  exit 1
fi

# The session graph depends on exact once-listener retirement. Exercise both
# closed response-channel branches behind the non-default test-support feature
# before starting the default-feature browser acceptance.
cargo test --locked -j 1 -p cordis-js-exact-prototype --lib \
  v8_host::default_surface_tests::default_cordis_module_omits_the_dispatch_abandonment_control -- \
  --exact
cargo test --locked -j 1 -p cordis-js-exact-prototype \
  --features test-support \
  --test listener_routing_differential \
  closed_once_response_channels_return_the_original_error_and_retire_exact_metadata -- \
  --exact

scratch=$(git rev-parse --show-toplevel)/.scratch
mkdir -p "$scratch"
receipt=$(mktemp -p "$scratch" t074-receipt.XXXXXX.json)
trap 'unlink "$receipt"' EXIT

CORDIS_T067_DSH_ROOT="$upstream" \
CORDIS_T067_CHROMIUM=$(command -v chromium) \
CORDIS_T067_NODE=$(command -v node) \
CORDIS_T074_SESSIONS=1 \
CORDIS_T074_RECEIPT="$receipt" \
  cargo run --locked -j 1 -p cordis-js-exact-prototype --features dsh-host --bin cordis-rs-dsh-host || {
    status=$?
    verify_unchanged
    echo "T074 remains blocked before the Chromium session acceptance completed" >&2
    exit "$status"
  }

node --input-type=module - "$receipt" <<'EOF'
import { readFileSync } from 'node:fs'

const receipt = JSON.parse(readFileSync(process.argv[2], 'utf8'))
const required = [
  'session-create', 'prompt', 'user', 'stream', 'reply', 'history',
  'tree', 'mux-close', 'page-close', 'terminal-zero',
]
if (receipt.schemaVersion !== 1) throw new Error('unexpected T074 receipt schema')
const names = Object.keys(receipt.milestones ?? {}).sort()
if (JSON.stringify(names) !== JSON.stringify([...required].sort())) {
  throw new Error(`unexpected T074 milestone manifest: ${JSON.stringify(names)}`)
}
for (const name of required) {
  if (receipt.milestones[name] !== true) throw new Error(`T074 milestone failed: ${name}`)
}
EOF

verify_unchanged
if [[ -n ${CORDIS_T074_OUTPUT_RECEIPT:-} ]]; then
  install -m 600 "$receipt" "$CORDIS_T074_OUTPUT_RECEIPT"
fi

echo "T074 proved the unchanged official session UI through the linked Rust Host"
