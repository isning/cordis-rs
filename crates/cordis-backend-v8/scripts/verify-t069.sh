#!/usr/bin/env bash
set -euo pipefail
script=$(realpath "${BASH_SOURCE[0]}")

[[ $# -eq 1 ]] || { echo "usage: $0 <pinned-deepseek-harness-checkout>" >&2; exit 2; }
upstream=$(realpath "$1")
cd "$(dirname "$script")/../../.."
expected=fcc0ad462172522aaf5c93a7b2e01f6b9f0b0159

[[ $(git -C "$upstream" rev-parse HEAD) == "$expected" ]] || { echo "unexpected DSH commit" >&2; exit 1; }
[[ -z $(git -C "$upstream" status --porcelain) ]] || { echo "pinned DSH checkout is dirty" >&2; exit 1; }
chromium=${CORDIS_T069_CHROMIUM:-$(command -v chromium || command -v chromium-browser || true)}
[[ -n "$chromium" ]] || { echo "set CORDIS_T069_CHROMIUM to a Chromium executable" >&2; exit 1; }
node=${CORDIS_T069_NODE:-$(command -v node || true)}
[[ -n "$node" ]] || { echo "set CORDIS_T069_NODE to a Node executable" >&2; exit 1; }
repo_root=$(git rev-parse --show-toplevel)
mkdir -p "$repo_root/target"
runtime_root=$(mktemp -d "$repo_root/target/t069-runtime.XXXXXXXX")
trap 'rmdir "$runtime_root" 2>/dev/null || true' EXIT

for run in 1 2; do
  residue=$(find "$runtime_root" -mindepth 1 -print -quit)
  [[ -z $residue ]] || { echo "runtime residue before T069 run $run" >&2; exit 1; }
  CORDIS_T067_RUNTIME_ROOT="$runtime_root" CORDIS_T067_DSH_ROOT="$upstream" CORDIS_T067_CHROMIUM="$chromium" CORDIS_T067_NODE="$node" cargo test -j 1 \
    -p cordis-js-exact-prototype \
    --features dsh-host --test dsh_static_client_t067 unchanged_web_profile_serves_the_original_client_bundles -- \
    --exact --include-ignored --test-threads=1
  residue=$(find "$runtime_root" -mindepth 1 -print -quit)
  [[ -z $residue ]] || { echo "T069 run $run left runtime residue" >&2; exit 1; }
done

[[ -z $(git -C "$upstream" status --porcelain) ]] || { echo "T069 verification dirtied pinned DSH checkout" >&2; exit 1; }
echo "T069 twice proved authenticated original Gateway Remote success, original refusal/error envelopes, and terminal cleanup"
