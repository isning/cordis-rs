#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."

release_crates=(
    cordis-core
    cordis-timer
    cordis-permissions-contract
    cordis-permissions
    cordis-bundle
    cordis-package
    cordis-plugin-abi
    cordis-plugin-macros
    cordis-plugin-sdk
    cordis-foreign
    cordis-loader
    cordis-rs
)

offline_args=()
if [ "${CORDIS_CI_OFFLINE:-0}" = "1" ]; then
    offline_args+=(--offline)
fi

# Enforce bidirectional set equality between `release_crates` and workspace
# members where `publish != false`, and fail closed on any direct or transitive
# dependency (including versioned root dev-dependencies) marked `publish = false`.
python3 - "${release_crates[@]}" <<'PY'
from collections import deque
import json
import subprocess
import sys

release_crates = sys.argv[1:]
release_set = set(release_crates)
if len(release_set) != len(release_crates):
    print("error: duplicate crate entry in release_crates", file=sys.stderr)
    sys.exit(2)

meta = json.loads(
    subprocess.check_output(["cargo", "metadata", "--no-deps", "--format-version", "1"])
)
ws_member_ids = set(meta["workspace_members"])
pkgs = {p["name"]: p for p in meta["packages"] if p["id"] in ws_member_ids}

actual_publishable = {
    name for name, pkg in pkgs.items() if pkg.get("publish") != []
}

missing_from_list = sorted(actual_publishable - release_set)
marked_unpub_in_list = sorted(release_set - actual_publishable)
if missing_from_list or marked_unpub_in_list:
    if missing_from_list:
        print(
            "error: publishable workspace crate(s) missing from ci/package-release-crates.sh: "
            + ", ".join(missing_from_list),
            file=sys.stderr,
        )
    if marked_unpub_in_list:
        print(
            "error: release_crates entry marked `publish = false` or absent from workspace: "
            + ", ".join(marked_unpub_in_list),
            file=sys.stderr,
        )
    sys.exit(1)

blockers = []
for name in release_crates:
    visited = {name}
    reported = set()
    queue = deque([(name, [name])])
    while queue:
        cur_name, path = queue.popleft()
        cur_pkg = pkgs[cur_name]
        for dep in cur_pkg["dependencies"]:
            kind = dep.get("kind")
            if kind == "dev":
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

if blockers:
    print(
        "package-release-crates: publishable workspace crate(s) depend on `publish = false` crate(s):",
        file=sys.stderr,
    )
    for line in blockers:
        print(f"  - {line}", file=sys.stderr)
    sys.exit(1)
PY

# release-plz bumps workspace package versions together before the new version
# exists on crates.io. Patch all 12 sibling workspace crates locally so each
# `cargo package` verification build compiles against the exact workspace tree.
profile_configs=(
    --config 'profile.dev.debug="line-tables-only"'
    --config 'profile.dev.package."*".debug=false'
)

workspace_patches=(
    "${profile_configs[@]}"
    --config 'patch.crates-io.cordis-core.path="crates/cordis-core"'
    --config 'patch.crates-io.cordis-timer.path="crates/cordis-timer"'
    --config 'patch.crates-io.cordis-permissions-contract.path="crates/cordis-permissions-contract"'
    --config 'patch.crates-io.cordis-permissions.path="crates/cordis-permissions"'
    --config 'patch.crates-io.cordis-bundle.path="crates/cordis-bundle"'
    --config 'patch.crates-io.cordis-package.path="crates/cordis-package"'
    --config 'patch.crates-io.cordis-plugin-abi.path="crates/cordis-plugin-abi"'
    --config 'patch.crates-io.cordis-plugin-macros.path="crates/cordis-plugin-macros"'
    --config 'patch.crates-io.cordis-plugin-sdk.path="crates/cordis-plugin-sdk"'
    --config 'patch.crates-io.cordis-foreign.path="crates/cordis-foreign"'
    --config 'patch.crates-io.cordis-loader.path="crates/cordis-loader"'
    --config 'patch.crates-io.cordis-rs.path="crates/cordis"'
)

for crate in "${release_crates[@]}"; do
    echo "=== Packaging $crate ==="
    if [ "$crate" = "cordis-core" ]; then
        cargo package --locked "${offline_args[@]}" -p "$crate" "${profile_configs[@]}"
    else
        cargo package --locked "${offline_args[@]}" -p "$crate" "${workspace_patches[@]}"
    fi
done
