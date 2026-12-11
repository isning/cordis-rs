#!/usr/bin/env bash
set -euo pipefail
script=$(realpath "${BASH_SOURCE[0]}")
[[ $# -eq 1 ]] || { echo "usage: $0 <pinned-deepseek-harness-checkout>" >&2; exit 2; }
upstream=$(realpath "$1")
cd "$(dirname "$script")/../../.."
expected=fcc0ad462172522aaf5c93a7b2e01f6b9f0b0159
[[ $(git -C "$upstream" rev-parse HEAD) == "$expected" ]] || { echo "unexpected DSH commit" >&2; exit 1; }
[[ -z $(git -C "$upstream" status --porcelain) ]] || { echo "pinned DSH checkout is dirty" >&2; exit 1; }

env -u CORDIS_T065_DSH_ROOT -u CORDIS_T065_VERIFIED_INVENTORY \
  CORDIS_T064_DSH_ROOT="$upstream" cargo test -j 1 \
  -p cordis-js-exact-prototype --features dsh-host --test dsh_complete_graph_t064 -- \
  --include-ignored --exact complete_unchanged_host_graph_converges_to_explainable_states

[[ -z $(git -C "$upstream" status --porcelain) ]] || { echo "T064 verification dirtied pinned DSH checkout" >&2; exit 1; }
echo "T064 unchanged 200-row graph converged to 145 Active, 55 Pending, and zero failures; graph termination reached zero executor resources"
