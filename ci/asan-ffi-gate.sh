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
if [ -f crates/cordis-executor/tests/native_runtime_suite/main.rs ]; then
  native_executor_targets+=(native_runtime_suite)
else
  native_executor_targets+=(stabby_executor_lifecycle stabby_service_event_interop)
  [ -f crates/cordis-executor/tests/native_lease_unload_invariants.rs ] && native_executor_targets+=(native_lease_unload_invariants)
  [ -f crates/cordis-executor/tests/shared_runtime_store_invariants.rs ] && native_executor_targets+=(shared_runtime_store_invariants)
fi

native_executor_targets+=("${extra_targets[@]}")

has_conformance=0
if [ -f crates/cordis-executor/tests/conformance/main.rs ] || [ -f crates/cordis-executor/tests/conformance.rs ]; then
  has_conformance=1
fi

if [ "$print_plan" = "1" ]; then
  echo "step 1: CC/CXX (-fsanitize=address,undefined -fno-omit-frame-pointer) cargo test --locked -p cordis-plugin-abi --test c_header_compile"
  for tgt in "${native_executor_targets[@]}"; do
    if [ "$tgt" = "native_runtime_suite" ]; then
      printf 'step 2: RUSTUP_TOOLCHAIN=%s RUSTFLAGS="-Zsanitizer=address" cargo test --locked --target %s -p cordis-executor --features experimental-foreign --test native_runtime_suite -- --skip wasmtime_executor_auto_routes_core_wasm_c_abi_and_releases_stores --skip invalid_symbols_malformed_buffers_and_guest_traps_fail_cleanly --skip core_wasm_host_call_rejects_invalid_out_ptrs_before_emitting_event --skip wasm_context_routing --skip wasm_pooling_hibernation\n' \
        "$asan_toolchain" "$host_triple"
    else
      printf 'step 2: RUSTUP_TOOLCHAIN=%s RUSTFLAGS="-Zsanitizer=address" cargo test --locked --target %s -p cordis-executor --features experimental-foreign --test %s\n' \
        "$asan_toolchain" "$host_triple" "$tgt"
    fi
  done
  if [ "$has_conformance" = "1" ]; then
    printf 'step 4: RUSTUP_TOOLCHAIN=%s RUSTFLAGS="-Zsanitizer=address" cargo test --locked --target %s -p cordis-executor --features experimental-foreign --test conformance -- stabby --skip wasm --skip v8 --skip bun && ... c_abi\n' \
      "$asan_toolchain" "$host_triple"
  fi
  exit 0
fi

real_cc="$(resolve_c_compiler)" || { echo "asan-ffi-gate: no C compiler found" >&2; exit 1; }
real_cxx="$(resolve_cxx_compiler)" || { echo "asan-ffi-gate: no C++ compiler found" >&2; exit 1; }

wrap_dir="$(mktemp -d "${TMPDIR:-/tmp}/cordis-asan-cc.XXXXXX")"
trap 'rm -rf "$wrap_dir"' EXIT

cat >"$wrap_dir/cc-asan" <<EOF
#!/usr/bin/env bash
exec "$real_cc" -fsanitize=address,undefined -fno-omit-frame-pointer "\$@"
EOF
cat >"$wrap_dir/cxx-asan" <<EOF
#!/usr/bin/env bash
exec "$real_cxx" -fsanitize=address,undefined -fno-omit-frame-pointer "\$@"
EOF
chmod +x "$wrap_dir/cc-asan" "$wrap_dir/cxx-asan"

export ASAN_OPTIONS="${ASAN_OPTIONS:-detect_leaks=1:halt_on_error=1}"
export UBSAN_OPTIONS="${UBSAN_OPTIONS:-print_stacktrace=1:halt_on_error=1}"

# Step 1: C11 & C++17 header compile-and-run under ASan + UBSan.
CC="$wrap_dir/cc-asan" CXX="$wrap_dir/cxx-asan" \
  cargo test --locked "${offline_args[@]}" -p cordis-plugin-abi --test c_header_compile

if [ "$c_header_only" = "1" ]; then
  echo "asan-ffi-gate: clean (c_header_compile ASan+UBSan verified)"
  exit 0
fi

if [ "$(uname -s)" != "Linux" ]; then
  echo "asan-ffi-gate: skipping Linux Nightly -Zsanitizer=address pass on non-Linux host"
  exit 0
fi

if [ -n "${ASAN_TOOLCHAIN:-}" ] && [ "$ASAN_TOOLCHAIN" != "nightly" ] && ! command -v rustup >/dev/null 2>&1; then
  printf 'asan-ffi-gate: explicit ASAN_TOOLCHAIN=%s requested, but rustup is not installed\n' "$ASAN_TOOLCHAIN" >&2
  exit 1
