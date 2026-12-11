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
verify_unchanged() {
  local addon_after checkout_status
  addon_after=$(sha256sum "$addon") || return 1
  [[ $addon_after == "$addon_before" ]] || { echo "T078 changed system.node" >&2; return 1; }
  [[ $(git -C "$upstream" rev-parse HEAD) == "$expected" ]] || { echo "pinned DSH revision changed" >&2; return 1; }
  checkout_status=$(git -C "$upstream" status --porcelain) || return 1
  [[ -z $checkout_status ]] || { echo "T078 dirtied pinned DSH" >&2; return 1; }
}

if [[ ${CORDIS_T078_NIX_SHELL:-0} != 1 ]]; then
  rust_overlay=github:oxalica/rust-overlay/67f1944c7c99d8dbb57fa3d83043bc0a92cbcc56
  nixpkgs=github:NixOS/nixpkgs/5d2b81a7a3be3e2f832879028e4d60abbf58e9a0
  libclang_root=$(nix eval --raw "$nixpkgs#libclang.lib")
  exec nix shell "$rust_overlay#rust_1_98_1" "$nixpkgs#clang" "$nixpkgs#libclang" "$nixpkgs#chromium" -c \
    env CORDIS_T078_NIX_SHELL=1 LIBCLANG_PATH="$libclang_root/lib" bash "$script" "$upstream"
fi

[[ $(rustc --version) == 'rustc 1.98.1 '* ]] || { echo "T078 requires Rust 1.98.1" >&2; exit 1; }
[[ $(cargo --version) == 'cargo 1.98.1 '* ]] || { echo "T078 requires Cargo 1.98.1" >&2; exit 1; }
node crates/cordis-js-exact-prototype/scripts/test-t078-fixture-restore.mjs

scratch=$(git rev-parse --show-toplevel)/.scratch
mkdir -p "$scratch"
receipt=$(mktemp -p "$scratch" t078-receipt.XXXXXX.json)
trap 'unlink "$receipt"' EXIT

CORDIS_T067_DSH_ROOT="$upstream" CORDIS_T067_CHROMIUM=$(command -v chromium) \
CORDIS_T067_NODE=$(command -v node) CORDIS_T078_FILE_TRANSFER=1 CORDIS_T078_RECEIPT="$receipt" \
  cargo run --locked -j 1 -p cordis-js-exact-prototype --features dsh-host --bin cordis-rs-dsh-host || {
    status=$?; verify_unchanged; echo "T078 failed before transfer acceptance completed" >&2; exit "$status"
  }

verify_unchanged
node --input-type=module - "$receipt" <<'EOF'
import { createHash } from 'node:crypto'
import { readFileSync } from 'node:fs'
const value = JSON.parse(readFileSync(process.argv[2], 'utf8'))
if (value.schemaVersion !== 1 || value.stage !== 'file-transfer') throw new Error('unexpected T078 receipt')
const hasId = id => typeof id === 'string' && id.length > 0
if (!hasId(value.sessionId)) throw new Error('missing session identity')
const exact = (actual, expected) => Array.isArray(actual) && actual.length === expected.length
  && actual.every((byte, index) => byte === expected[index])
const upload = [84, 48, 55, 56, 0, 117, 112, 108, 111, 97, 100, 255, 128]
const download = [84, 48, 55, 55, 0, 98, 105, 110, 97, 114, 121, 255]
const digest = createHash('sha256').update(Buffer.from(upload)).digest('hex')
const downloadDigest = createHash('sha256').update(Buffer.from(download)).digest('hex')
const uploadRequest = value.transfer?.upload?.request
const uploadUrl = new URL(uploadRequest?.url ?? 'http://invalid.invalid/')
const completion = value.transfer?.upload?.completion
const response = value.transfer?.upload?.response
if (uploadRequest?.status !== 200 || uploadUrl.pathname !== '/api/session/uploadFileBinary'
  || uploadUrl.searchParams.get('sessionId') !== value.sessionId
  || uploadUrl.searchParams.get('name') !== 't078-upload.bin'
  || value.transfer.upload.requestCount !== 1
  || completion?.kind !== 'complete' || completion.status !== 200 || response?.ok !== true
  || value.transfer.upload.rendered !== true
  || response.value?.file?.attachmentId !== `sha256:${digest}`
  || response.value.file.bytes !== upload.length
  || value.transfer.digest !== digest
  || !exact(value.transfer.upload.storedBytes, upload)) throw new Error('upload was not stored byte-exactly')
