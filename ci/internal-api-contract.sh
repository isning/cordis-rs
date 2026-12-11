#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."
repo_root="$PWD"
target_dir="$repo_root/target/internal-api-contract"
mkdir -p "$target_dir"
workdir="$(mktemp -d "$target_dir/probe.XXXXXX")"

make_case() {
  local name="$1"
  mkdir -p "$workdir/$name/src"
}

make_case default-core
cat >"$workdir/default-core/Cargo.toml" <<EOF
[workspace]

[package]
name = "cordis-internal-default-probe"
version = "0.0.0"
edition = "2024"
publish = false

[dependencies]
cordis-core = { path = "$repo_root/crates/cordis-core" }
EOF
cat >"$workdir/default-core/src/main.rs" <<'EOF'
use cordis_core::service::{ExecutorLocalContract, ServiceName};

fn main() {
    let _ = cordis_core::__internal::generation_cleanup_admitted;
    let _ = cordis_core::InjectSpec::none().require_executor_local((), ());
}
EOF
if CARGO_TARGET_DIR="$target_dir" cargo check --quiet --manifest-path "$workdir/default-core/Cargo.toml" >"$workdir/default-core.log" 2>&1; then
  echo "internal-api-contract: default cordis-core unexpectedly exposed __internal" >&2
  exit 1
fi
grep -q '__internal' "$workdir/default-core.log" || {
  cat "$workdir/default-core.log" >&2
  echo "internal-api-contract: default-core failure was unrelated to __internal" >&2
  exit 1
}

for denied in ExecutorLocalContract ServiceName; do
  grep -Eq "(unresolved imports?|private).*$denied|$denied.*private" "$workdir/default-core.log" || {
    cat "$workdir/default-core.log" >&2
    echo "internal-api-contract: default core unexpectedly exposed $denied" >&2
    exit 1
  }
done
grep -q 'no method named `require_executor_local`' "$workdir/default-core.log" || {
  cat "$workdir/default-core.log" >&2
  exit 1
}

make_case sibling-unification
cat >"$workdir/sibling-unification/Cargo.toml" <<EOF
[workspace]

[package]
name = "cordis-internal-sibling-probe"
version = "0.0.0"
edition = "2024"
publish = false

[dependencies]
cordis-core = { path = "$repo_root/crates/cordis-core" }
cordis-timer = { path = "$repo_root/crates/cordis-timer" }
cordis-loader = { path = "$repo_root/crates/cordis-loader" }
EOF
cat >"$workdir/sibling-unification/src/main.rs" <<'EOF'
fn main() {
    let _ = cordis_core::__internal::generation_cleanup_admitted;
    cordis_core::__internal::detach_completion(async {});
}
EOF
CARGO_TARGET_DIR="$target_dir" cargo check --quiet --manifest-path "$workdir/sibling-unification/Cargo.toml"

echo "internal-api-contract: default core hidden, sibling-unified direct core reachable"
