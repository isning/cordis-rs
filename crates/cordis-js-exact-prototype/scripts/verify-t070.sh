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
chromium=${CORDIS_T070_CHROMIUM:-$(command -v chromium || command -v chromium-browser || true)}
[[ -n "$chromium" ]] || { echo "set CORDIS_T070_CHROMIUM to a Chromium executable" >&2; exit 1; }
node=${CORDIS_T070_NODE:-$(command -v node || true)}
[[ -n "$node" ]] || { echo "set CORDIS_T070_NODE to a Node executable" >&2; exit 1; }
repo_root=$(git rev-parse --show-toplevel)
mkdir -p "$repo_root/target"
runtime_root=$(mktemp -d "$repo_root/target/t070-runtime.XXXXXXXX")
trap 'rmdir "$runtime_root" 2>/dev/null || true' EXIT

CORDIS_T067_DSH_ROOT="$upstream" \
CORDIS_T067_RUNTIME_ROOT="$runtime_root" \
CORDIS_T067_CHROMIUM="$chromium" \
CORDIS_T067_NODE="$node" \
CORDIS_JS_NODE_EXECUTABLE="$node" \
CORDIS_T070_EVENT_RECONNECT=1 \
cargo run --locked -j 1 -p cordis-js-exact-prototype --features dsh-host --bin cordis-rs-dsh-host

residue=$(find "$runtime_root" -mindepth 1 -print -quit)
[[ -z $residue ]] || { echo "T070 left runtime residue" >&2; exit 1; }
checkout_status=$(git -C "$upstream" status --porcelain)
[[ -z $checkout_status ]] || { echo "T070 verification dirtied pinned DSH checkout" >&2; exit 1; }
echo "T070 proved real event delivery, original reconnection, post-reconnect delivery, and terminal cleanup"
