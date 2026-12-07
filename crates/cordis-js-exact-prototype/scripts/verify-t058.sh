#!/usr/bin/env bash
set -euo pipefail
script=$(realpath "${BASH_SOURCE[0]}")
[[ $# -eq 1 ]] || { echo "usage: $0 <pinned-deepseek-harness-checkout>" >&2; exit 2; }
upstream=$(realpath "$1")
cd "$(dirname "$script")/../../.."
[[ -f crates/cordis-js-exact-prototype/tests/filesystem_t058.rs ]] || { echo "T058_FAILURE stage=focused-input missing=tests/filesystem_t058.rs" >&2; exit 1; }
expected=fcc0ad462172522aaf5c93a7b2e01f6b9f0b0159
[[ $(git -C "$upstream" rev-parse HEAD) == "$expected" ]] || { echo "unexpected DSH commit" >&2; exit 1; }
changes=$(git -C "$upstream" status --porcelain)
[[ -z $changes ]] || { echo "pinned DSH checkout is dirty" >&2; exit 1; }
repo_root=$(cd "$(dirname "$script")/../../.." && pwd)
mkdir -p "$repo_root/target"
run_root=$(mktemp -d -p "$repo_root/target" verify-t058.XXXXXXXX)
trap 'for file in closure.before closure.after tests; do if [[ -f $run_root/$file ]]; then unlink "$run_root/$file"; fi; done; rmdir "$run_root" 2>/dev/null || true' EXIT
cargo run -q -p cordis-js-exact-prototype --bin t058-closure-snapshot -- "$upstream" > "$run_root/closure.before"
(cd "$upstream" && corepack pnpm@11.28.5 install --frozen-lockfile && corepack pnpm@11.28.5 run build:lib:host)
cargo run -q -p cordis-js-exact-prototype --bin t058-closure-snapshot -- "$upstream" > "$run_root/closure.after"
cmp "$run_root/closure.before" "$run_root/closure.after"
changes=$(git -C "$upstream" status --porcelain)
[[ -z $changes ]] || { echo "official build dirtied pinned DSH checkout" >&2; exit 1; }
CORDIS_T058_DSH_ROOT="$upstream" cargo test -p cordis-js-exact-prototype --features test-support --test filesystem_t058 -- --include-ignored 2>&1 | tee "$run_root/tests"
passed=$(sed -n 's/^test result: ok\. \([0-9][0-9]*\) passed;.*/\1/p' "$run_root/tests" | tail -1)
[[ $passed == 5 ]] || { echo "expected 5 T058 tests, observed ${passed:-none}" >&2; exit 1; }
test 4bcb842fcc3a3de1cab53e0264e5aa1befab46be846948dc90c27d0f19e70716 = "$(sha256sum "$run_root/closure.after" | cut -d' ' -f1)"
echo "T058 clean pin, unchanged atomic-write graph, caller bytes, and filesystem profile match"