if (value.transfer?.download?.clicked !== true || value.transfer.download.name !== 'binary.bin'
  || value.transfer.download.digest !== downloadDigest
  || !exact(value.transfer.download.bytes, download)) throw new Error('download was not byte-exact')
const baseline = value.transfer.download.baseline
if (!hasId(baseline?.guid) || baseline.willBegin?.method !== 'Browser.downloadWillBegin'
  || baseline.willBegin.guid !== baseline.guid || baseline.willBegin.suggestedFilename !== 'binary.bin'
  || baseline.completed?.method !== 'Browser.downloadProgress' || baseline.completed.guid !== baseline.guid
  || baseline.completed.state !== 'completed' || baseline.file?.size !== download.length
  || baseline.file.digest !== downloadDigest || !Number.isFinite(baseline.file.dev) || !Number.isFinite(baseline.file.ino)
  || !Number.isFinite(baseline.file.mtimeMs)) throw new Error('successful browser download lacks exact event/file baseline')
if (value.transfer?.reload?.ready !== true || value.transfer.reload.read?.status !== 200
  || value.transfer.reload.read.method !== 'workspaceFiles/readBytes'
  || value.transfer.reload.read.args?.workspaceFileScopeId !== value.sessionId
  || value.transfer.reload.read.args?.path !== 't077-workspace/binary.bin'
  || !hasId(value.transfer.reload.read.rpcId)
  || value.transfer.reload.read.envelope?.rpcId !== value.transfer.reload.read.rpcId
  || value.transfer.reload.read.envelope?.result?.ok !== true
  || !exact(value.transfer.reload.read.data, download)) throw new Error('workspace bytes did not persist across reload')
if (exact([...upload, 0], upload) || exact([0, ...download], download) || exact([...download, ...download], download)) {
  throw new Error('byte verifier admitted polluted evidence')
}
const failureRequest = value.transfer?.failure?.request
const requestEnvelope = value.transfer?.failure?.requestEnvelope
const responseEnvelope = value.transfer?.failure?.responseEnvelope
const args = requestEnvelope?.payload?.args
const requestBodyMatches = (() => { try { return JSON.stringify(JSON.parse(failureRequest?.postData ?? '')) === JSON.stringify(requestEnvelope) } catch { return false } })()
const responseBodyMatches = (() => { try { return JSON.stringify(JSON.parse(failureRequest?.responseBody ?? '')) === JSON.stringify(responseEnvelope) } catch { return false } })()
const exactFailureEnvelope = (request, response) => request?.type === 'client-request'
  && hasId(request.rpcId)
  && request.method === 'workspaceFiles/readBytes'
  && JSON.stringify(Object.keys(request.payload?.args ?? {}).sort()) === JSON.stringify(['options', 'path', 'workspaceFileScopeId'])
  && request.payload.args.workspaceFileScopeId === value.sessionId
  && request.payload.args.path === value.transfer.failure.sourcePath
  && request.payload.args.path.endsWith('/t077-workspace/binary.bin')
  && request.payload.args.options !== null && typeof request.payload.args.options === 'object'
  && !Array.isArray(request.payload.args.options)
  && Object.keys(request.payload.args.options).length === 0
  && response?.type === 'server-response'
  && response.rpcId === request.rpcId
  && response?.result?.ok === false
  && response.result.error?.code === 'workspace-file/not-found'
  && response.result.error.details?.path === value.transfer.failure.sourcePath
