#!/usr/bin/env bash
# Run from any directory to collect V8 actor runtime latency and RSS samples.
set -euo pipefail
cd "$(dirname "$0")/.."
umask 077

output="${1:-target/benchmarks/v8-runtime/run-$(date -u +%Y%m%dT%H%M%S)-$$}"
export CORDIS_BENCHMARK_WARM_SAMPLES="${2:-10}"
[[ "$CORDIS_BENCHMARK_WARM_SAMPLES" =~ ^[1-9][0-9]*$ ]] || {
    echo 'warm sample count must be a positive integer' >&2
    exit 2
}
check_clean_source() {
    local source_status
    source_status=$(git status --porcelain --untracked-files=normal)
    if [[ -n "$source_status" ]]; then
        printf 'benchmark requires a clean source tree\n%s\n' "$source_status" >&2
        exit 2
    fi
}
check_clean_source
source_revision=$(git rev-parse HEAD)
source_tree=$(git rev-parse "$source_revision^{tree}")
compiler="${RUSTC:-rustc}"
mkdir -p "$(dirname "$output")"
mkdir "$output"
echo "benchmark output directory: $output"
stage_name=coordinates
finish() {
    local status=$?
    printf 'stage=%s\nexitCode=%s\n' "$stage_name" "$status" > "$output/status.txt"
}
trap finish EXIT

{
    date -u +%FT%TZ
    printf 'sourceRevision=%s\nsourceTree=%s\n' "$source_revision" "$source_tree"
    uname -srm
    awk -F: '/^model name/ {print; exit}' /proc/cpuinfo || true
    awk '/^Cpus_allowed_list:/' /proc/self/status || true
    "$compiler" -vV
    cargo -V
    printf 'warmSamples=%s\nprofile=release\ntokioWorkers=2\n' "$CORDIS_BENCHMARK_WARM_SAMPLES"
} > "$output/coordinates.txt" 2>&1

stage_name=toolchain
"$compiler" -vV > "$output/compiler.txt"
args=(--locked --release -p cordis-backend-v8 --features test-support --test v8_runtime_suite)
stage_name=build
cargo test "${args[@]}" --no-run > "$output/build.log" 2>&1
stage_name=probe
timeout --kill-after=5s 120s cargo test "${args[@]}" -- --exact actor_performance::performance --nocapture \
    --test-threads=1 > "$output/probe.log" 2>&1
if ! grep -Fxq 'test actor_performance::performance ... ok' "$output/probe.log" ||
   ! grep -Eq '^test result: ok\. 1 passed; 0 failed; 0 ignored; 0 measured;' "$output/probe.log"; then
    echo 'benchmark requires one successful probe run' >&2
    exit 1
fi
stage_name=source-check
check_clean_source >> "$output/probe.log" 2>&1
if [[ $(git rev-parse HEAD) != "$source_revision" ]]; then
    echo 'source revision changed during benchmark run' >> "$output/probe.log"
    exit 2
fi
stage_name=complete
