#!/usr/bin/env bash
# Run from any directory. Select Rust 1.98.1 before invoking this script.
set -euo pipefail
cd "$(dirname "$0")/.."
umask 077

output="${1:-target/production/T116/run-$(date -u +%Y%m%dT%H%M%S)-$$}"
export T116_WARM_SAMPLES="${2:-10}"
[[ "$T116_WARM_SAMPLES" =~ ^[1-9][0-9]*$ ]] || {
    echo 'warm sample count must be a positive integer' >&2
    exit 2
}
check_clean_source() {
    local source_status
    source_status=$(git status --porcelain --untracked-files=normal)
    if [[ -n "$source_status" ]]; then
        printf 'T116 requires a clean source tree\n%s\n' "$source_status" >&2
        exit 2
    fi
}
check_clean_source
source_revision=$(git rev-parse HEAD)
source_tree=$(git rev-parse "$source_revision^{tree}")
compiler="${RUSTC:-rustc}"
mkdir -p "$(dirname "$output")"
mkdir "$output"
echo "T116 evidence directory: $output"
phase=coordinates
finish() {
    local status=$?
    printf 'releaseAcceptance=pending-T114\nphase=%s\nexitCode=%s\n' "$phase" "$status" > "$output/status.txt"
}
trap finish EXIT

{
    date -u +%FT%TZ
    printf 'sourceRevision=%s\nsourceTree=%s\n' "$source_revision" "$source_tree"
    uname -srm
    awk -F: '/^model name/ {print; exit}' /proc/cpuinfo
    awk '/^Cpus_allowed_list:/' /proc/self/status
    "$compiler" -vV
    cargo -V
    printf 'warmSamples=%s\nprofile=release\ntokioWorkers=2\n' "$T116_WARM_SAMPLES"
} > "$output/coordinates.txt" 2>&1

phase=toolchain
[[ "$("$compiler" --version)" == 'rustc 1.98.1 (48a229cea 2026-09-01)' ]] || {
    echo 'T116 requires canonical rustc 1.98.1' >&2
    exit 2
}
"$compiler" -vV > "$output/compiler.txt"
args=(--locked --release -p cordis-js-exact-prototype --features test-support --test t116_performance)
phase=build
cargo test "${args[@]}" --no-run > "$output/build.log" 2>&1
phase=probe
# Bound a stalled guest or cleanup. The last started stage is flushed to probe.log.
timeout --kill-after=5s 120s cargo test "${args[@]}" -- --ignored --exact t116_performance --nocapture \
    --test-threads=1 > "$output/probe.log" 2>&1
if ! grep -Fxq 'test t116_performance ... ok' "$output/probe.log" ||
   ! grep -Eq '^test result: ok\. 1 passed; 0 failed; 0 ignored; 0 measured;' "$output/probe.log"; then
    echo 'T116 requires one successful benchmark test' >&2
    exit 1
fi
phase=source-check
check_clean_source >> "$output/probe.log" 2>&1
if [[ $(git rev-parse HEAD) != "$source_revision" ]]; then
    echo 'T116 source revision changed during the run' >> "$output/probe.log"
    exit 2
fi
phase=complete
