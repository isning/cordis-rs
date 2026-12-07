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
    git rev-parse HEAD
    git status --short --untracked-files=normal
    sha256sum Cargo.lock crates/cordis-js-exact-prototype/Cargo.toml \
        crates/cordis-js-exact-prototype/src/actor.rs crates/cordis-js-exact-prototype/src/lib.rs \
        crates/cordis-js-exact-prototype/src/v8_host.rs crates/cordis-js-exact-prototype/src/wire_projections.rs \
        crates/cordis-js-exact-prototype/src/compatibility_module_loader.rs crates/cordis-js-exact-prototype/src/actor/managed_loader.rs \
        crates/cordis-js-exact-prototype/src/child_ops.rs crates/cordis-js-exact-prototype/src/event_ops.rs \
        crates/cordis-js-exact-prototype/src/service_ops.rs \
        crates/cordis-js-exact-prototype/src/domain_retirement.rs \
        crates/cordis-js-exact-prototype/src/actor/fixture_eval.rs \
        crates/cordis-js-exact-prototype/src/actor/portable_guest.rs \
        crates/cordis-js-exact-prototype/src/actor/package_activation.rs \
        crates/cordis-js-exact-prototype/src/actor/loader_guest.rs \
        crates/cordis-js-exact-prototype/src/actor/guest_config.rs \
        crates/cordis-js-exact-prototype/src/actor/guest_module.rs \
        crates/cordis-js-exact-prototype/src/actor/portable_provider.rs \
        crates/cordis-js-exact-prototype/src/actor/run_loop.rs \
        crates/cordis-js-exact-prototype/src/actor/run_loop/portable_calls.rs \
        crates/cordis-js-exact-prototype/src/portable_ops.rs \
        crates/cordis-js-exact-prototype/src/portable_ops/{capability,event,service}.rs \
        crates/cordis-js-exact-prototype/tests/t116_performance.rs scripts/benchmark-t116.sh
    uname -srm
    awk -F: '/^model name/ {print; exit}' /proc/cpuinfo
    awk '/^Cpus_allowed_list:/' /proc/self/status
    rustc -vV
    cargo -V
    printf 'warmSamples=%s\nprofile=release\ntokioWorkers=2\n' "$T116_WARM_SAMPLES"
} > "$output/coordinates.txt" 2>&1

phase=toolchain
compiler="${RUSTC:-rustc}"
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
phase=complete
