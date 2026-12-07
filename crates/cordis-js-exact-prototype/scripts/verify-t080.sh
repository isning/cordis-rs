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

chunk="$upstream/packages/client/ui-sidebar-terminal/lib/client.terminal.js"
chunk_before=$(sha256sum "$chunk")
verify_unchanged() {
  [[ $(sha256sum "$chunk") == "$chunk_before" ]] || { echo "T080 changed the official lazy chunk" >&2; return 1; }
  local checkout_status
  [[ $(git -C "$upstream" rev-parse HEAD) == "$expected" ]] || { echo "pinned DSH revision changed" >&2; return 1; }
  checkout_status=$(git -C "$upstream" status --porcelain) || return 1
  [[ -z $checkout_status ]] || { echo "T080 dirtied pinned DSH" >&2; return 1; }
}

if [[ ${CORDIS_T080_NIX_SHELL:-0} != 1 ]]; then
  rust_overlay=github:oxalica/rust-overlay/67f1944c7c99d8dbb57fa3d83043bc0a92cbcc56
  nixpkgs=github:NixOS/nixpkgs/5d2b81a7a3be3e2f832879028e4d60abbf58e9a0
  clang_root=$(nix eval --raw "$nixpkgs#clang")
  libclang_root=$(nix eval --raw "$nixpkgs#libclang.lib")
  compiler_runtime=$(nix eval --raw "$nixpkgs#stdenv.cc.cc.lib")
  exec nix shell "$rust_overlay#rust_1_98_1" "$nixpkgs#clang" "$nixpkgs#libclang" "$nixpkgs#chromium" -c \
    env CORDIS_T080_NIX_SHELL=1 LIBCLANG_PATH="$libclang_root/lib" \
      CC="$clang_root/bin/clang" CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER="$clang_root/bin/clang" \
      CORDIS_DSH_CXX_RUNTIME_LIB="$compiler_runtime/lib" bash "$script" "$upstream"
fi

[[ $(rustc --version) == 'rustc 1.98.1 '* ]] || { echo "T080 requires Rust 1.98.1" >&2; exit 1; }
[[ $(cargo --version) == 'cargo 1.98.1 '* ]] || { echo "T080 requires Cargo 1.98.1" >&2; exit 1; }

scratch=$(git rev-parse --show-toplevel)/.scratch
mkdir -p "$scratch"
node_executable=${CORDIS_T080_NODE_EXECUTABLE:-}
if [[ -z $node_executable ]]; then
  node_executable=$(pnpm --store-dir "$scratch/pnpm-store" --config.auto-install-peers=false \
    dlx --package=node-linux-x64@24.21.0 node -p 'process.execPath' | awk '/^\// { print; exit }')
fi
[[ -x $node_executable ]] || { echo "pinned Node 24.21.0 executable is unavailable" >&2; exit 1; }
[[ $("$node_executable" --version) == v24.21.0 ]] || { echo "T080 requires Node v24.21.0" >&2; exit 1; }

receipt=$(mktemp -p "$scratch" t080-receipt.XXXXXX.json)
trap 'unlink "$receipt"' EXIT