fi

if ! RUSTUP_TOOLCHAIN="$asan_toolchain" rustc -V 2>/dev/null | grep -Fq -- '-nightly'; then
  printf 'asan-ffi-gate: nightly toolchain `%s` is required for -Zsanitizer=address\n' "$asan_toolchain" >&2
  exit 1
fi

# For dlopen'd C shared libraries inside a Rust `-Zsanitizer=address` host binary,
# compile C `.so` fixtures with `-fno-omit-frame-pointer` (linking against the
# Rust host binary's ASan runtime without duplicate static libubsan symbols).
cat >"$wrap_dir/cc-cdylib" <<EOF
#!/usr/bin/env bash
exec "$real_cc" -fno-omit-frame-pointer -g "\$@"
EOF
chmod +x "$wrap_dir/cc-cdylib"

# Scope `-Zsanitizer=address` strictly to target crates via `CARGO_BUILD_TARGET` +
# `CARGO_TARGET_<TRIPLE>_RUSTFLAGS` (and unset global `RUSTFLAGS`) so nested
# `cargo build` calls compiling `stabby` guest `cdylib` fixtures do not pass
# `-Zsanitizer=address` to host proc-macro crates (`rustversion`, `serde_derive`),
# while `-Clink-arg=-rdynamic` exports `__asan_*` runtime symbols from the host
# test binary to `dlopen`ed `cdylib`s.
# Note: Step 1 (`c_header_compile`) ran above with `detect_leaks=1`; the Rust
# `cordis-executor` native FFI tests intentionally exercise `RetainMapping`
# (`PreloadedRuntime` / `StabbyUnloadPolicy::RetainMapping` `std::mem::forget`)
# and `Box::leak` lease probes, so run them with `detect_leaks=0:halt_on_error=1`.
triple_env="$(printf '%s' "$host_triple" | tr '[:lower:]-.' '[:upper:]__')"
target_rustflags_var="CARGO_TARGET_${triple_env}_RUSTFLAGS"
existing_target_rustflags="${!target_rustflags_var:-${RUSTFLAGS:-}}"
asan_rustflags="${existing_target_rustflags:+$existing_target_rustflags }-Zsanitizer=address -Cforce-frame-pointers=yes -Clink-arg=-rdynamic"
asan_exec_options="${CORDIS_ASAN_EXEC_OPTIONS:-detect_leaks=0:halt_on_error=1}"

run_asan_cargo_test() {
  env -u RUSTFLAGS \
    ASAN_OPTIONS="$asan_exec_options" \
    CC="$wrap_dir/cc-cdylib" \
    RUSTUP_TOOLCHAIN="$asan_toolchain" \
    CARGO_BUILD_TARGET="$host_triple" \
    "${target_rustflags_var}=${asan_rustflags}" \
    cargo test --locked "${offline_args[@]}" "$@"
}

if [ -x "./scripts/build-test-fixtures.sh" ]; then
  CORDIS_FIXTURE_DIR="$(CC="$wrap_dir/cc-cdylib" ./scripts/build-test-fixtures.sh --print-dir)"
  export CORDIS_FIXTURE_DIR
  CC="$wrap_dir/cc-cdylib" ./scripts/build-test-fixtures.sh
fi

for tgt in "${native_executor_targets[@]}"; do
  if [ "$tgt" = "native_runtime_suite" ]; then
    run_asan_cargo_test \
      -p cordis-executor --features experimental-foreign --test native_runtime_suite -- \
      --skip wasmtime_executor_auto_routes_core_wasm_c_abi_and_releases_stores \
      --skip invalid_symbols_malformed_buffers_and_guest_traps_fail_cleanly \
      --skip core_wasm_host_call_rejects_invalid_out_ptrs_before_emitting_event \
      --skip wasm_context_routing \
      --skip wasm_pooling_hibernation
  else
    run_asan_cargo_test \
      -p cordis-executor --features experimental-foreign --test "$tgt"
  fi
done

if [ "$has_conformance" = "1" ]; then
  for driver_filter in stabby StabbyV4Driver c_abi CAbiV1Driver; do
    run_asan_cargo_test \
      -p cordis-executor --features experimental-foreign \
      --test conformance -- "$driver_filter" \
      --skip wasm --skip Wasm --skip v8 --skip V8 --skip bun --skip Bun
  done
fi

echo "asan-ffi-gate: clean (C11/C++17 + native Stabby/C-ABI ASan verified)"
