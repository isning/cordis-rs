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
  [[ $addon_after == "$addon_before" ]] || { echo "T076 changed system.node" >&2; return 1; }
  [[ $(git -C "$upstream" rev-parse HEAD) == "$expected" ]] || { echo "pinned DSH revision changed" >&2; return 1; }
  checkout_status=$(git -C "$upstream" status --porcelain) || return 1
  [[ -z $checkout_status ]] || { echo "T076 dirtied pinned DSH" >&2; return 1; }
}

if [[ ${CORDIS_T076_NIX_SHELL:-0} != 1 ]]; then
  rust_overlay=github:oxalica/rust-overlay/67f1944c7c99d8dbb57fa3d83043bc0a92cbcc56
  nixpkgs=github:NixOS/nixpkgs/5d2b81a7a3be3e2f832879028e4d60abbf58e9a0
  libclang_root=$(nix eval --raw "$nixpkgs#libclang.lib")
  exec nix shell "$rust_overlay#rust_1_98_1" "$nixpkgs#clang" "$nixpkgs#libclang" "$nixpkgs#chromium" -c \
    env CORDIS_T076_NIX_SHELL=1 LIBCLANG_PATH="$libclang_root/lib" bash "$script" "$upstream"
fi

[[ $(rustc --version) == 'rustc 1.98.1 '* ]] || { echo "T076 requires Rust 1.98.1" >&2; exit 1; }
[[ $(cargo --version) == 'cargo 1.98.1 '* ]] || { echo "T076 requires Cargo 1.98.1" >&2; exit 1; }

node "$(dirname "$script")/test-t076-stream-selector.mjs"

scratch=$(git rev-parse --show-toplevel)/.scratch
mkdir -p "$scratch"
receipt=$(mktemp -p "$scratch" t076-receipt.XXXXXX.json)
trap 'unlink "$receipt"' EXIT

CORDIS_T067_DSH_ROOT="$upstream" \
CORDIS_T067_CHROMIUM=$(command -v chromium) \
CORDIS_T067_NODE=$(command -v node) \
CORDIS_T076_STREAM_REPLY=1 \
CORDIS_T076_RECEIPT="$receipt" \
  cargo run --locked -j 1 -p cordis-js-exact-prototype --features dsh-host --bin cordis-rs-dsh-host || {
    status=$?
    verify_unchanged
    echo "T076 failed before streamed reply acceptance completed" >&2
    exit "$status"
  }

verify_unchanged
node --input-type=module - "$receipt" <<'EOF'
import { readFileSync } from 'node:fs'

const value = JSON.parse(readFileSync(process.argv[2], 'utf8'))
if (value.schemaVersion !== 1 || value.stage !== 'streamed-assistant-reply') throw new Error('unexpected T076 receipt schema')
for (const name of ['sessionId', 'requestId']) {
  if (typeof value[name] !== 'string' || value[name].length === 0) throw new Error(`missing ${name}`)
}
for (const name of ['socketRequestId', 'streamId']) {
  if (typeof value.mux?.[name] !== 'string' || value.mux[name].length === 0) throw new Error(`missing mux ${name}`)
}
if (value.mux?.promptObserved !== true || value.mux?.decoyRejected !== true) throw new Error('wrong prompt/mux correlation')
if (value.mux?.selectorIdentity !== 'received/same-socket/exact-session-stream/v1') throw new Error('wrong stream selector')
if (value.mux?.candidateDecoyCount !== 1 || value.mux?.selectedDecoyCount !== 0) throw new Error('decoy evidence was not discriminating')
if (JSON.stringify(value.stream?.deltas) !== JSON.stringify(['T074 ', 'model reply'])) throw new Error('wrong ordered deltas')
if (JSON.stringify(value.stream?.usage) !== JSON.stringify({ inputTokens: 7, outputTokens: 4, totalTokens: 11 })) throw new Error('wrong usage')
if (JSON.stringify(value.stream?.finish) !== JSON.stringify({ kind: 'stop' })) throw new Error('wrong finish reason')
if (value.durableAssistant?.messageCount !== 1 || value.durableAssistant?.renderCount !== 1
  || value.durableAssistant?.reloadCount !== 1) throw new Error('assistant reply is not one durable rendered message')
if (value.terminal?.muxClosed !== true || value.terminal?.pageClosed !== true) throw new Error('browser transport remained open')
for (const name of ['instances', 'contextHandles', 'generationHandles', 'isolateHandles', 'unjoinedThreads']) {
  if (value.terminal?.[name] !== 0) throw new Error(`nonzero terminal ${name}: ${value.terminal?.[name]}`)
}
EOF

if [[ -n ${CORDIS_T076_OUTPUT_RECEIPT:-} ]]; then
  install -m 600 "$receipt" "$CORDIS_T076_OUTPUT_RECEIPT"
fi

echo "T076 proved ordered streamed reply, exact mux correlation, one durable assistant message, and terminal cleanup"