# Execute the built Host directly so Cargo cannot supply a loader path.
host=$(cargo build --locked -j 1 -p cordis-js-exact-prototype --features dsh-host \
  --bin cordis-rs-dsh-host --message-format=json-render-diagnostics | \
  "$node_executable" --input-type=module -e '
    import { createInterface } from "node:readline";
    let executable;
    for await (const line of createInterface({ input: process.stdin })) {
      const message = JSON.parse(line);
      if (message.reason === "compiler-artifact" && message.target.name === "cordis-rs-dsh-host") {
        executable = message.executable;
      }
    }
    if (!executable) process.exit(1);
    console.log(executable);
  ')
CORDIS_T067_DSH_ROOT="$upstream" CORDIS_T067_CHROMIUM=$(command -v chromium) \
CORDIS_T067_NODE="$node_executable" CORDIS_JS_NODE_EXECUTABLE="$node_executable" \
CORDIS_T080_PLUGIN_LAZY=1 CORDIS_T080_RECEIPT="$receipt" \
  env -u LD_LIBRARY_PATH -u CORDIS_JS_NODE_PTY_ADDON "$host" || {
    status=$?; verify_unchanged; echo "T080 failed before browser acceptance completed" >&2; exit "$status"
  }

verify_unchanged
"$node_executable" --input-type=module - "$receipt" "$chunk" <<'EOF'
import { createHash } from 'node:crypto'
import { readFileSync } from 'node:fs'
import { ledgerNames } from './crates/cordis-js-exact-prototype/scripts/t082-terminal-ledger.mjs'
const sourceChunk = readFileSync(process.argv[3], 'utf8')

const hasId = id => typeof id === 'string' && id.length > 0
const validate = value => {
  if (value.schemaVersion !== 1 || value.stage !== 'plugin-lazy' || !hasId(value.sessionId)) throw new Error('unexpected T080 receipt')
  const ui = value.pluginUi
  if (ui?.panelClicked !== true || ui.initialPage?.present !== true || ui.initialPage.busy !== 'false'
    || typeof ui.initialPage.title !== 'string' || ui.initialPage.title.length === 0
    || typeof ui.initialPage.intro !== 'string' || ui.initialPage.intro.length === 0
    || ui.page?.present !== true || ui.page.busy !== 'false'
    || !Array.isArray(ui.page.packages) || !Array.isArray(ui.page.items)
    || ui.page.packages.length + ui.page.items.length === 0
    || !['package', 'item'].includes(ui.subject?.kind) || !hasId(ui.subject?.id)
    || ui.detail?.kind !== ui.subject.kind || ui.detail?.id !== ui.subject.id
    || (ui.subject.kind === 'package' && ui.detail.packageName !== ui.subject.id)) {
    throw new Error('official Plugins list/detail did not render')
  }
  const rpc = ui.listRpc
  if (rpc?.pathname !== '/api/pluginManager/listBundles' || rpc.status !== 200
    || rpc.request?.type !== 'client-request' || rpc.request.method !== 'pluginManager/listBundles'
    || typeof rpc.request.rpcId !== 'string' || rpc.request.rpcId.length === 0
    || rpc.response?.type !== 'server-response' || rpc.response.rpcId !== rpc.request.rpcId
    || rpc.response.result?.ok !== true || !Array.isArray(rpc.response.result.value)) {
    throw new Error('Plugins page is not correlated with the original Host result')
  }
  const chunk = ui.lazyChunk
  const chunkUrl = new URL(chunk?.url ?? 'http://invalid')
  const revision = chunkUrl.searchParams.get('rev')
  let preparedSource = sourceChunk
    .replace(/(?:\r?\n)?\/\/# sourceURL=[^\r\n]+(?:\r?\n)?$/, '')
    .replace(/(?:\r?\n)?\/\/# sourceMappingURL=[^\r\n]*(?:\r?\n)?$/, '')
  if (!preparedSource.endsWith('\n')) preparedSource += '\n'
  const expectedBody = `${preparedSource};\n//# sourceMappingURL=client.terminal.js.map?rev=${revision}\n`
  const expectedChunk = createHash('sha256').update(expectedBody).digest('hex')
  if (ui.lazyBefore !== 0 || chunk?.pathname !== '/plugins/@deepseek-ai/dsh-client-ui-sidebar-terminal/client.terminal.js'
    || !hasId(revision) || chunkUrl.pathname !== chunk.pathname || chunk.status !== 200 || chunk.sha256 !== expectedChunk
    || chunk.byteLength !== Buffer.byteLength(expectedBody)
    || chunk.countAfter !== 1 || chunk.terminalMounted !== true
    || value.terminalUi?.sessionId !== value.sessionId
    || value.terminalUi.ended !== true || value.terminalUi?.streamClosed !== true
    || !value.terminalUi?.output?.includes(`T080-SHELL:${value.sessionId}`)) {
    throw new Error('official lazy terminal chunk did not load exactly once and become interactive')
  }
  if (value.terminal?.muxClosed !== true || value.terminal?.pageClosed !== true
    || value.terminal.cleanupError !== null) throw new Error('terminal cleanup did not settle')
  for (const name of ['instances', 'contextHandles', 'generationHandles', 'isolateHandles', 'unjoinedThreads']) {
    if (value.terminal[name] !== 0) throw new Error(`nonzero terminal ${name}`)
  }
  const ledger = value.terminal.domainLedger
  if (JSON.stringify(Object.keys(ledger ?? {}).sort()) !== JSON.stringify([...ledgerNames].sort())) throw new Error('incomplete terminal ledger')
  for (const name of ledgerNames) if (ledger[name] !== 0) throw new Error(`nonzero domain ledger ${name}`)
}
const value = JSON.parse(readFileSync(process.argv[2], 'utf8'))
validate(value)
for (const mutate of [
  receipt => { delete receipt.pluginUi.listRpc },
  receipt => { receipt.pluginUi.listRpc.response.rpcId = 'decoy' },
  receipt => { delete receipt.pluginUi.listRpc.request.rpcId; delete receipt.pluginUi.listRpc.response.rpcId },
  receipt => { receipt.pluginUi.detail.id = 'decoy' },
  receipt => { receipt.pluginUi.lazyBefore = 1 },
  receipt => { receipt.pluginUi.lazyChunk.sha256 = '0'.repeat(64) },
  receipt => { receipt.pluginUi.lazyChunk.url = receipt.pluginUi.lazyChunk.url.replace(/\?rev=.*/, '') },
  receipt => { receipt.pluginUi.lazyChunk.url = receipt.pluginUi.lazyChunk.url.replace('client.terminal.js?', 'other.js?') },
  receipt => { receipt.terminalUi.sessionId = 'decoy-session' },
  receipt => { receipt.pluginUi.lazyChunk.countAfter = 2 },
  receipt => { receipt.pluginUi.lazyChunk.terminalMounted = false },
  receipt => { delete receipt.terminal.cleanupError },
]) {
  const decoy = structuredClone(value); mutate(decoy)
  let refused = false
  try { validate(decoy) } catch { refused = true }
  if (!refused) throw new Error('T080 verifier accepted deleted or decoy evidence')
}
EOF

if [[ -n ${CORDIS_T080_OUTPUT_RECEIPT:-} ]]; then
  install -m 600 "$receipt" "$CORDIS_T080_OUTPUT_RECEIPT"
fi

echo "T080 proved the unchanged official Plugins page and exact lazy terminal chunk with terminal-zero cleanup"
