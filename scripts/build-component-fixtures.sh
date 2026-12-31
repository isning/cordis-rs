#!/usr/bin/env bash
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
crate="$repo_root/crates/cordis-wasm-prototype"
out="${CORDIS_COMPONENT_OUT:-$repo_root/.scratch/wasm-components}"
cargo_home="${CORDIS_CARGO_HOME:-$repo_root/.scratch/cargo}"
stage="${1:-all}"
mode="${2:---verify}"
nixpkgs_ref="github:NixOS/nixpkgs/d4f25a3e562008648d45bcf2d70bcc7422cad84e?narHash=sha256-x9sADJvoVG0L6RejZB%2B%2FBB4YiGZFBZrfTlhF4uBq1tQ%3D"

usage() {
  echo "usage: $0 [all|rust|c|wasi] [--verify|--update]" >&2
  exit 2
}

[[ $# -le 2 ]] || usage
case "$stage" in
  all|rust|c|wasi) ;;
  *) usage ;;
esac
case "$mode" in
  --verify|--update) ;;
  *) usage ;;
esac

mkdir -p "$out"

artifacts=()

if [[ "$stage" == all || "$stage" == rust ]]; then
  node "$crate/scripts/generate-portable-echo-wasm.mjs" --check
  node "$repo_root/crates/cordis-executor/scripts/generate-portable-event.mjs" --check
  nix shell "$nixpkgs_ref#rustc" "$nixpkgs_ref#cargo" "$nixpkgs_ref#lld" -c env \
    -u RUSTFLAGS -u CARGO_ENCODED_RUSTFLAGS CARGO_HOME="$cargo_home" cargo build \
      --manifest-path "$crate/fixtures/rust-guest/Cargo.toml" \
      --locked --target wasm32-unknown-unknown --release
  nix shell "$nixpkgs_ref#wasm-tools" -c wasm-tools component new \
    "$crate/fixtures/rust-guest/target/wasm32-unknown-unknown/release/cordis_wasm_rust_guest.wasm" \
    -o "$out/rust-guest.component.wasm"
  artifacts+=(rust-guest.component.wasm)
fi

if [[ "$stage" == all || "$stage" == wasi ]]; then
  node "$crate/scripts/generate-wasi-world.mjs" --check
  (
    cd "$repo_root"
    WKG_CACHE_DIR="$repo_root/.scratch/wkg-cache" \
      nix run "$nixpkgs_ref#wkg" -- wit fetch \
        -d "$crate/fixtures/wasi-guest/wit" -t wasm
  )
  nix shell "$nixpkgs_ref#rustc" "$nixpkgs_ref#cargo" "$nixpkgs_ref#lld" -c env \
    -u CARGO_ENCODED_RUSTFLAGS CARGO_HOME="$cargo_home" \
    RUSTFLAGS="--remap-path-prefix=$repo_root=/cordis-fixture --remap-path-prefix=$cargo_home=/cargo-home" \
    cargo build \
      --manifest-path "$crate/fixtures/wasi-guest/Cargo.toml" \
      --locked --target wasm32-unknown-unknown --release
  nix shell "$nixpkgs_ref#wasm-tools" -c wasm-tools component new \
    "$crate/fixtures/wasi-guest/target/wasm32-unknown-unknown/release/cordis_wasm_wasi_guest.wasm" \
    -o "$out/wasi-guest.named.component.wasm"
  # LLVM suffixes in function names can change with the build path.
  nix shell "$nixpkgs_ref#wasm-tools" -c wasm-tools strip -d '^name$' \
    "$out/wasi-guest.named.component.wasm" -o "$out/wasi-guest.component.wasm"
  artifacts+=(wasi-guest.component.wasm)
fi

if [[ "$stage" == all || "$stage" == c ]]; then
  c_build="$(mktemp -d "$out/c-build.XXXXXX")"
  trap 'rm -rf "$c_build"' EXIT
  nix shell "$nixpkgs_ref#wit-bindgen" -c wit-bindgen c --world plugin --autodrop-borrows yes \
    --out-dir "$c_build" "$crate/wit"
  cp "$crate/fixtures/c-guest/guest.c" "$c_build/guest.c"
  nix shell "$nixpkgs_ref#pkgsCross.wasi32.stdenv.cc" \
    "$nixpkgs_ref#pkgsCross.wasi32.stdenv.cc.bintools" -c wasm32-unknown-wasip1-clang \
    -O2 -nostartfiles -Wl,--no-entry -Wl,--export-dynamic \
    -I"$c_build" "$c_build/plugin.c" "$c_build/guest.c" \
    "$c_build/plugin_component_type.o" -o "$out/c-guest.core.wasm"
  nix shell "$nixpkgs_ref#wasm-tools" -c wasm-tools component new \
    "$out/c-guest.core.wasm" -o "$out/c-guest.component.wasm"
  artifacts+=(c-guest.component.wasm)
fi

for artifact in "${artifacts[@]}"; do
  nix shell "$nixpkgs_ref#wasm-tools" -c wasm-tools validate --features component-model \
    "$out/$artifact"
  if [[ "$mode" == --update ]]; then
    cp "$out/$artifact" "$crate/tests/fixtures/$artifact"
  else
    cmp "$out/$artifact" "$crate/tests/fixtures/$artifact"
  fi
done

if command -v sha256sum >/dev/null 2>&1; then
  sha256sum "${artifacts[@]/#/$out/}" > "$out/SHA256SUMS"
else
  shasum -a 256 "${artifacts[@]/#/$out/}" > "$out/SHA256SUMS"
fi
