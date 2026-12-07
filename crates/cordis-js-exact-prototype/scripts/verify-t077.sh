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
  [[ $addon_after == "$addon_before" ]] || { echo "T077 changed system.node" >&2; return 1; }
  [[ $(git -C "$upstream" rev-parse HEAD) == "$expected" ]] || { echo "pinned DSH revision changed" >&2; return 1; }
  checkout_status=$(git -C "$upstream" status --porcelain) || return 1
  [[ -z $checkout_status ]] || { echo "T077 dirtied pinned DSH" >&2; return 1; }
}

if [[ ${CORDIS_T077_NIX_SHELL:-0} != 1 ]]; then
  rust_overlay=github:oxalica/rust-overlay/67f1944c7c99d8dbb57fa3d83043bc0a92cbcc56
  nixpkgs=github:NixOS/nixpkgs/5d2b81a7a3be3e2f832879028e4d60abbf58e9a0
  libclang_root=$(nix eval --raw "$nixpkgs#libclang.lib")
  exec nix shell "$rust_overlay#rust_1_98_1" "$nixpkgs#clang" "$nixpkgs#libclang" "$nixpkgs#chromium" -c \
    env CORDIS_T077_NIX_SHELL=1 LIBCLANG_PATH="$libclang_root/lib" bash "$script" "$upstream"
fi

[[ $(rustc --version) == 'rustc 1.98.1 '* ]] || { echo "T077 requires Rust 1.98.1" >&2; exit 1; }
[[ $(cargo --version) == 'cargo 1.98.1 '* ]] || { echo "T077 requires Cargo 1.98.1" >&2; exit 1; }

scratch=$(git rev-parse --show-toplevel)/.scratch
mkdir -p "$scratch"
receipt=$(mktemp -p "$scratch" t077-receipt.XXXXXX.json)
trap 'unlink "$receipt"' EXIT

CORDIS_T067_DSH_ROOT="$upstream" \
CORDIS_T067_CHROMIUM=$(command -v chromium) \
CORDIS_T067_NODE=$(command -v node) \
CORDIS_T077_WORKSPACE_FILES=1 \
CORDIS_T077_RECEIPT="$receipt" \
  cargo run --locked -j 1 -p cordis-js-exact-prototype --features dsh-host --bin cordis-rs-dsh-host || {
    status=$?
    verify_unchanged
    echo "T077 failed before workspace-files acceptance completed" >&2
    exit "$status"
  }

verify_unchanged
node --input-type=module - "$receipt" <<'EOF'
import { readFileSync } from 'node:fs'

const value = JSON.parse(readFileSync(process.argv[2], 'utf8'))
if (value.schemaVersion !== 1 || value.stage !== 'workspace-files') throw new Error('unexpected T077 receipt schema')
if (typeof value.sessionId !== 'string' || value.sessionId.length === 0) throw new Error('missing session identity')
if (value.officialUi?.filesPage !== true || value.officialUi?.directory !== true) throw new Error('official Files page did not browse the fixture')
if (value.officialUi?.textEntry !== 'hello.txt' || value.officialUi?.binaryEntry !== 'binary.bin') throw new Error('fixture entries were not rendered')
if (!value.officialUi?.previewText?.includes('T077 workspace text\nsecond line')
  || value.officialUi?.persistedAfterReload !== true) throw new Error('official preview/reload evidence missing')
const result = name => value.rpc?.[name]?.body?.result
const hasRpcId = id => typeof id === 'string' && id.length > 0
const exactBytes = (actual, expected) => Array.isArray(actual) && actual.length === expected.length
  && actual.every((byte, index) => byte === expected[index])
const textBytes = [...new TextEncoder().encode('T077 workspace text\nsecond line\n')]
const binaryBytes = [84, 48, 55, 55, 0, 98, 105, 110, 97, 114, 121, 255]
for (const [name, expected] of [['textBytes', textBytes], ['binaryBytes', binaryBytes]]) {
  const response = value.rpc?.[name]
  if (response?.status !== 200 || !hasRpcId(response.rpcId) || response.envelope?.rpcId !== response.rpcId
    || response.envelope?.result?.ok !== true || !exactBytes(response.data, expected)) {
    throw new Error(`${name} was not an exact byte response`)
  }
}
if (exactBytes([...textBytes, 0], textBytes) || exactBytes([0, ...textBytes], textBytes)
  || exactBytes([...binaryBytes, ...binaryBytes], binaryBytes)) {
  throw new Error('exact byte verifier admitted suffix, prefix, or repeated pollution')
}
if (result('missing')?.ok !== false || result('missing')?.error?.code !== 'workspace-file/not-found') throw new Error('missing path produced false success')
if (result('unreadable')?.ok !== false || result('unreadable')?.error?.code !== 'workspace-file/not-text') throw new Error('unreadable text produced false success')
const reload = value.officialUi?.reload
const request = reload?.request
const response = reload?.response
const exactReload = (candidateRequest, candidateResponse) => candidateRequest?.method === 'workspaceFiles/read'
  && hasRpcId(candidateRequest.rpcId)
  && candidateRequest.payload?.args?.workspaceFileScopeId === value.sessionId
  && candidateRequest.payload?.args?.path === 't077-workspace/hello.txt'
  && candidateResponse?.rpcId === candidateRequest.rpcId && candidateResponse?.result?.ok === true
  && candidateResponse.result.value?.text === 'T077 workspace text after reload\nchanged on host'
  && !candidateResponse.result.value.text.includes('T077 workspace text\nsecond line')
if (!exactReload(request, response)) {
  throw new Error('reload RPC identity or response correlation was not exact')
}
for (const [candidateRequest, candidateResponse] of [
  [{ ...request, method: 'workspaceFiles/stat' }, response],
  [{ ...request, payload: { args: { ...request.payload.args, workspaceFileScopeId: 'decoy' } } }, response],
  [{ ...request, payload: { args: { ...request.payload.args, path: 't077-workspace/other.txt' } } }, response],
  [request, { ...response, rpcId: 'decoy' }],
  [request, { ...response, result: { ok: true, value: { text: 'T077 workspace text\nsecond line' } } }],
]) {
  if (exactReload(candidateRequest, candidateResponse)) throw new Error('reload verifier admitted a decoy correlation')
}
if (reload?.beforeDigest !== '28753b7d2c4445f653d8799b5985bd6c9c38dea565827e4b58feb01e7d76d7a7'
  || reload?.afterDigest !== 'b2bf1e66c43a39d4022957069fe0596fbc9ca9508838ca1951cddf4f9bdc8578') {
  throw new Error('fixture content digests do not identify the before/after files')
}
if (value.terminal?.muxClosed !== true || value.terminal?.pageClosed !== true) throw new Error('browser transport remained open')
for (const name of ['instances', 'contextHandles', 'generationHandles', 'isolateHandles', 'unjoinedThreads']) {
  if (value.terminal?.[name] !== 0) throw new Error(`nonzero terminal ${name}: ${value.terminal?.[name]}`)
}
EOF

if [[ -n ${CORDIS_T077_OUTPUT_RECEIPT:-} ]]; then
  install -m 600 "$receipt" "$CORDIS_T077_OUTPUT_RECEIPT"
fi

echo "T077 proved official workspace browsing, text/byte reads, typed failures, reload, and terminal cleanup"
