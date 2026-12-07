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
chromium=${CORDIS_T072_CHROMIUM:-$(command -v chromium || command -v chromium-browser || true)}
node=${CORDIS_T072_NODE:-$(command -v node || true)}
[[ -n "$chromium" && -n "$node" ]] || { echo "set CORDIS_T072_CHROMIUM and CORDIS_T072_NODE" >&2; exit 1; }
repo_root=$(git rev-parse --show-toplevel)
mkdir -p "$repo_root/target"
runtime_root=$(mktemp -d "$repo_root/target/t072-runtime.XXXXXXXX")
child_pid=
wait_group_empty() {
  local group=$1
  for _ in $(seq 1 100); do
    kill -0 -- "-$group" 2>/dev/null || return 0
    sleep 0.05
  done
  return 1
}
cleanup() {
  status=$?
  trap - EXIT INT TERM HUP
  cleanup_failed=0
  if [[ -n $child_pid ]] && kill -0 -- "-$child_pid" 2>/dev/null; then
    kill -TERM -- "-$child_pid" 2>/dev/null || cleanup_failed=1
    if ! wait_group_empty "$child_pid"; then
      kill -KILL -- "-$child_pid" 2>/dev/null || cleanup_failed=1
      wait_group_empty "$child_pid" || cleanup_failed=1
    fi
  fi
  if ! find "$runtime_root" -type f -exec unlink {} \;; then cleanup_failed=1; fi
  if ! find "$runtime_root" -depth -mindepth 1 -type d -exec rmdir {} \;; then cleanup_failed=1; fi
  if ! rmdir "$runtime_root"; then cleanup_failed=1; fi
  if [[ $status -eq 0 && $cleanup_failed -ne 0 ]]; then status=1; fi
  exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
trap 'exit 129' HUP

setsid env CORDIS_T067_DSH_ROOT="$upstream" CORDIS_T067_CHROMIUM="$chromium" CORDIS_T067_NODE="$node" \
CORDIS_JS_NODE_EXECUTABLE="$node" CORDIS_T067_RUNTIME_ROOT="$runtime_root" \
CORDIS_T072_SETTINGS_MUTATE=1 cargo run --locked -j 1 -p cordis-js-exact-prototype --features dsh-host --bin cordis-rs-dsh-host &
child_pid=$!
set +e
wait "$child_pid"
status=$?
set -e
if ! wait_group_empty "$child_pid"; then
  echo "T072 left an owned process-group member" >&2
  exit 1
fi
child_pid=
[[ $status -eq 0 ]] || exit "$status"

residue=$(find "$runtime_root" -mindepth 1 -print -quit)
[[ -z $residue ]] || { echo "T072 left runtime residue" >&2; exit 1; }
checkout_status=$(git -C "$upstream" status --porcelain)
[[ -z $checkout_status ]] || { echo "T072 dirtied pinned DSH" >&2; exit 1; }
echo "T072 proved official Settings mutation over Loader-owned occurrences"
