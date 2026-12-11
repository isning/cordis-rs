#!/usr/bin/env bash
set -euo pipefail
script=$(realpath "${BASH_SOURCE[0]}")

[[ $# -eq 1 ]] || { echo "usage: $0 <pinned-deepseek-harness-checkout>" >&2; exit 2; }
upstream=$(realpath "$1")
cd "$(dirname "$script")/../../.."
expected=fcc0ad462172522aaf5c93a7b2e01f6b9f0b0159

[[ $(git -C "$upstream" rev-parse HEAD) == "$expected" ]] || {
  echo "unexpected DSH commit" >&2
  exit 1
}
[[ -z $(git -C "$upstream" status --porcelain) ]] || {
  echo "pinned DSH checkout is dirty" >&2
  exit 1
}

CORDIS_T063_DSH_ROOT="$upstream" cargo test -j 1 \
  -p cordis-js-exact-prototype --features dsh-host \
  --test dsh_first_plugin_t063 -- \
  --include-ignored --test-threads=1

[[ -z $(git -C "$upstream" status --porcelain) ]] || {
  echo "T063 verification dirtied pinned DSH checkout" >&2
  exit 1
}
echo "T063 unchanged timer Plugin reached Active, published timer, disposed cleanly, and retained exact inject pre-lifecycle failure evidence"
