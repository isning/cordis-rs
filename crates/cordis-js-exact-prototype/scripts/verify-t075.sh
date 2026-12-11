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
  [[ $addon_after == "$addon_before" ]] || { echo "T075 changed system.node" >&2; return 1; }
  [[ $(git -C "$upstream" rev-parse HEAD) == "$expected" ]] || { echo "pinned DSH revision changed" >&2; return 1; }
  checkout_status=$(git -C "$upstream" status --porcelain) || return 1
  [[ -z $checkout_status ]] || { echo "T075 dirtied pinned DSH" >&2; return 1; }
}

if [[ ${CORDIS_T075_NIX_SHELL:-0} != 1 ]]; then
  rust_overlay=github:oxalica/rust-overlay/67f1944c7c99d8dbb57fa3d83043bc0a92cbcc56
  nixpkgs=github:NixOS/nixpkgs/5d2b81a7a3be3e2f832879028e4d60abbf58e9a0
  libclang_root=$(nix eval --raw "$nixpkgs#libclang.lib")
  exec nix shell "$rust_overlay#rust_1_98_1" "$nixpkgs#clang" "$nixpkgs#libclang" "$nixpkgs#chromium" -c \
    env CORDIS_T075_NIX_SHELL=1 LIBCLANG_PATH="$libclang_root/lib" bash "$script" "$upstream"
fi

[[ $(rustc --version) == 'rustc 1.98.1 '* ]] || { echo "T075 requires Rust 1.98.1" >&2; exit 1; }
[[ $(cargo --version) == 'cargo 1.98.1 '* ]] || { echo "T075 requires Cargo 1.98.1" >&2; exit 1; }

scratch=$(git rev-parse --show-toplevel)/.scratch
mkdir -p "$scratch"
receipt=$(mktemp -p "$scratch" t075-receipt.XXXXXX.json)
trap 'unlink "$receipt"' EXIT

CORDIS_T067_DSH_ROOT="$upstream" \
CORDIS_T067_CHROMIUM=$(command -v chromium) \
CORDIS_T067_NODE=$(command -v node) \
CORDIS_T075_PROMPT_RECEIPT=1 \
CORDIS_T075_RECEIPT="$receipt" \
  cargo run --locked -j 1 -p cordis-js-exact-prototype --features dsh-host --bin cordis-rs-dsh-host || {
    status=$?
    verify_unchanged
    echo "T075 failed before prompt receipt acceptance completed" >&2
    exit "$status"
  }

verify_unchanged
node --input-type=module - "$receipt" <<'EOF'
import { readFileSync } from 'node:fs'

const value = JSON.parse(readFileSync(process.argv[2], 'utf8'))
if (value.schemaVersion !== 1 || value.stage !== 'prompt-receipt') throw new Error('unexpected T075 receipt schema')
if (typeof value.sessionId !== 'string' || value.sessionId.length === 0) throw new Error('missing session identity')
if (typeof value.requestId !== 'string' || value.requestId.length === 0) throw new Error('missing prompt request identity')
if (value.receipt?.accepted !== true) throw new Error('Host did not accept prompt')
if (value.durableUser?.requestId !== value.requestId) throw new Error('durable user event has the wrong request identity')
if (value.durableUser?.rendered !== true || value.durableUser?.persistedAfterReload !== true) {
  throw new Error('durable user message was not rendered and persisted')
}
if (value.assistantReplyObserved !== false) throw new Error('T075 unexpectedly depended on an assistant reply')
if (value.terminal?.muxClosed !== true || value.terminal?.pageClosed !== true) throw new Error('browser transport remained open')
for (const name of ['instances', 'contextHandles', 'generationHandles', 'isolateHandles', 'unjoinedThreads']) {
  if (value.terminal?.[name] !== 0) throw new Error(`nonzero terminal ${name}: ${value.terminal?.[name]}`)
}
EOF

if [[ -n ${CORDIS_T075_OUTPUT_RECEIPT:-} ]]; then
  install -m 600 "$receipt" "$CORDIS_T075_OUTPUT_RECEIPT"
fi

echo "T075 proved original prompt acceptance, exact receipt correlation, durable user history, and terminal cleanup"
