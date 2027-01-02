#!/usr/bin/env bash
# gates: the eight local pre-commit checks, including the floating-stable
# compatibility check. CI separately provisions the explicit MSRV compile,
# dependency audit/policy, dedicated Loom model, Miri/ASan-FFI, Verus/mutants,
# workspace coverage, and release-package jobs.
#
# The first positional argument is an optional run-id naming the log directory
# target/gates/<run-id>/ — pass one per working session (feature slug) so every
# invocation in that session writes to the same directory. Without a run-id,
# timestamp.pid is generated. target/gates/latest points at the most recent run;
# runs older than the newest 10 are pruned.
#
# Usage: ci/gates.sh [--fast] [run-id] [gate ...]   # gates default: all eight
set -u

cd "$(dirname "$0")/.."

canonical_rust="$(sed -n 's/^channel = "\([^"]*\)"$/\1/p' rust-toolchain.toml)"
[ -n "$canonical_rust" ] || { echo 'gates: missing rust-toolchain.toml channel' >&2; exit 1; }
export RUSTUP_TOOLCHAIN="$canonical_rust"

logdir=target/gates
mkdir -p "$logdir"

fast_inner_loop="${CORDIS_FAST_INNER_LOOP:-0}"
pos_args=()
while [ $# -gt 0 ]; do
  case "$1" in
    --fast)
      fast_inner_loop=1
      shift
      ;;
    *)
      pos_args+=("$1")
      shift
      ;;
  esac
done
set -- ${pos_args[@]+"${pos_args[@]}"}

canonical_gates=(toolchain fmt clippy vocab test doc examples latest)
if [ "$fast_inner_loop" = "1" ]; then
  all_gates=(toolchain fmt clippy vocab test doc examples)
  ws_flag=()
else
  all_gates=("${canonical_gates[@]}")
  ws_flag=(--workspace)
fi

is_known_gate() {
  local candidate=$1 gate
  for gate in "${canonical_gates[@]}"; do
    [ "$candidate" = "$gate" ] && return 0
  done
  return 1
}

is_active_gate() {
  local candidate=$1 gate
  for gate in "${all_gates[@]}"; do
    [ "$candidate" = "$gate" ] && return 0
  done
  return 1
}

run_id=
if [ $# -gt 0 ] && ! is_known_gate "$1"; then
  run_id=$1
  shift
fi
[ -n "$run_id" ] || run_id="$(date +%Y%m%d-%H%M%S).$$"

if [ "$run_id" = "latest" ]; then
  echo "gates: 'latest' is reserved for the latest-run symlink and gate name" >&2
  exit 2
fi
case $run_id in
  .*|*[!A-Za-z0-9._-]*)
    printf 'gates: invalid run-id: %s (use [A-Za-z0-9._-], no leading dot)\n' "$run_id" >&2
    exit 2
    ;;
esac

if [ $# -eq 0 ]; then
  gates=("${all_gates[@]}")
else
  gates=("$@")
  for g in "${gates[@]}"; do
    if [ "$g" = "latest" ] && [ "$fast_inner_loop" = "1" ]; then
      echo "gates: gate 'latest' is skipped in --fast inner-loop mode; omit --fast to run it" >&2
      exit 2
    fi
    if ! is_active_gate "$g"; then
      printf 'gates: unknown gate: %s (choose from: %s)\n' "$g" "${all_gates[*]}" >&2
      exit 2
    fi
  done
fi

run_dir="$logdir/$run_id"
mkdir -p "$run_dir" || { printf 'gates: cannot create %s\n' "$run_dir" >&2; exit 1; }
touch "$run_dir"
ln -sfn "$run_id" "$logdir/latest"
ls -1dt "$logdir"/*/ 2>/dev/null | grep -v '/latest/$' | tail -n +11 | while IFS= read -r old_run; do
  [ -n "$old_run" ] && rm -rf "$old_run"
done
printf 'run %s — logs in %s\n' "$run_id" "$run_dir"

run_with_timeout() {
  local secs="$1"
  shift
  if command -v timeout >/dev/null 2>&1; then
    timeout --kill-after=5s "$secs" "$@"
  elif command -v gtimeout >/dev/null 2>&1; then
    gtimeout --kill-after=5s "$secs" "$@"
  else
    python3 - "$secs" "$@" <<'PY'
import subprocess
import sys

secs = float(sys.argv[1])
cmd = sys.argv[2:]
try:
    res = subprocess.run(cmd, timeout=secs)
    sys.exit(res.returncode)
except subprocess.TimeoutExpired:
    sys.exit(124)
PY
  fi
}

ensure_test_fixtures() {
  if [ -f "./scripts/build-test-fixtures.sh" ]; then
    local fdir
    fdir="$(bash ./scripts/build-test-fixtures.sh | tail -n1)" || return 1
    if [ -z "$fdir" ] || [ ! -d "$fdir" ]; then
      echo "gates: build-test-fixtures.sh returned invalid directory" >&2
      return 1
    fi
    export CORDIS_FIXTURE_DIR="$fdir"
  fi
}

gate_toolchain() { ci/toolchain-contract.sh; }
gate_fmt()       { cargo fmt --all --check; }
gate_clippy()    { cargo clippy --locked ${ws_flag[@]+"${ws_flag[@]}"} --all-targets -- -D warnings; }
gate_vocab() {
  local ps_args=()
  [ "$fast_inner_loop" = "1" ] && ps_args+=(--skip-bench)
  ci/harness-vocab-scan.sh \
    && ci/guard-protected-paths.sh \
    && ci/policy-scan.sh ${ps_args[@]+"${ps_args[@]}"}
}
gate_test() {
  ensure_test_fixtures \
    && ci/internal-api-contract.sh \
    && run_with_timeout "${GATES_TEST_TIMEOUT:-300}" cargo test --locked ${ws_flag[@]+"${ws_flag[@]}"}
}
gate_doc()       { ci/readme-version-contract.sh && RUSTDOCFLAGS='-D warnings' cargo doc --locked ${ws_flag[@]+"${ws_flag[@]}"} --no-deps; }
gate_latest()    { RUSTUP_TOOLCHAIN=stable cargo check --locked --workspace --all-targets; }
gate_examples() {
  cargo build --locked ${ws_flag[@]+"${ws_flag[@]}"} || return
  local examples
  examples="$(sed -nE 's/.*cargo run (--locked )?-p ([a-z_]*) *$/\2/p' .github/workflows/ci.yml)"
  if [ -z "$examples" ]; then
    echo 'gates: no examples found in .github/workflows/ci.yml' >&2
    return 1
  fi
  local ex
  for ex in $examples; do
    run_with_timeout 120 cargo run --locked -p "$ex" < /dev/null || return
  done
}

results=()
failed=0
for g in "${gates[@]}"; do
  log="$run_dir/$g.log"
  printf '==> %-10s ' "$g"
  start_s=$SECONDS
  "gate_$g" >"$log" 2>&1
  rc=$?
  elapsed=$((SECONDS - start_s))
  if [ $rc -eq 0 ]; then
    printf 'PASS (%ds)\n' "$elapsed"
    results+=("PASS $g (${elapsed}s)")
  else
    printf 'FAIL (exit %d, %ds) — see %s\n' "$rc" "$elapsed" "$log"
    results+=("FAIL $g (exit $rc, ${elapsed}s) -> $log")
    failed=1
  fi
done

printf '\n--- summary (%s) ---\n' "$run_id"
for r in "${results[@]+"${results[@]}"}"; do
  printf '  %s\n' "$r"
done
exit $failed
