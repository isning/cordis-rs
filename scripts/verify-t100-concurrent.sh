#!/usr/bin/env bash
set -euo pipefail
repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"
mkdir -p "$repo_root/target"
run_dir="$(mktemp -d "$repo_root/target/t100-concurrent.XXXXXX")"
first_pid=""
second_pid=""
cleanup() {
  if [[ -n "$first_pid" ]]; then kill "$first_pid" 2>/dev/null || true; fi
  if [[ -n "$second_pid" ]]; then kill "$second_pid" 2>/dev/null || true; fi
  if [[ -n "$first_pid" ]]; then wait "$first_pid" 2>/dev/null || true; fi
  if [[ -n "$second_pid" ]]; then wait "$second_pid" 2>/dev/null || true; fi
  rm -rf "$run_dir" 2>/dev/null || true
}
trap cleanup EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

printf 'T100 concurrent logs: %s\n' "$run_dir"
for round in 1 2; do
  first_log="$run_dir/round-$round-first.log"
  second_log="$run_dir/round-$round-second.log"
  bash scripts/verify-t100.sh >"$first_log" 2>&1 &
  first_pid=$!
  bash scripts/verify-t100.sh >"$second_log" 2>&1 &
  second_pid=$!

  status=0
  wait "$first_pid" || status=$?
  first_pid=""
  wait "$second_pid" || status=$?
  second_pid=""
  if [[ "$status" -ne 0 ]]; then
    printf 'T100 concurrent round %s failed\n' "$round" >&2
    cat "$first_log" "$second_log" >&2
    exit "$status"
  fi

  test "$(grep -c '^T100_RECEIPT=' "$first_log")" -eq 1
  test "$(grep -c '^T100_RECEIPT=' "$second_log")" -eq 1
  grep -Fxq 'T100 receipt: 9/9 generated adapter cells verified' "$first_log"
  grep -Fxq 'T100 receipt: 9/9 generated adapter cells verified' "$second_log"
  grep -Fq 'rust-guest.component.wasm' "$first_log"
  grep -Fq 'rust-guest.component.wasm' "$second_log"
done
printf 'T100 concurrent verification: 4/4 isolated runs passed in two rounds\n'
