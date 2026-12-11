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
addon_before=$(sha256sum "$addon")
pty_entry="$upstream/packages/subprocess/subprocess-local/node_modules/node-pty/prebuilds/linux-x64/pty.node"
pty_addon=$(realpath "$pty_entry")
pty_before=$(sha256sum "$pty_addon")
verify_unchanged() {
  [[ $(sha256sum "$addon") == "$addon_before" ]] || { echo "T079 changed system.node" >&2; return 1; }
  [[ $(realpath -e "$pty_entry") == "$pty_addon" ]] || { echo "T079 changed pty.node resolution" >&2; return 1; }
  [[ $(sha256sum "$pty_addon") == "$pty_before" ]] || { echo "T079 changed pty.node" >&2; return 1; }
  local checkout_status
  [[ $(git -C "$upstream" rev-parse HEAD) == "$expected" ]] || { echo "pinned DSH revision changed" >&2; return 1; }
  checkout_status=$(git -C "$upstream" status --porcelain) || return 1
  [[ -z $checkout_status ]] || { echo "T079 dirtied pinned DSH" >&2; return 1; }
}

if [[ ${CORDIS_T079_NIX_SHELL:-0} != 1 ]]; then
  rust_overlay=github:oxalica/rust-overlay/67f1944c7c99d8dbb57fa3d83043bc0a92cbcc56
  nixpkgs=github:NixOS/nixpkgs/5d2b81a7a3be3e2f832879028e4d60abbf58e9a0
  clang_root=$(nix eval --raw "$nixpkgs#clang")
  libclang_root=$(nix eval --raw "$nixpkgs#libclang.lib")
  compiler_runtime=$(nix eval --raw "$nixpkgs#stdenv.cc.cc.lib")
  exec nix shell "$rust_overlay#rust_1_98_1" "$nixpkgs#clang" "$nixpkgs#libclang" "$nixpkgs#chromium" -c \
    env CORDIS_T079_NIX_SHELL=1 LIBCLANG_PATH="$libclang_root/lib" \
      CC="$clang_root/bin/clang" CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER="$clang_root/bin/clang" \
      CORDIS_DSH_CXX_RUNTIME_LIB="$compiler_runtime/lib" bash "$script" "$upstream"
fi

[[ $(rustc --version) == 'rustc 1.98.1 '* ]] || { echo "T079 requires Rust 1.98.1" >&2; exit 1; }
[[ $(cargo --version) == 'cargo 1.98.1 '* ]] || { echo "T079 requires Cargo 1.98.1" >&2; exit 1; }

scratch=$(git rev-parse --show-toplevel)/.scratch
mkdir -p "$scratch"
node_executable=${CORDIS_T079_NODE_EXECUTABLE:-}
if [[ -z $node_executable ]]; then
  node_executable=$(pnpm --store-dir "$scratch/pnpm-store" --config.auto-install-peers=false \
    dlx --package=node-linux-x64@24.21.0 node -p 'process.execPath' | awk '/^\// { print; exit }')
fi
[[ -x $node_executable ]] || { echo "pinned Node 24.21.0 executable is unavailable" >&2; exit 1; }
[[ $("$node_executable" --version) == v24.21.0 ]] || { echo "unexpected Node version" >&2; exit 1; }
"$node_executable" crates/cordis-js-exact-prototype/scripts/test-node-write-adapter.mjs
"$node_executable" --input-type=module - crates/cordis-js-exact-prototype/scripts/t068-browser.mjs <<'EOF'
import { readFileSync } from 'node:fs'
const source = readFileSync(process.argv[2], 'utf8')
const closeStart = source.indexOf("const closed = await sendTracked('Runtime.evaluate'")
const closeEnd = source.indexOf("if (closed.result.result.value !== true)", closeStart)
if (closeStart < 0 || closeEnd < 0) throw new Error('T079 close-click evaluation is absent')
const closeEvaluation = source.slice(closeStart, closeEnd)
if (!closeEvaluation.includes('awaitPromise: true')
  || !/setTimeout\(\(\) => \{\s*button\.click\(\)\s*resolve\(true\)\s*\}, 0\)/s.test(closeEvaluation)
  || /setTimeout\(\(\) => button\.click\(\), 0\)[\s\S]*return true/.test(closeEvaluation)) {
  throw new Error('T079 close acknowledgement does not await the actual button.click dispatch')
}
EOF
if ! rg -q 'mod native_descriptor_reader_tests' crates/cordis-js-exact-prototype/src/native_descriptors.rs; then
  echo 'T079_FAILURE stage=terminal-regression-input missing=native_descriptor_reader_tests' >&2
  exit 1
fi
descriptor_tests=$(cargo test --locked -j 1 -p cordis-js-exact-prototype --lib \
  native_descriptor_reader_tests::)
printf '%s\n' "$descriptor_tests"
if ! grep -Eq '^test result: ok\. [1-9][0-9]* passed;' <<<"$descriptor_tests"; then
  echo "T079 descriptor regression suite did not run any tests" >&2
  exit 1
