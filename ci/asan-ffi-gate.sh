#!/usr/bin/env bash
# asan-ffi-gate: native C11/C++17 & Stabby/C-ABI `cdylib` AddressSanitizer gate.
#
# Never runs global `-Zsanitizer=address` against Wasmtime or V8 JIT targets
# whose hardware guard-page `SIGSEGV` handlers conflict with ASan.
#
# Usage: ci/asan-ffi-gate.sh [--print-plan] [--c-header-only] [--extra-target <name>]
set -euo pipefail

cd "$(dirname "$0")/.."

print_plan=0
c_header_only=0
extra_targets=()

while [ $# -gt 0 ]; do
  case "$1" in
    --print-plan)
      print_plan=1
      shift
      ;;
    --c-header-only)
      c_header_only=1
      shift
      ;;
    --extra-target)
      extra_targets+=("${2:?missing value for --extra-target}")
      shift 2
      ;;
    *)
      printf 'asan-ffi-gate: unknown argument: %s\n' "$1" >&2
      exit 2
      ;;
  esac
done

banned_jit_re='(wasmtime|wasm_component|wasm_wasi|wasm_quotas|wasm_e4|wasm_hibernation|wasm_sdk|v8|dsh_|embedded_bun|polyglot_conformance)'
for tgt in "${extra_targets[@]+"${extra_targets[@]}"}"; do
  if printf '%s\n' "$tgt" | grep -Eq "$banned_jit_re"; then
    printf 'asan-ffi-gate: REFUSING JIT/Wasmtime/V8 target under global ASan: %s\n' "$tgt" >&2
    exit 1
  fi
done

asan_toolchain="${ASAN_TOOLCHAIN:-nightly}"
host_triple="${ASAN_HOST_TRIPLE:-$(rustc -vV | sed -n 's/^host: //p')}"

offline_args=()
if [ "${CORDIS_CI_OFFLINE:-0}" = "1" ]; then
  offline_args+=(--offline)
fi

resolve_c_compiler() {
  if [ -n "${REAL_CC:-}" ]; then
    if [ -x "$REAL_CC" ] || command -v "$REAL_CC" >/dev/null 2>&1; then
      printf '%s\n' "$REAL_CC"
      return 0
    fi
    printf 'asan-ffi-gate: explicit REAL_CC not executable: %s\n' "$REAL_CC" >&2
    return 1
  fi
  for cand in clang gcc cc; do
    if command -v "$cand" >/dev/null 2>&1; then
      printf '%s\n' "$cand"
      return 0
    fi
  done
  return 1
}

resolve_cxx_compiler() {
  if [ -n "${REAL_CXX:-}" ]; then
    if [ -x "$REAL_CXX" ] || command -v "$REAL_CXX" >/dev/null 2>&1; then
      printf '%s\n' "$REAL_CXX"
      return 0
    fi
    printf 'asan-ffi-gate: explicit REAL_CXX not executable: %s\n' "$REAL_CXX" >&2
    return 1
  fi
  for cand in clang++ g++ c++; do
    if command -v "$cand" >/dev/null 2>&1; then
      printf '%s\n' "$cand"
      return 0
    fi
  done
  return 1
}

native_executor_targets=()
if [ -f crates/cordis-backend-native/tests/native_runtime_suite/main.rs ]; then
  native_executor_targets+=(native_runtime_suite)
fi
for tgt in "${extra_targets[@]+"${extra_targets[@]}"}"; do
  native_executor_targets+=("$tgt")
done

has_conformance=0
if [ -f crates/cordis-conformance/tests/conformance/main.rs ]; then
  has_conformance=1
fi

if [ "$print_plan" = "1" ]; then
  echo "[c-header-asan] CC/CXX (-fsanitize=address,undefined -fno-omit-frame-pointer) cargo test --locked -p cordis-plugin-abi --test c_header_compile"
  for tgt in "${native_executor_targets[@]+"${native_executor_targets[@]}"}"; do
    echo "[native-suite-asan] RUSTFLAGS=-Zsanitizer=address cargo +${asan_toolchain} test --locked --target ${host_triple} -p cordis-backend-native --test ${tgt}"
  done
  if [ "$has_conformance" = "1" ]; then
    echo "[conformance-native-asan] RUSTFLAGS=-Zsanitizer=address cargo +${asan_toolchain} test --locked --target ${host_triple} -p cordis-conformance --test conformance -- stabby / c_abi"
  fi
  exit 0
fi

cc_bin="$(resolve_c_compiler)"
cxx_bin="$(resolve_cxx_compiler)"

probe_dir="$(mktemp -d "${TMPDIR:-/tmp}/cordis-asan-probe.XXXXXX")"
trap 'rm -rf "$probe_dir"' EXIT
printf 'int main(void) { return 0; }\n' >"$probe_dir/probe.c"
"$cc_bin" -fsanitize=address,undefined -fno-omit-frame-pointer "$probe_dir/probe.c" -o "$probe_dir/probe_bin"
"$probe_dir/probe_bin"

CC="$cc_bin" CXX="$cxx_bin" \
  CFLAGS="-fsanitize=address,undefined -fno-omit-frame-pointer" \
  CXXFLAGS="-fsanitize=address,undefined -fno-omit-frame-pointer" \
  cargo test ${offline_args[@]+"${offline_args[@]}"} --locked -p cordis-plugin-abi --test c_header_compile

if [ "$c_header_only" = "1" ]; then
  echo "asan-ffi-gate: clean (C11/C++17 header sanitizer check verified)"
  exit 0
fi

fixture_dir="$(
  CC="$cc_bin" \
  CFLAGS="-fsanitize=address -fno-omit-frame-pointer" \
  RUSTFLAGS="-Zsanitizer=address" \
  RUSTUP_TOOLCHAIN="${asan_toolchain}" \
  ./scripts/build-test-fixtures.sh | tail -n1
)"
[ -n "$fixture_dir" ] && [ -d "$fixture_dir" ]
export CORDIS_FIXTURE_DIR="$fixture_dir"

run_asan_cargo_test() {
  RUSTFLAGS="-Zsanitizer=address" \
    ASAN_OPTIONS="detect_leaks=0" \
    cargo "+${asan_toolchain}" test ${offline_args[@]+"${offline_args[@]}"} \
    --locked --target "$host_triple" "$@"
}

for tgt in "${native_executor_targets[@]+"${native_executor_targets[@]}"}"; do
  run_asan_cargo_test -p cordis-backend-native --test "$tgt"
done

if [ "$has_conformance" = "1" ]; then
  for driver_filter in stabby c_abi; do
    run_asan_cargo_test \
      -p cordis-conformance \
      --test conformance -- "$driver_filter" \
      --skip wasm --skip Wasm --skip v8 --skip V8 --skip bun --skip Bun
  done
fi

echo "asan-ffi-gate: clean (C11/C++17 + native Stabby/C-ABI ASan verified)"
