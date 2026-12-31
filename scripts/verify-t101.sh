#!/usr/bin/env bash
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"
mkdir -p "$repo_root/target"

# T094-T099 retain their own ticket-local evidence paths. Serialize only this
# aggregate stage transaction; each T101 invocation still owns unique logs.
exec 9>"$repo_root/target/t101.lock"
if command -v flock >/dev/null 2>&1; then
  flock 9
else
  python3 -c 'import fcntl; fcntl.flock(9, fcntl.LOCK_EX)'
fi

out="$(mktemp -d "$repo_root/target/t101.XXXXXX")"
files=(
  "$out/T093.log" "$out/T094.log" "$out/T095.log" "$out/T096.log"
  "$out/T097.log" "$out/T098.log" "$out/T099.log" "$out/T100.log"
  "$out/T093.receipt.json" "$out/T101.receipt.log"
)
cleanup() {
  rm -- "${files[@]}" 2>/dev/null || true
  rmdir -- "$out" 2>/dev/null || true
}
trap cleanup EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

run_ticket() {
  local ticket="$1"
  shift
  if "$@" >"$out/$ticket.log" 2>&1; then
    printf 'PASS %s\n' "$ticket"
  else
    local status=$?
    printf 'FAIL %s (exit %s)\n' "$ticket" "$status" >&2
    tail -200 "$out/$ticket.log" >&2
    return "$status"
  fi
}

run_ticket T093 env CORDIS_T093_RECEIPT="$out/T093.receipt.json" \
  bash scripts/verify-t093-portable-schema.sh
run_ticket T094 bash crates/cordis-js-exact-prototype/scripts/verify-t094.sh
run_ticket T095 bash crates/cordis-js-exact-prototype/scripts/verify-t095.sh
run_ticket T096 bash scripts/verify-t096.sh
run_ticket T097 bash scripts/verify-t097.sh
run_ticket T098 bash scripts/verify-t098.sh
run_ticket T099 bash scripts/verify-t099.sh
run_ticket T100 bash scripts/verify-t100.sh

node scripts/verify-t101-receipt.mjs "$out" | tee "$out/T101.receipt.log"
grep -Fq 'T101 interoperability stage gate' docs/prototypes/t101-interoperability-stage-gate.md
bash -n scripts/verify-t101.sh
node --check scripts/verify-t101-receipt.mjs
git diff --check
