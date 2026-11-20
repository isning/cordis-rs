#!/usr/bin/env bash
set -Eeuo pipefail

driver=$(realpath "$(dirname "$0")/verify-t115.mjs")
root=$(git rev-parse --show-toplevel)
: "${T115_RUN:?absolute fresh output directory}"
: "${T115_CANDIDATE:?full committed candidate revision}"
: "${T115_CANONICAL_BIN:?canonical toolchain bin directory}"
: "${T115_NATIVE_BIN:?Rust and Cargo 1.88.0 bin directory}"
: "${T115_PROTOTYPE_BIN:?Rust and Cargo 1.97.0 bin directory}"
: "${CARGO_HOME:?writable offline Cargo cache copied from reviewed inputs}"
: "${LIBCLANG_PATH:?libclang directory for bindgen}"
: "${RUSTY_V8_ARCHIVE:?reviewed V8 archive}"
mode=${1:-all}
case "$mode" in all|check|msrv|package) ;; *) exit 2 ;; esac
[[ $# -le 1 && "$T115_RUN" == "$root/target/"* ]]
[[ "$(realpath -m "$T115_RUN")" == "$T115_RUN" ]]
tree=$(node "$driver" candidate "$T115_CANDIDATE")
mkdir "$T115_RUN"
run=$T115_RUN
phase=source
failure() {
  printf '{"phase":"%s","terminalOutcome":"command-failed","exitCode":%d}\n' \
    "$phase" "$1" > "$run/failure.json"
}
trap 'failure "$?"' ERR

mkdir "$run/source"
git -C "$root" archive "$T115_CANDIDATE" | tar -x -C "$run/source"
printf '%s\n' "$tree" > "$run/tree"
printf '%s\n' "$T115_CANDIDATE" > "$run/revision"
node "$driver" source "$run/source" "$tree"
cd "$run/source"
export CARGO_INCREMENTAL=0 LC_ALL=C TZ=UTC CARGO_NET_OFFLINE=true CARGO_TERM_COLOR=never
export RUSTC_WRAPPER='' RUSTC_WORKSPACE_WRAPPER=''
unset RUSTFLAGS CARGO_ENCODED_RUSTFLAGS RUSTC RUSTUP_TOOLCHAIN
jobs=${T115_JOBS:-8}

toolchain() {
  local version=$1
  cargo -vV > "$run/cargo-$version.txt"
  rustc -vV > "$run/rustc-$version.txt"
  for tool in cargo rustc; do
    grep -Fx "release: $version" "$run/$tool-$version.txt"
    grep -Fx 'host: x86_64-unknown-linux-gnu' "$run/$tool-$version.txt"
  done
}

export PATH="$T115_CANONICAL_BIN:$PATH"
phase=canonical
toolchain 1.98.1
cc --version > "$run/cc.txt"
uname -sm > "$run/platform.txt"
sha256sum "$RUSTY_V8_ARCHIVE" > "$run/v8.txt"
grep -q '^f48762ca10d1f1fc605a441c5ae430ec8ce1e9e80f14d78fbc42cb878c30b476 ' "$run/v8.txt"

run_command() {
  node "$driver" command "$run" "$phase" "$jobs" "$@"
  "$@"
}

complete_phase() {
  printf '0\n' > "$run/$phase.status"
  node "$driver" seal "$run" "$phase"
}

if [[ "$mode" == all || "$mode" == check ]]; then
  export CARGO_TARGET_DIR="$run/check-target" CARGO_BUILD_BUILD_DIR="$run/check-build"
  for phase in cold-1 cold-2 warm; do
    if [[ "$phase" != warm ]]; then
      [[ ! -e "$CARGO_TARGET_DIR" && ! -e "$CARGO_BUILD_BUILD_DIR" ]]
    fi
    run_command cargo check --locked --offline --workspace --all-targets --features cordis-js-exact-prototype/dsh-host \
      -j "$jobs" --message-format=json-render-diagnostics > "$run/$phase.jsonl" 2> "$run/$phase.log"
    complete_phase
    if [[ "$phase" == cold-1 ]]; then
      mv "$CARGO_TARGET_DIR" "$run/cold-1-target"
      mv "$CARGO_BUILD_BUILD_DIR" "$run/cold-1-build"
    fi
    node "$driver" inventory "$run" "$phase"
  done
fi

if [[ "$mode" == all || "$mode" == package ]]; then
  export CARGO_TARGET_DIR="$run/package-target" CARGO_BUILD_BUILD_DIR="$run/package-build" CARGO_BUILD_JOBS="$jobs"
  for phase in crate-package-1 crate-package-2; do
    [[ ! -e "$CARGO_TARGET_DIR" && ! -e "$CARGO_BUILD_BUILD_DIR" ]]
    export PS4='+ '
    run_command bash -x ci/package-release-crates.sh > "$run/$phase.log" 2>&1
    mv "$CARGO_TARGET_DIR" "$run/$phase-target"
    mv "$CARGO_BUILD_BUILD_DIR" "$run/$phase-build"
    complete_phase
  done
fi

check_floor() (
  local bin=$1 version=$2
  shift 2
  export PATH="$bin:$PATH"
  export CARGO_TARGET_DIR="$run/$phase-target" CARGO_BUILD_BUILD_DIR="$run/$phase-build"
  toolchain "$version"
  run_command cargo check --locked --offline --all-targets -j "$jobs" "$@"
)

if [[ "$mode" == all || "$mode" == msrv ]]; then
  phase=msrv-1.88
  check_floor "$T115_NATIVE_BIN" 1.88.0 \
    -p cordis-core -p cordis-timer -p cordis-loader -p cordis-rs -p cordis-package -p cordis-executor \
    --features cordis-executor/experimental-foreign > "$run/$phase.log" 2>&1
  complete_phase
  phase=msrv-1.97
  check_floor "$T115_PROTOTYPE_BIN" 1.97.0 --workspace \
    --features cordis-js-exact-prototype/dsh-host > "$run/$phase.log" 2>&1
  complete_phase
fi