const noFailedDownloadEvent = events => Array.isArray(events)
  && !events.some(event => event.method === 'Browser.downloadWillBegin'
    || event.method === 'Browser.downloadProgress' && event.state === 'completed')
const exactBaselineFile = file => file?.dev === baseline.file.dev && file?.ino === baseline.file.ino
  && file?.size === baseline.file.size && file?.mtimeMs === baseline.file.mtimeMs
  && file?.digest === baseline.file.digest
if (value.transfer?.failure?.menu?.text !== 'Download' || value.transfer.failure.menu.disabled !== false
  || value.transfer.failure.clicked !== true
  || new URL(failureRequest?.url ?? 'http://invalid/').pathname !== '/api/workspaceFiles/readBytes'
  || failureRequest?.method !== 'POST'
  || failureRequest?.status !== 200
  || !requestBodyMatches || !responseBodyMatches
  || !exactFailureEnvelope(requestEnvelope, responseEnvelope)
  || value.transfer.failure.error?.code !== 'workspace-file/not-found'
  || !noFailedDownloadEvent(value.transfer.failure.downloadEvents)
  || !exactBaselineFile(value.transfer.failure.file)
  || !value.transfer.failure.alerts?.includes('Could not save. Check the source and destination, then retry.')
  || value.transfer.failure.alerts.some(text => /Download started|Download complete/i.test(text))
  || value.transfer.failure.missing?.body?.result?.ok !== false
  || value.transfer.failure.missing.body.result.error?.code !== 'workspace-file/not-found'
  || value.transfer.failure.unreadable?.body?.result?.ok !== false
  || value.transfer.failure.unreadable.body.result.error?.code !== 'workspace-file/not-text'
  || value.transfer.failure.filesBeforeDownload?.length !== 0
  || value.transfer.failure.filesAfterDownload?.length !== 1
  || !exact(value.transfer.failure.bytesAfterDownload, download)) {
  throw new Error('official failed Download produced false success or a browser file')
}
if (exactFailureEnvelope({ ...requestEnvelope, rpcId: `${requestEnvelope.rpcId}-decoy` }, responseEnvelope)
  || exactFailureEnvelope({ ...requestEnvelope, payload: { args: { ...args, path: 't077-workspace/decoy.bin' } } }, responseEnvelope)
  || exactFailureEnvelope({ ...requestEnvelope, payload: { args: { ...args, options: { decoy: true } } } }, responseEnvelope)
  || exactFailureEnvelope({ ...requestEnvelope, payload: { args: { ...args, options: [] } } }, responseEnvelope)
  || noFailedDownloadEvent([{ method: 'Browser.downloadWillBegin', guid: 'decoy' }])
  || exactBaselineFile({ ...value.transfer.failure.file, mtimeMs: baseline.file.mtimeMs + 1 })) {
  throw new Error('T078 deletion-sensitive decoys were admitted')
}
if (value.rpcFailures?.missing?.body?.result?.ok !== false
  || value.rpcFailures.missing.body.result.error?.code !== 'workspace-file/not-found'
  || value.rpcFailures?.unreadable?.body?.result?.ok !== false
  || value.rpcFailures.unreadable.body.result.error?.code !== 'workspace-file/not-text') {
  throw new Error('negative file reads produced false success')
}
if (value.terminal?.muxClosed !== true || value.terminal?.pageClosed !== true) throw new Error('transport remained open')
for (const name of ['instances', 'contextHandles', 'generationHandles', 'isolateHandles', 'unjoinedThreads']) {
  if (value.terminal?.[name] !== 0) throw new Error(`nonzero terminal ${name}`)
}
EOF

if [[ -n ${CORDIS_T078_OUTPUT_RECEIPT:-} ]]; then
  install -m 600 "$receipt" "$CORDIS_T078_OUTPUT_RECEIPT"
fi

echo "T078 proved official byte-exact upload/download, failed-read containment, and terminal cleanup"
