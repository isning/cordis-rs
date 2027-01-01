#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."

release_crates=(
    cordis-core
    cordis-timer
    cordis-loader
    cordis-rs
)

# Guard against silently masking crates.io publish blockers with local
# `patch.crates-io.*` overrides: surface any direct or transitive workspace
# dependency (including versioned root dev-dependencies) with `publish = false`
# on a publishable release crate.
unpub_report="$(
    python3 - "${release_crates[@]}" <<'PY'
from collections import deque
import json
import subprocess
import sys

release_crates = sys.argv[1:]
meta = json.loads(
    subprocess.check_output(["cargo", "metadata", "--no-deps", "--format-version", "1"])
)
pkgs = {p["name"]: p for p in meta["packages"]}

blockers = []
for name in release_crates:
    pkg = pkgs.get(name)
    if pkg is None:
        print(f"error: release crate '{name}' not found in workspace metadata", file=sys.stderr)
        sys.exit(2)
    # Cargo encodes `publish = false` as an empty list `[]`.
    if pkg.get("publish") == []:
        continue

    visited = {name}
    reported = set()
    queue = deque([(name, [name])])
    while queue:
        cur_name, path = queue.popleft()
        cur_pkg = pkgs[cur_name]
        for dep in cur_pkg["dependencies"]:
            kind = dep.get("kind")
            if kind == "dev":
                # Only skip path-only dev-dependencies (no version requirement,
                # represented in cargo metadata as req="*" with a path) and
                # transitive dev-dependencies.
                is_path_only = dep.get("path") is not None and dep.get("req") in (None, "", "*")
                if cur_name != name or is_path_only:
                    continue
            dep_name = dep["name"]
            dep_pkg = pkgs.get(dep_name)
            if dep_pkg is None:
                continue
            scope = "optional" if dep.get("optional") else (kind or "normal")
            if dep_pkg.get("publish") == []:
                key = (name, dep_name, scope)
                if key not in reported:
                    reported.add(key)
                    chain = " -> ".join(path + [dep_name])
                    blockers.append(f"{chain} ({scope}, publish = false)")
            if dep_name not in visited:
                visited.add(dep_name)
                queue.append((dep_name, path + [dep_name]))

for line in blockers:
    print(line)
PY
)"

# release-plz bumps workspace package versions together before the new core
# crate exists in crates.io. Verify packages against the exact workspace crate
# that will be published alongside them.
core_patch=(
    --config 'patch.crates-io.cordis-core.path="crates/cordis-core"'
)

loader_patches=("${core_patch[@]}")

if [ -n "$unpub_report" ]; then
    echo "package-release-crates: publishable workspace crate(s) depend on publish = false crate(s):" >&2
    while IFS= read -r line; do printf '  - %s\n' "$line" >&2; done <<< "$unpub_report"
    if [ "${ALLOW_UNPUBLISHED_WORKSPACE_DEPS:-0}" != "1" ]; then
        echo "error: refusing to mask crates.io publish blockers with local patch.crates-io.* overrides." >&2
        echo "       Make these workspace dependencies publishable, detach them from the published manifest," >&2
        echo "       or set ALLOW_UNPUBLISHED_WORKSPACE_DEPS=1 for a non-release local dry-run." >&2
        exit 1
    fi
    echo "warning: ALLOW_UNPUBLISHED_WORKSPACE_DEPS=1 set; applying local Plugin SDK patches to cordis-loader only." >&2
    loader_patches+=(
        --config 'patch.crates-io.cordis-bundle.path="crates/cordis-bundle"'
        --config 'patch.crates-io.cordis-foreign.path="crates/cordis-foreign"'
        --config 'patch.crates-io.cordis-package.path="crates/cordis-package"'
        --config 'patch.crates-io.cordis-permissions-contract.path="crates/cordis-permissions-contract"' 
        --config 'patch.crates-io.cordis-permissions.path="crates/cordis-permissions"'
        --config 'patch.crates-io.cordis-plugin-abi.path="crates/cordis-plugin-abi"'
        --config 'patch.crates-io.cordis-plugin-macros.path="crates/cordis-plugin-macros"'
        --config 'patch.crates-io.cordis-plugin-sdk.path="crates/cordis-plugin-sdk"'
    )
fi

cargo package --locked -p cordis-core
cargo package --locked -p cordis-timer "${core_patch[@]}"
cargo package --locked -p cordis-loader "${loader_patches[@]}"
cargo package --locked -p cordis-rs "${core_patch[@]}"
