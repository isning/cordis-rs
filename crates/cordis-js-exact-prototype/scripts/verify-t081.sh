#!/usr/bin/env bash
set -euo pipefail
script=$(realpath "${BASH_SOURCE[0]}")
umask 077

[[ $# -eq 1 ]] || { echo "usage: $0 <pinned-deepseek-harness-checkout>" >&2; exit 2; }
upstream=$(realpath "$1")
cd "$(dirname "$script")/../../.."
expected=fcc0ad462172522aaf5c93a7b2e01f6b9f0b0159
[[ $(git -C "$upstream" rev-parse HEAD) == "$expected" ]] || { echo "unexpected DSH commit" >&2; exit 1; }
checkout_status=$(git -C "$upstream" status --porcelain)
[[ -z $checkout_status ]] || { echo "pinned DSH checkout is dirty" >&2; exit 1; }

verify_unchanged() {
  local checkout_status
  [[ $(git -C "$upstream" rev-parse HEAD) == "$expected" ]] || return 1
  checkout_status=$(git -C "$upstream" status --porcelain) || return 1
  [[ -z $checkout_status ]]
}

if [[ ${CORDIS_T081_NIX_SHELL:-0} != 1 ]]; then
  rust_overlay=github:oxalica/rust-overlay/67f1944c7c99d8dbb57fa3d83043bc0a92cbcc56
  nixpkgs=github:NixOS/nixpkgs/5d2b81a7a3be3e2f832879028e4d60abbf58e9a0
  libclang_root=$(nix eval --raw "$nixpkgs#libclang.lib")
  compiler_runtime=$(nix eval --raw "$nixpkgs#stdenv.cc.cc.lib")
  exec nix shell "$rust_overlay#rust_1_98_1" "$nixpkgs#clang" "$nixpkgs#libclang" "$nixpkgs#chromium" -c \
    env CORDIS_T081_NIX_SHELL=1 LIBCLANG_PATH="$libclang_root/lib" \
      LD_LIBRARY_PATH="$compiler_runtime/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}" bash "$script" "$upstream"
fi

[[ $(rustc --version) == 'rustc 1.98.1 '* ]] || { echo "T081 requires Rust 1.98.1" >&2; exit 1; }
[[ $(cargo --version) == 'cargo 1.98.1 '* ]] || { echo "T081 requires Cargo 1.98.1" >&2; exit 1; }

scratch=$(git rev-parse --show-toplevel)/.scratch
mkdir -p "$scratch"
run_root=$(mktemp -d -p "$scratch" t081-run.XXXXXXXX)
chmod 700 "$run_root"
receipt="$run_root/receipt.json"
host_log="$run_root/host.log"
bootstrap_log="$run_root/bootstrap.log"
verification_log="$run_root/verification.log"
: >"$receipt"
: >"$host_log"
: >"$bootstrap_log"
: >"$verification_log"
chmod 600 "$receipt" "$host_log" "$bootstrap_log" "$verification_log"
host_pid=
cleanup() {
  status=$?
  trap - EXIT INT TERM HUP
  if [[ -n $host_pid ]] && kill -0 -- "-$host_pid" 2>/dev/null; then
    kill -TERM -- "-$host_pid" 2>/dev/null || true
    for _ in {1..50}; do
      kill -0 -- "-$host_pid" 2>/dev/null || break
      sleep 0.1
    done
    if kill -0 -- "-$host_pid" 2>/dev/null; then kill -KILL -- "-$host_pid" 2>/dev/null || true; fi
    wait "$host_pid" 2>/dev/null || true
  fi
  if [[ -e $receipt ]]; then unlink "$receipt"; fi
  if [[ -e $host_log ]]; then unlink "$host_log"; fi
  if [[ -e $bootstrap_log ]]; then unlink "$bootstrap_log"; fi
  if [[ -e $verification_log ]]; then unlink "$verification_log"; fi
  rmdir "$run_root" 2>/dev/null || true
  exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
trap 'exit 129' HUP

failure_report() {
  local stage=$1
  local exit_status=$2
  local receipt_state=missing
  local upstream_state=changed
  if [[ -e $receipt ]]; then
    if [[ -s $receipt ]]; then receipt_state=nonempty; else receipt_state=empty; fi
  fi
  if verify_unchanged; then upstream_state=clean; fi
  printf 'T081_FAILURE stage=%s exit_status=%s receipt=%s cleanup=armed upstream=%s\n' \
    "$stage" "$exit_status" "$receipt_state" "$upstream_state" >&2
}

set +e
node_executable=$(pnpm --store-dir "$scratch/pnpm-store" --config.auto-install-peers=false \
  dlx --package=node-linux-x64@24.21.0 node -p 'process.execPath' 2>"$bootstrap_log" | awk '/^\// { print; exit }')
status=$?
set -e
if [[ $status -ne 0 || ! -x $node_executable ]]; then
  if [[ $status -eq 0 ]]; then status=1; fi
  failure_report node-resolution "$status"
  exit "$status"
fi
if [[ $("$node_executable" --version 2>>"$bootstrap_log") != v24.21.0 ]]; then
  failure_report node-version 1
  exit 1
fi

if [[ ${CORDIS_T081_FAILURE_INJECTION:-0} == 1 ]]; then
  cat >"$host_log" <<'EOF'
unknown_password=hunter2-never-print
-----BEGIN PRIVATE KEY-----
private-key-never-print
-----END PRIVATE KEY-----
prefix {"nested":{"opaque":"eyJwYXNzd29yZCI6Im5ldmVyLXByaW50In0="}}
EOF
  failure_report host-process 97
  exit 97
fi

setsid env CORDIS_T067_DSH_ROOT="$upstream" CORDIS_T067_CHROMIUM="$(command -v chromium)" \
  CORDIS_T067_NODE="$node_executable" CORDIS_JS_NODE_EXECUTABLE="$node_executable" \
  CORDIS_T081_INTERACTION=1 CORDIS_T081_RECEIPT="$receipt" \
  cargo run --locked -j 1 -p cordis-js-exact-prototype --features dsh-host --bin cordis-rs-dsh-host >"$host_log" 2>&1 &
host_pid=$!
set +e
wait "$host_pid"
status=$?
set -e
if [[ $status -ne 0 ]]; then
  failure_report host-process "$status"
  exit "$status"
fi

if kill -0 -- "-$host_pid" 2>/dev/null; then
  failure_report host-process-group 1
  exit 1
fi
host_pid=

set +e
"$node_executable" --input-type=module - "$receipt" >"$verification_log" 2>&1 <<'EOF'
import { readFileSync } from 'node:fs'
import { ledgerNames } from './crates/cordis-js-exact-prototype/scripts/t082-terminal-ledger.mjs'

const expectedArguments = JSON.stringify({ questions: [{
  id: 'confirm', header: 'T081', question: 'Continue with T081?',
  options: [{ label: 'Proceed', description: 'Settle the original interaction.' }],
}] })
const hasId = id => typeof id === 'string' && id.length > 0
const validate = value => {
  if (value.schemaVersion !== 1 || value.stage !== 'interaction') throw new Error('unexpected T081 receipt')
  const ui = value.interactionUi
  if (ui?.prompt?.status !== 200 || ui.prompt.body?.result?.ok !== true
    || !hasId(ui.sessionId)
    || !hasId(ui.promptRpcId) || !hasId(ui.streamId) || !hasId(ui.pending?.key)
    || ui.pending?.question !== 'Continue with T081?' || ui.pending.option !== true
    || ui.answered?.key !== ui.pending.key || ui.answered.optionClicked !== true || ui.answered.submitClicked !== true
    || ui.settled?.pending !== false || ui.settled.reply !== true || ui.settled.question !== true || ui.settled.answer !== true) {
    throw new Error('original question interaction did not render and settle')
  }
  if (ui.call?.name !== 'ask_user_question' || ui.call.arguments !== expectedArguments
    || !(Number.isInteger(ui.call.seq) && Number.isInteger(ui.result?.seq) && ui.call.seq < ui.result.seq)
    || !hasId(ui.call.callId)
    || ui.result.callId !== ui.call.callId || ui.result.isError !== false
    || ui.result.answer?.answers?.length !== 1 || ui.result.answer.answers[0]?.id !== 'confirm'
    || JSON.stringify(ui.result.answer.answers[0].selected) !== JSON.stringify(['Proceed'])) {
    throw new Error('tool call/result journal correlation is incomplete')
  }
  const terminal = value.terminal
  if (terminal?.muxClosed !== true || terminal.pageClosed !== true || terminal.cleanupError !== null) {
    throw new Error('interaction cleanup did not settle')
  }
  for (const name of ['instances', 'contextHandles', 'generationHandles', 'isolateHandles', 'unjoinedThreads']) {
    if (terminal[name] !== 0) throw new Error(`nonzero terminal ${name}`)
  }
  if (JSON.stringify(Object.keys(terminal.domainLedger ?? {}).sort()) !== JSON.stringify([...ledgerNames].sort())) {
    throw new Error('incomplete terminal ledger')
  }
  for (const name of ledgerNames) if (terminal.domainLedger[name] !== 0) throw new Error(`nonzero domain ledger ${name}`)
}
const value = JSON.parse(readFileSync(process.argv[2], 'utf8'))
validate(value)
for (const mutate of [
  receipt => { delete receipt.interactionUi.pending },
  receipt => { delete receipt.interactionUi.pending.key; delete receipt.interactionUi.answered.key },
  receipt => { delete receipt.interactionUi.sessionId },
  receipt => { receipt.interactionUi.answered.key = 'decoy' },
  receipt => { receipt.interactionUi.call.arguments = '{}' },
  receipt => { receipt.interactionUi.result.seq = receipt.interactionUi.call.seq },
  receipt => { receipt.interactionUi.result.callId = 'decoy' },
  receipt => { delete receipt.interactionUi.call.callId; delete receipt.interactionUi.result.callId },
  receipt => { receipt.interactionUi.result.answer.answers[0].selected = ['Reject'] },
  receipt => { receipt.interactionUi.settled.pending = true },
  receipt => { delete receipt.terminal.cleanupError },
]) {
  const decoy = structuredClone(value); mutate(decoy)
  let refused = false
  try { validate(decoy) } catch { refused = true }
  if (!refused) throw new Error('T081 verifier accepted deleted or decoy evidence')
}
EOF
status=$?
set -e
if [[ $status -ne 0 ]]; then
  failure_report receipt-verification "$status"
  exit "$status"
fi

if ! verify_unchanged; then
  failure_report upstream-integrity 1
  exit 1
fi
if [[ -n ${CORDIS_T081_OUTPUT_RECEIPT:-} ]]; then
  install -m 600 "$receipt" "$CORDIS_T081_OUTPUT_RECEIPT"
fi

echo "T081 proved an unchanged official question interaction from tool call through answer settlement and terminal-zero cleanup"
