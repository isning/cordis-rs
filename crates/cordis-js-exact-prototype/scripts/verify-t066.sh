#!/usr/bin/env bash
set -euo pipefail
script=$(realpath "${BASH_SOURCE[0]}")

[[ $# -eq 1 ]] || { echo "usage: $0 <pinned-deepseek-harness-checkout>" >&2; exit 2; }
upstream=$(realpath "$1")
cd "$(dirname "$script")/../../.."
repo_root=$(cd "$(dirname "$script")/../../.." && pwd)
expected=fcc0ad462172522aaf5c93a7b2e01f6b9f0b0159

[[ $(git -C "$upstream" rev-parse HEAD) == "$expected" ]] || { echo "unexpected DSH commit" >&2; exit 1; }
[[ -z $(git -C "$upstream" status --porcelain) ]] || { echo "pinned DSH checkout is dirty" >&2; exit 1; }

CORDIS_T066_DSH_ROOT="$upstream" cargo test -j 1 \
  -p cordis-js-exact-prototype --features dsh-host \
  --test dsh_client_boot_t066 -- \
  --include-ignored --test-threads=1 --nocapture

[[ -z $(git -C "$upstream" status --porcelain) ]] || { echo "T066 verification dirtied pinned DSH checkout" >&2; exit 1; }
echo "T066 unchanged client-modules published the exact same-input Node 73-entry boot graph; explicit Loader adapter, exact failure stage, stale generation, and terminal-zero cleanup passed"
