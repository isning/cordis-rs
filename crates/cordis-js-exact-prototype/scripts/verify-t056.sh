#!/usr/bin/env bash
set -euo pipefail
script=$(realpath "${BASH_SOURCE[0]}")

if [[ $# -ne 1 ]]; then
  echo "usage: $0 <pinned-deepseek-harness-checkout>" >&2
  exit 2
fi

upstream=$(realpath "$1")
cd "$(dirname "$script")/../../.."
[[ -f crates/cordis-js-exact-prototype/src/bin/t056-closure-snapshot.rs ]] || { echo "T056_FAILURE stage=focused-input missing=src/bin/t056-closure-snapshot.rs" >&2; exit 1; }
[[ -f crates/cordis-js-exact-prototype/tests/package_graph_t056.rs ]] || { echo "T056_FAILURE stage=focused-input missing=tests/package_graph_t056.rs" >&2; exit 1; }
[[ -f crates/cordis-js-exact-prototype/tests/environment_t055.rs ]] || { echo "T056_FAILURE stage=focused-input missing=tests/environment_t055.rs" >&2; exit 1; }
expected=fcc0ad462172522aaf5c93a7b2e01f6b9f0b0159
actual=$(git -C "$upstream" rev-parse HEAD)
[[ "$actual" == "$expected" ]] || { echo "unexpected DSH commit: $actual" >&2; exit 1; }
changes=$(git -C "$upstream" status --porcelain)
[[ -z $changes ]] || { echo "pinned DSH checkout is dirty" >&2; exit 1; }
package_manager=$(node -p 'require(process.argv[1]).packageManager' "$upstream/package.json")
[[ "$package_manager" == "pnpm@11.28.5" ]] || { echo "unexpected package manager: $package_manager" >&2; exit 1; }

repo_root=$(cd "$(dirname "$script")/../../.." && pwd)
mkdir -p "$repo_root/target"
run_root=$(mktemp -d -p "$repo_root/target" verify-t056.XXXXXXXX)
cleanup() {
  for file in focused-tests.txt closure.before closure.after; do
    if [[ -f $run_root/$file ]]; then unlink "$run_root/$file"; fi
  done
  find "$run_root" -depth -type d -exec rmdir {} \; 2>/dev/null || true
}
trap cleanup EXIT

cargo run -q -p cordis-js-exact-prototype --bin t056-closure-snapshot -- "$upstream" > "$run_root/closure.before"

(cd "$upstream" && corepack pnpm@11.28.5 install --frozen-lockfile && corepack pnpm@11.28.5 run build:lib:host)
cargo run -q -p cordis-js-exact-prototype --bin t056-closure-snapshot -- "$upstream" > "$run_root/closure.after"
cmp "$run_root/closure.before" "$run_root/closure.after"
changes=$(git -C "$upstream" status --porcelain)
[[ -z $changes ]] || { echo "official build dirtied pinned DSH checkout" >&2; exit 1; }

focused_output="$run_root/focused-tests.txt"
CORDIS_T056_DSH_ROOT="$upstream" cargo test -p cordis-js-exact-prototype --features test-support --test package_graph_t056 -- --include-ignored 2>&1 | tee "$focused_output"
focused_passed=$(sed -n 's/^test result: ok\. \([0-9][0-9]*\) passed;.*/\1/p' "$focused_output" | tail -1)
[[ "$focused_passed" == 16 ]] || { echo "expected 16 focused T056 tests, observed ${focused_passed:-none}" >&2; exit 1; }
test "$(cargo test -q -p cordis-js-exact-prototype --features test-support --test environment_t055 2>&1 | sed -n 's/test result: ok\. \([0-9]*\) passed;.*/\1/p' | tail -1)" = 8

graph_hash=$(sha256sum "$run_root/closure.after" | cut -d' ' -f1)
receipt="$(dirname "$script")/../fixtures/dsh/t056-verification.json"
expected_receipt=$(printf '{\n  "upstreamCommit": "%s",\n  "graphSha256": "%s",\n  "focusedTestsPassed": %s,\n  "t055RegressionPassed": 8\n}\n' "$expected" "$graph_hash" "$focused_passed")
test "$expected_receipt" = "$(cat "$receipt")" || { echo "T056 receipt mismatch" >&2; exit 1; }
echo "T056 pinned graph, frozen build, focused acceptance, and receipt match"