fi
receipt=${CORDIS_T079_RECEIPT_PATH:-$(mktemp -p "$scratch" t079-receipt.XXXXXX.json)}
[[ ! -s $receipt ]] || { echo "T079 receipt destination must be empty" >&2; exit 1; }
cleanup() {
  if [[ -z ${CORDIS_T079_RECEIPT_PATH:-} ]]; then unlink "$receipt"; fi
}
trap cleanup EXIT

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
CORDIS_T067_NODE="$node_executable" CORDIS_T079_TERMINAL_SHELL=1 CORDIS_T079_RECEIPT="$receipt" \
CORDIS_JS_NODE_EXECUTABLE="$node_executable" \
  env -u LD_LIBRARY_PATH -u CORDIS_JS_NODE_PTY_ADDON "$host" || {
    status=$?; verify_unchanged; echo "T079 failed before terminal acceptance completed" >&2; exit "$status"
  }

verify_unchanged
"$node_executable" --input-type=module - "$receipt" <<'EOF'
import { readFileSync } from 'node:fs'
import { ledgerNames } from './crates/cordis-js-exact-prototype/scripts/t082-terminal-ledger.mjs'
const hasId = id => typeof id === 'string' && id.length > 0
const validate = (value) => {
  if (value.schemaVersion !== 1 || value.stage !== 'terminal-shell') throw new Error('unexpected T079 receipt')
  if (value.nodeVersion !== 'v24.21.0') throw new Error('receipt did not originate from pinned Node v24.21.0')
  const ui = value.terminalUi
  if (!hasId(value.sessionId) || ui?.sessionId !== value.sessionId
    || ui.guideClicked !== true || ui.ended !== true || ui.closeClicked !== true || ui.streamClosed !== true
    || typeof ui.output !== 'string' || !ui.output.includes(`T079-SHELL:${value.sessionId}`)
    || ui.command.includes(`T079-SHELL:${value.sessionId}`)) throw new Error('official terminal did not render independently produced shell output')
  const methods = ['terminal/environment', 'terminal/shells', 'terminal/create', 'terminal/close']
  if (!Array.isArray(ui.rpc) || ui.rpc.length !== methods.length) throw new Error('unexpected terminal RPC count')
  for (let index = 0; index < methods.length; index += 1) {
    const entry = ui.rpc[index]
    const method = methods[index]
    if (entry.pathname !== `/api/${method}` || entry.status !== 200
      || entry.request?.type !== 'client-request' || entry.request.method !== method
      || entry.request.payload?.args?.agentId !== value.sessionId
      || typeof entry.request.rpcId !== 'string' || entry.request.rpcId.length === 0
      || entry.response?.type !== 'server-response' || entry.response.rpcId !== entry.request.rpcId
      || entry.response.result?.ok !== true) throw new Error(`invalid exact RPC correlation for ${method}`)
  }
  const create = ui.rpc[2]
  const terminalId = create.request.payload.args.request?.id
  if (!hasId(terminalId) || create.response.result.value?.id !== terminalId
    || create.response.result.value?.shell?.name !== 'bash' || create.response.result.value?.state !== 'running') {
    throw new Error('terminal create result is not the selected Bash occurrence')
  }
  const open = ui.attachOpen
  const streamId = open?.value?.streamId
  if (open?.direction !== 'sent' || open.value?.type !== 'open' || open.value.endpoint !== 'terminal/attach'
    || !hasId(streamId) || !hasId(open.requestId) || open.value.payload?.args?.agentId !== value.sessionId
    || open.value.payload?.args?.id !== terminalId) throw new Error('invalid terminal attachment identity')
  const frames = ui.streamFrames
  if (!Array.isArray(frames) || frames.some(frame => frame.requestId !== open.requestId || frame.value?.streamId !== streamId)) {
    throw new Error('cross-stream terminal frame')
  }
  const commandIndex = frames.findIndex(frame => frame.direction === 'sent' && frame.value?.type === 'item'
    && frame.value.value?.type === 'write' && frame.value.value.data === ui.command)
  const outputIndex = frames.findIndex(frame => frame.direction === 'received' && frame.value?.type === 'item'
    && frame.value.value?.type === 'output' && frame.value.value.data.includes(`T079-SHELL:${value.sessionId}`))
  const exitIndex = frames.findIndex(frame => frame.direction === 'sent' && frame.value?.type === 'item'
    && frame.value.value?.type === 'write' && frame.value.value.data === 'exit')
  const exitedIndex = frames.findIndex(frame => frame.direction === 'received' && frame.value?.type === 'item'
    && frame.value.value?.type === 'state' && frame.value.value.info?.id === terminalId
    && frame.value.value.info.state === 'exited' && frame.value.value.info.exitCode === 0 && frame.value.value.writable === false)
  const cancelIndexes = frames.flatMap((frame, index) => frame.direction === 'sent' && frame.value?.type === 'cancel' ? [index] : [])
  const boundary = frames[ui.closeBoundaryFrameIndex]
  if (!(commandIndex >= 0 && commandIndex < outputIndex && outputIndex < exitIndex && exitIndex < exitedIndex
    && boundary?.direction === 'browser' && boundary?.value?.type === 'close-click-boundary'
    && boundary.value.clicked === true && boundary.protocolSequence === boundary.value.dispatchSequence
    && boundary.value.dispatchSequence < boundary.value.acknowledgementSequence
    && exitedIndex < ui.closeBoundaryFrameIndex && ui.closeBoundaryFrameIndex < cancelIndexes[0]
    && boundary.value.acknowledgementSequence < frames[cancelIndexes[0]].protocolSequence
    && cancelIndexes.length === 1)) {
    throw new Error('terminal write/output/exit/cancel lifecycle is incomplete')
  }
  const close = ui.rpc[3]
  if (close.request.payload?.args?.id !== terminalId) throw new Error('terminal close targeted another occurrence')
  if (value.terminal?.muxClosed !== true || value.terminal?.pageClosed !== true) throw new Error('transport remained open')
  if (!Object.hasOwn(value.terminal, 'cleanupError') || value.terminal.cleanupError !== null) {
    throw new Error('terminal cleanup diagnostic is missing or nonempty')
  }
  for (const name of ['instances', 'contextHandles', 'generationHandles', 'isolateHandles', 'unjoinedThreads']) {
    if (value.terminal?.[name] !== 0) throw new Error(`nonzero terminal ${name}`)
  }

  const ledger = value.terminal?.domainLedger
  if (ledger === null || typeof ledger !== 'object'
    || JSON.stringify(Object.keys(ledger).sort()) !== JSON.stringify([...ledgerNames].sort())) {
    throw new Error('terminal domain ledger is incomplete')
  }
  for (const name of ledgerNames) if (ledger[name] !== 0) throw new Error(`nonzero domain ledger ${name}`)
}
const value = JSON.parse(readFileSync(process.argv[2], 'utf8'))
validate(value)
const clone = () => structuredClone(value)
for (const mutate of [
  receipt => { receipt.terminalUi.streamFrames = receipt.terminalUi.streamFrames.filter(frame => frame.value?.type !== 'cancel') },
  receipt => { receipt.terminalUi.attachOpen.value.streamId = 'decoy-stream' },
  receipt => { delete receipt.terminalUi.attachOpen.requestId; for (const frame of receipt.terminalUi.streamFrames) delete frame.requestId },
  receipt => { for (const frame of receipt.terminalUi.streamFrames) if (frame.value?.value?.type === 'output') frame.value.value.data = 'decoy'; receipt.terminalUi.command = `echo T079-SHELL:${receipt.sessionId}` },
  receipt => { receipt.terminalUi.rpc[2].response.rpcId = 'decoy-rpc' },
  receipt => { delete receipt.terminalUi.rpc[2].request.rpcId; delete receipt.terminalUi.rpc[2].response.rpcId },
  receipt => { const frames = receipt.terminalUi.streamFrames; const output = frames.findIndex(frame => frame.value?.value?.type === 'output' && frame.value.value.data.includes('T079-SHELL:')); const exit = frames.findIndex(frame => frame.value?.value?.type === 'write' && frame.value.value.data === 'exit'); [frames[output], frames[exit]] = [frames[exit], frames[output]] },
  receipt => { const cancel = structuredClone(receipt.terminalUi.streamFrames.find(frame => frame.value?.type === 'cancel')); receipt.terminalUi.streamFrames.splice(receipt.terminalUi.closeBoundaryFrameIndex, 0, cancel) },
  receipt => { receipt.terminalUi.streamFrames[receipt.terminalUi.closeBoundaryFrameIndex].value.acknowledgementSequence = receipt.terminalUi.streamFrames[receipt.terminalUi.closeBoundaryFrameIndex].value.dispatchSequence },
  receipt => { const boundary = receipt.terminalUi.streamFrames[receipt.terminalUi.closeBoundaryFrameIndex]; const cancel = receipt.terminalUi.streamFrames.find(frame => frame.value?.type === 'cancel'); boundary.value.acknowledgementSequence = cancel.protocolSequence + 1 },
  receipt => { receipt.terminalUi.closeClicked = false; receipt.terminalUi.streamFrames[receipt.terminalUi.closeBoundaryFrameIndex].value.clicked = false },
  receipt => { receipt.terminal.cleanupError = 'decoy cleanup failure' },
  receipt => { delete receipt.terminal.cleanupError },
]) {
  const decoy = clone(); mutate(decoy)
  let refused = false
  try { validate(decoy) } catch { refused = true }
  if (!refused) throw new Error('T079 verifier accepted deleted or decoy evidence')
}
for (const name of Object.keys(value.terminal.domainLedger)) {
  const decoy = clone()
  delete decoy.terminal.domainLedger[name]
  let refused = false
  try { validate(decoy) } catch { refused = true }
  if (!refused) throw new Error(`T079 verifier accepted a receipt without domain ledger field ${name}`)
}
EOF

if [[ -n ${CORDIS_T079_OUTPUT_RECEIPT:-} ]]; then
  install -m 600 "$receipt" "$CORDIS_T079_OUTPUT_RECEIPT"
fi

echo "T079 proved official terminal shell interaction, stream closure, terminal cleanup, and Node v24.21.0 identity"
