#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."

# release-plz bumps workspace package versions together before the new core
# crate exists in crates.io. Verify packages against the exact workspace crates
# that will be published alongside them.
#
# TEMPORARY (P1-4): `cordis-executor`, `cordis-permissions`, `cordis-plugin-abi`,
# `cordis-plugin-macros`, and `cordis-plugin-sdk` currently have `publish = false`,
# but `cordis-loader` references them as optional/dev workspace dependencies.
# Keep these `--config patch.crates-io.*` overrides only until the Plugin SDK
# crates are published (or detached from `cordis-loader`'s published manifest),
# so `cargo package --locked -p cordis-loader` continues to verify cleanly in CI.
workspace_patches=(
    --config 'patch.crates-io.cordis-core.path="crates/cordis-core"'
    --config 'patch.crates-io.cordis-executor.path="crates/cordis-executor"'
    --config 'patch.crates-io.cordis-permissions.path="crates/cordis-permissions"'
    --config 'patch.crates-io.cordis-plugin-abi.path="crates/cordis-plugin-abi"'
    --config 'patch.crates-io.cordis-plugin-macros.path="crates/cordis-plugin-macros"'
    --config 'patch.crates-io.cordis-plugin-sdk.path="crates/cordis-plugin-sdk"'
)

cargo package --locked -p cordis-core
cargo package --locked -p cordis-timer "${workspace_patches[@]}"
cargo package --locked -p cordis-loader "${workspace_patches[@]}"
cargo package --locked -p cordis-rs "${workspace_patches[@]}"
