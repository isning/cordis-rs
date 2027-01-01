#!/usr/bin/env bash
# miri-gate: offline `--locked` pure-Rust `unsafe` UB & alignment verification.
#
# Runs Tree Borrows + symbolic alignment checks under Miri on:
# 1. `cordis-plugin-abi --lib --no-default-features`
# 2. `cordis-plugin-sdk --lib`
# 3. Auto-activates `cordis-backend-bun --lib --no-default-features --features embedded-bun-core -- miri_`
#    as soon as `embedded-bun-core` is exposed in `crates/cordis-backend-bun/Cargo.toml` (T07+).
#
# Usage: ci/miri-gate.sh [--print-plan]
set -euo pipefail

cd "$(dirname "$0")/.."

print_plan=0
while [ $# -gt 0 ]; do
  case "$1" in
    --print-plan)
      print_plan=1
      shift
      ;;
    *)
      printf 'miri-gate: unknown argument: %s\n' "$1" >&2
      exit 2
      ;;
  esac
done

miri_toolchain="${MIRI_TOOLCHAIN:-nightly}"
export MIRIFLAGS="${MIRIFLAGS:--Zmiri-tree-borrows -Zmiri-symbolic-alignment-check}"

offline_args=()
if [ "${CORDIS_CI_OFFLINE:-0}" = "1" ]; then
  offline_args+=(--offline)
fi

has_embedded_bun_core="$(
  python3 - <<'PY'
import tomllib

data = tomllib.loads(open("crates/cordis-backend-bun/Cargo.toml", "r", encoding="utf-8").read())
print("1" if "embedded-bun-core" in data.get("features", {}) else "0")
PY
)"

commands=(
  "RUSTUP_TOOLCHAIN=$miri_toolchain cargo miri test --locked ${offline_args[*]} -p cordis-plugin-abi --lib --no-default-features -- --skip tests::native_tests::abi_future_contains_poll_and_double_drop_panics"
  "MIRIFLAGS=\"$MIRIFLAGS -Zmiri-ignore-leaks\" RUSTUP_TOOLCHAIN=$miri_toolchain cargo miri test --locked ${offline_args[*]} -p cordis-plugin-abi --lib --no-default-features -- tests::native_tests::abi_future_contains_poll_and_double_drop_panics --exact"
  "RUSTUP_TOOLCHAIN=$miri_toolchain cargo miri test --locked ${offline_args[*]} -p cordis-plugin-sdk --lib --features wasm-guest-sim"
)
if [ "$has_embedded_bun_core" = "1" ]; then
  commands+=(
    "RUSTUP_TOOLCHAIN=$miri_toolchain cargo miri test --locked ${offline_args[*]} -p cordis-backend-bun --lib --no-default-features --features embedded-bun-core -- miri_"
  )
fi

if [ "$print_plan" = "1" ]; then
  printf 'MIRIFLAGS=%s\n' "$MIRIFLAGS"
  for c in "${commands[@]}"; do
    printf '%s\n' "$c"
  done
  exit 0
fi

if [ -n "${MIRI_TOOLCHAIN:-}" ] && [ "$MIRI_TOOLCHAIN" != "nightly" ] && ! command -v rustup >/dev/null 2>&1; then
  printf 'miri-gate: explicit MIRI_TOOLCHAIN=%s requested, but rustup is not installed\n' "$MIRI_TOOLCHAIN" >&2
  exit 1
fi

if ! RUSTUP_TOOLCHAIN="$miri_toolchain" rustc -V 2>/dev/null | grep -Fq -- '-nightly'; then
  printf 'miri-gate: nightly rustc toolchain `%s` is required\n' "$miri_toolchain" >&2
  exit 1
fi

if ! RUSTUP_TOOLCHAIN="$miri_toolchain" cargo miri --version >/dev/null 2>&1; then
  printf 'miri-gate: toolchain `%s` with `miri` component is required (install via setup-rust / rustup component add miri)\n' "$miri_toolchain" >&2
  exit 1
fi

# Run all cordis-plugin-abi unit tests with full Miri leak checking enabled, except
# `abi_future_contains_poll_and_double_drop_panics` which exercises `drop_panic_payload`'s
# documented `std::mem::forget(secondary)` guard against double-panic aborts across FFI;
# that test is immediately run under Tree Borrows + symbolic alignment with `-Zmiri-ignore-leaks`.
RUSTUP_TOOLCHAIN="$miri_toolchain" cargo miri test --locked "${offline_args[@]}" \
  -p cordis-plugin-abi --lib --no-default-features \
  -- --skip tests::native_tests::abi_future_contains_poll_and_double_drop_panics

MIRIFLAGS="$MIRIFLAGS -Zmiri-ignore-leaks" \
RUSTUP_TOOLCHAIN="$miri_toolchain" cargo miri test --locked "${offline_args[@]}" \
  -p cordis-plugin-abi --lib --no-default-features \
  -- tests::native_tests::abi_future_contains_poll_and_double_drop_panics --exact

RUSTUP_TOOLCHAIN="$miri_toolchain" cargo miri test --locked "${offline_args[@]}" \
  -p cordis-plugin-sdk --lib --features wasm-guest-sim

if [ "$has_embedded_bun_core" = "1" ]; then
  RUSTUP_TOOLCHAIN="$miri_toolchain" cargo miri test --locked "${offline_args[@]}" \
    -p cordis-backend-bun --lib --no-default-features --features embedded-bun-core -- miri_
fi

printf 'miri-gate: clean (embedded_bun_core=%s)\n' "$has_embedded_bun_core"
