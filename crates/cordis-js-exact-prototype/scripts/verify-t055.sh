#!/usr/bin/env bash
set -euo pipefail

if [[ $# -lt 1 || $# -gt 2 || ( $# -eq 2 && $2 != --update-receipt ) ]]; then
  echo "usage: $0 <pinned-deepseek-harness-checkout> [--update-receipt]" >&2
  exit 2
fi

upstream=$(realpath "$1")
script_root=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
crate_root=$(cd "$script_root/.." && pwd)
[[ -f $crate_root/tests/environment_t055.rs ]] || { echo "T055_FAILURE stage=focused-input missing=tests/environment_t055.rs" >&2; exit 1; }
repo_root=$(cd "$crate_root/../.." && pwd)
cd "$repo_root"
receipt="$crate_root/fixtures/dsh/t055-verification.json"
temporary_root="$repo_root/target/verify-t055"
mkdir -p "$temporary_root"
release_artifact_sha256=f48762ca10d1f1fc605a441c5ae430ec8ce1e9e80f14d78fbc42cb878c30b476
plain_artifact_sha256=c7a90adea2ca93532a59c2e22eb41c979ae1e054ccfad2a0f786472643717702
artifact_name=librusty_v8_simdutf_release_x86_64-unknown-linux-gnu.a.gz
artifact_url="https://github.com/denoland/rusty_v8/releases/download/v150.4.0/$artifact_name"
binding_sha256=7727826ae479bdb645e807239fb12d1f8e2e23de7a6cf16f5ee592690d1d8506
binding_name=src_binding_simdutf_release_x86_64-unknown-linux-gnu.rs
binding_url="https://github.com/denoland/rusty_v8/releases/download/v150.4.0/$binding_name"
artifact_root="$temporary_root/rusty-v8-v150.4.0-$release_artifact_sha256"
artifact="$artifact_root/$artifact_name"
binding="$artifact_root/$binding_name"
cleanup_download_partials() {
  local failed=0
  [[ ! -e ${partial:-} ]] || unlink "$partial" || failed=1
  [[ ! -e ${binding_partial:-} ]] || unlink "$binding_partial" || failed=1
  return "$failed"
}
prelock_cleanup() {
  status=$?
  trap - EXIT INT TERM HUP
  cleanup_download_partials || {
    [[ $status -ne 0 ]] || status=1
  }
  exit "$status"
}
trap prelock_cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
trap 'exit 129' HUP
mkdir -p "$artifact_root"
chmod 700 "$artifact_root"
exec {artifact_lock_fd}>"$artifact_root/download.lock"
flock "$artifact_lock_fd"
local_artifact=
while IFS= read -r candidate; do
  if [[ $(sha256sum "$candidate" | cut -d' ' -f1) == "$plain_artifact_sha256" ]] \
    && ar t "$candidate" >/dev/null; then
    local_artifact=$candidate
    break
  fi
done < <(find "$repo_root/target/build" -type f -path '*/gn_out/obj/librusty_v8.a' -print 2>/dev/null)

if [[ -n $local_artifact ]]; then
  plain_artifact_root="$temporary_root/rusty-v8-v150.4.0-$plain_artifact_sha256"
  artifact="$plain_artifact_root/librusty_v8_simdutf_release_x86_64-unknown-linux-gnu.a"
  mkdir -p "$plain_artifact_root"
  chmod 700 "$plain_artifact_root"
  if [[ ! -f $artifact ]] || [[ $(sha256sum "$artifact" | cut -d' ' -f1) != "$plain_artifact_sha256" ]]; then
    [[ ! -e $artifact ]] || unlink "$artifact"
    install -m 600 "$local_artifact" "$artifact"
  fi
  artifact_sha256=$plain_artifact_sha256
elif [[ -f "$artifact" ]] && [[ $(sha256sum "$artifact" | cut -d' ' -f1) != "$release_artifact_sha256" ]]; then
  unlink "$artifact"
fi
if [[ -z $local_artifact && ! -f "$artifact" ]]; then
  partial="$artifact.partial.$$"
  if ! curl --fail --location --silent --show-error \
    --retry 5 --retry-all-errors --retry-delay 2 \
    --connect-timeout 15 --max-time 300 \
    --output "$partial" "$artifact_url"; then
    [[ ! -e "$partial" ]] || unlink "$partial"
    echo "T055 rusty_v8 artifact transport failed" >&2
    exit 1
  fi
  actual_artifact_sha256=$(sha256sum "$partial" | cut -d' ' -f1)
  if [[ "$actual_artifact_sha256" != "$release_artifact_sha256" ]]; then
    unlink "$partial"
    echo "T055 rusty_v8 artifact integrity check failed" >&2
    exit 1
  fi
  mv "$partial" "$artifact"
  chmod 600 "$artifact"
fi
if [[ -z $local_artifact ]]; then
  artifact_sha256=$release_artifact_sha256
fi
[[ $(sha256sum "$artifact" | cut -d' ' -f1) == "$artifact_sha256" ]] || {
  echo "T055 rusty_v8 artifact cache integrity check failed" >&2
  exit 1
}
if [[ -f $binding ]] && [[ $(sha256sum "$binding" | cut -d' ' -f1) != "$binding_sha256" ]]; then
  unlink "$binding"
fi
if [[ ! -f $binding ]]; then
  binding_partial="$binding.partial.$$"
  if ! curl --fail --location --silent --show-error \
    --retry 5 --retry-all-errors --retry-delay 2 \
    --connect-timeout 15 --max-time 300 \
    --output "$binding_partial" "$binding_url"; then
    [[ ! -e "$binding_partial" ]] || unlink "$binding_partial"
    echo "T055 rusty_v8 binding transport failed" >&2
    exit 1
  fi
  actual_binding_sha256=$(sha256sum "$binding_partial" | cut -d' ' -f1)
  if [[ $(stat -c %s "$binding_partial") != 39884 || "$actual_binding_sha256" != "$binding_sha256" ]]; then
    unlink "$binding_partial"
    echo "T055 rusty_v8 binding integrity check failed" >&2
    exit 1
  fi
  mv "$binding_partial" "$binding"
  chmod 600 "$binding"
fi
[[ $(stat -c %s "$binding") == 39884 && $(sha256sum "$binding" | cut -d' ' -f1) == "$binding_sha256" ]] || {
  echo "T055 rusty_v8 binding cache integrity check failed" >&2
  exit 1
}
exec {build_lock_fd}>"$temporary_root/upstream-build.flock"
flock -n "$build_lock_fd" || {
  echo "another T055 upstream build verification is running" >&2
  exit 1
}
run_root=$(mktemp -d -p "$temporary_root" 'run.XXXXXXXX')
result="$run_root/test-output.txt"
generated="$run_root/generated-receipt.json"
upstream_artifact="$upstream/packages/experimental/skill-badge/lib/index.js"
artifact_backup="$run_root/upstream-skill-badge-index.js"
cleanup() {
  status=$?
  trap - EXIT INT TERM HUP
  cleanup_failed=0
  cleanup_download_partials || cleanup_failed=1
  if [[ -f "$artifact_backup" ]]; then
    mv "$artifact_backup" "$upstream_artifact" || cleanup_failed=1
  fi
  [[ ! -e $result ]] || unlink "$result" || cleanup_failed=1
  [[ ! -e $generated ]] || unlink "$generated" || cleanup_failed=1
  rmdir "$run_root" || cleanup_failed=1
  if [[ $status -eq 0 && $cleanup_failed -ne 0 ]]; then status=1; fi
  exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
trap 'exit 129' HUP

if [[ -f "$upstream_artifact" ]]; then
  mv "$upstream_artifact" "$artifact_backup"
fi
bash "$script_root/verify-t055-dsh-pin.sh" "$upstream"
cmp "$crate_root/fixtures/dsh/skill-badge-index.js" "$upstream_artifact"
if [[ -f "$artifact_backup" ]]; then
  mv "$artifact_backup" "$upstream_artifact"
fi
(
  cd "$repo_root"
  nixpkgs=github:NixOS/nixpkgs/5d2b81a7a3be3e2f832879028e4d60abbf58e9a0
  libclang_root=$(nix eval --raw "$nixpkgs#libclang.lib")
  compiler_runtime=$(nix eval --raw "$nixpkgs#stdenv.cc.cc.lib")
  nix shell github:oxalica/rust-overlay/67f1944c7c99d8dbb57fa3d83043bc0a92cbcc56#rust_1_98_1 \
    "$nixpkgs#clang" "$nixpkgs#libclang" -c \
    env -u RUSTC_WRAPPER -u CARGO_OVERSTAY_BUILD_ROOT -u CARGO_OVERSTAY_CONFIG \
    LIBCLANG_PATH="$libclang_root/lib" \
    LD_LIBRARY_PATH="$compiler_runtime/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}" \
    CARGO_TARGET_DIR="$repo_root/target" \
    CARGO_BUILD_BUILD_DIR="$repo_root/target/build/{workspace-path-hash}" \
    RUSTY_V8_ARCHIVE="$artifact" \
    RUSTY_V8_ARCHIVE_SHA256="$artifact_sha256" \
    RUSTY_V8_SRC_BINDING_PATH="$binding" \
    cargo test -p cordis-js-exact-prototype --features test-support --test environment_t055
) 2>&1 | tee "$result"

passed=$(sed -n 's/^test result: ok\. \([0-9][0-9]*\) passed;.*/\1/p' "$result" | tail -1)
[[ "$passed" == "8" ]] || {
  echo "expected 8 focused T055 tests, observed ${passed:-none}" >&2
  exit 1
}

source_hash=$(sha256sum "$crate_root/fixtures/dsh/skill-badge-source.ts" | cut -d' ' -f1)
manifest_hash=$(sha256sum "$crate_root/fixtures/dsh/skill-badge-package.json" | cut -d' ' -f1)
artifact_hash=$(sha256sum "$crate_root/fixtures/dsh/skill-badge-index.js" | cut -d' ' -f1)
printf '%s\n' \
  '{' \
  '  "command": "bash crates/cordis-js-exact-prototype/scripts/verify-t055.sh $PINNED_DSH_CHECKOUT",' \
  '  "upstreamCommit": "fcc0ad462172522aaf5c93a7b2e01f6b9f0b0159",' \
  "  \"sourceSha256\": \"$source_hash\"," \
  "  \"manifestSha256\": \"$manifest_hash\"," \
  "  \"artifactSha256\": \"$artifact_hash\"," \
  "  \"focusedTestsPassed\": $passed" \
  '}' > "$generated"

if [[ ${2:-} == "--update-receipt" ]]; then
  cp "$generated" "$receipt"
else
  cmp "$generated" "$receipt" || {
    echo "T055 verification receipt is stale; inspect, then run with --update-receipt" >&2
    exit 1
  }
fi
echo "T055 focused verification receipt matches"
