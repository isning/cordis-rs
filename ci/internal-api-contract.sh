#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."
repo_root="$PWD"
target_dir="$repo_root/target/internal-api-contract"
mkdir -p "$target_dir"
workdir="$(mktemp -d "$target_dir/probe.XXXXXX")"
trap 'rm -rf "$workdir"' EXIT

offline_args=()
if [ "${CORDIS_CI_OFFLINE:-0}" = "1" ]; then
  offline_args+=(--offline)
fi

# Direct feature-graph probe: `cordis-timer` must never pull `cordis-core/internal-api`.
timer_features="$(cargo tree --locked "${offline_args[@]}" --manifest-path "$repo_root/crates/cordis-timer/Cargo.toml" -e features --edges normal)"
if printf '%s\n' "$timer_features" | grep -Fq 'internal-api'; then
  printf '%s\n' "$timer_features" >&2
  echo "internal-api-contract: cordis-timer unexpectedly enabled cordis-core/internal-api" >&2
  exit 1
fi

make_case() {
  local name="$1"
  mkdir -p "$workdir/$name/src"
  cp "$repo_root/Cargo.lock" "$workdir/$name/Cargo.lock"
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
cordis-timer = { path = "$repo_root/crates/cordis-timer" }
EOF
cat >"$workdir/default-core/src/main.rs" <<'EOF'
use cordis_core::service::{ExecutorLocalContract, ServiceName};
use cordis_timer::TimerExt as _;

fn main() {
    let _ = cordis_core::__internal::execution_handle;
    let _ = cordis_core::__internal::capture_foreign_context;
    let _ = cordis_core::InjectSpec::none().require_executor_local((), ());
}
EOF
if CARGO_TARGET_DIR="$target_dir" cargo check --quiet "${offline_args[@]}" --manifest-path "$workdir/default-core/Cargo.toml" >"$workdir/default-core.log" 2>&1; then
  echo "internal-api-contract: default cordis-core + cordis-timer unexpectedly exposed __internal" >&2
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
    let _ = cordis_core::__internal::execution_handle;
    let _ = cordis_core::__internal::shared_execution_handle;
    let _ = cordis_core::__internal::capture_foreign_context;
    cordis_core::__internal::detach_completion(async {});
}
EOF
CARGO_TARGET_DIR="$target_dir" cargo check --quiet "${offline_args[@]}" --manifest-path "$workdir/sibling-unification/Cargo.toml"

echo "internal-api-contract: default core + cordis-timer hidden, sibling-unified direct core reachable"
