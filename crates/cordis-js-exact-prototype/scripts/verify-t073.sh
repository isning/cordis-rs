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
chromium=${CORDIS_T073_CHROMIUM:-$(command -v chromium || command -v chromium-browser || true)}
node=${CORDIS_T073_NODE:-$(command -v node || true)}
[[ -n "$chromium" && -n "$node" ]] || { echo "set CORDIS_T073_CHROMIUM and CORDIS_T073_NODE" >&2; exit 1; }
repo=$(git rev-parse --show-toplevel)
mkdir -p "$repo/target"
runtime_root=$(mktemp -d "$repo/target/t073-runtime.XXXXXXXX")
state=$(mktemp -d "$repo/target/t073-restart-state.XXXXXXXX")
cleanup() {
  find "$state" -mindepth 1 ! -type d -exec unlink {} \;
  find "$state" -depth -mindepth 1 -type d -exec rmdir {} \;
  rmdir "$state" 2>/dev/null || true
  rmdir "$runtime_root" 2>/dev/null || true
}
trap cleanup EXIT

run_phase() {
  local phase=$1
  CORDIS_T067_DSH_ROOT="$upstream" CORDIS_T067_CHROMIUM="$chromium" CORDIS_T067_NODE="$node" \
  CORDIS_JS_NODE_EXECUTABLE="$node" \
  CORDIS_T067_RUNTIME_ROOT="$runtime_root" \
  CORDIS_T073_RESTART_PHASE="$phase" CORDIS_T073_PROFILE_DIR="$state/profile" \
  CORDIS_T073_RECEIPT="$state/write-terminal.json" \
  cargo run --locked -j 1 -p cordis-js-exact-prototype --features dsh-host --bin cordis-rs-dsh-host
}

run_phase write || { status=$?; echo "T073_FAILURE stage=write exit_status=$status" >&2; exit "$status"; }
[[ -s "$state/write-terminal.json" ]] || { echo "first Host omitted terminal receipt" >&2; exit 1; }
[[ -s "$state/profile/cordis.patch.yml" ]] || { echo "first Host omitted persisted patch" >&2; exit 1; }
residue=$(find "$runtime_root" -mindepth 1 -print -quit)
[[ -z $residue ]] || { echo "first Host left runtime residue" >&2; exit 1; }
run_phase read || { status=$?; echo "T073_FAILURE stage=read exit_status=$status" >&2; exit "$status"; }

residue=$(find "$runtime_root" -mindepth 1 -print -quit)
[[ -z $residue ]] || { echo "T073 left runtime residue" >&2; exit 1; }
checkout_status=$(git -C "$upstream" status --porcelain)
[[ -z $checkout_status ]] || { echo "T073 dirtied pinned DSH" >&2; exit 1; }
if [[ -n ${CORDIS_T073_OUTPUT_RECEIPT_DIR:-} ]]; then
  install -m 600 "$state/write-terminal.json" "$CORDIS_T073_OUTPUT_RECEIPT_DIR/T073-write.json"
fi
echo "T073 proved persisted official Settings across a fresh Rust Host process"
