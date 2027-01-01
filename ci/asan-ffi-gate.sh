#!/usr/bin/env bash
# asan-ffi-gate: native C11/C++17 & Stabby/C-ABI `cdylib` AddressSanitizer gate.
#
# CRITICAL INVARIANT: Never run global `-Zsanitizer=address` against Wasmtime or
# V8 JIT targets whose hardware guard-page `SIGSEGV` handlers conflict with ASan.
#
# Runs:
# 1. C11/C++17 `-fsanitize=address,undefined -fno-omit-frame-pointer` on
#    `cordis-plugin-abi --test c_header_compile`;
# 2. Linux Nightly `RUSTFLAGS="-Zsanitizer=address"` strictly on Wasmtime/V8-free
#    native FFI targets:
#    - `stabby_executor_lifecycle`
#    - `stabby_service_event_interop`
#    - `c_abi_and_core_wasm -- native_c_shared_library` (explicitly skipping all
#      Wasmtime / core-wasm tests in that file)
#    - `native_lease_unload_invariants` (or pre-T07 `e5_lease_unload_invariants`)
#    - `shared_runtime_store_invariants` (or pre-T07 `s2_runtime_store_invariants`)
#    - post-T07 `conformance` filtered strictly to `StabbyV4Driver` & `CAbiV1Driver`.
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

# Fail-closed guard against accidentally feeding Wasmtime or V8 JIT targets into ASan.
banned_jit_re='(wasmtime|wasm_component|wasm_wasi|wasm_quotas|wasm_e4|wasm_hibernation|wasm_sdk|v8|dsh_|embedded_bun|polyglot_conformance)'
for tgt in "${extra_targets[@]}"; do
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
    if command -v "$REAL_CC" >/dev/null 2>&1; then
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
    if command -v "$REAL_CXX" >/dev/null 2>&1; then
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
native_executor_targets+=("${extra_targets[@]}")

has_conformance=0
if [ -f crates/cordis-conformance/tests/conformance/main.rs ]; then
  has_conformance=1
fi

if [ "$print_plan" = "1" ]; then
  echo "step 1: CC/CXX (-fsanitize=address,undefined -fno-omit-frame-pointer) cargo test --locked -p cordis-plugin-abi --test c_header_compile"
  for tgt in "${native_executor_targets[@]}"; do
  run_asan_cargo_test \
    -p cordis-backend-native --test "$tgt"
done

if [ "$has_conformance" = "1" ]; then
  for driver_filter in stabby StabbyV4Driver c_abi CAbiV1Driver; do
    run_asan_cargo_test \
      -p cordis-conformance \
      --test conformance -- "$driver_filter" \
      --skip wasm --skip Wasm --skip v8 --skip V8 --skip bun --skip Bun
  done
fi

echo "asan-ffi-gate: clean (C11/C++17 + native Stabby/C-ABI ASan verified)"
