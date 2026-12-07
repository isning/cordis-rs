#!/usr/bin/env bash
set -euo pipefail

if [[ $# -ne 1 ]]; then
  echo "usage: $0 <pinned-deepseek-harness-checkout>" >&2
  exit 2
fi

upstream=$(realpath "$1")
expected_commit=fcc0ad462172522aaf5c93a7b2e01f6b9f0b0159
fixture_root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)/fixtures/dsh
actual_commit=$(git -C "$upstream" rev-parse HEAD)
[[ "$actual_commit" == "$expected_commit" ]] || {
  echo "unexpected DSH commit: $actual_commit" >&2
  exit 1
}

cmp "$fixture_root/skill-badge-source.ts" \
  "$upstream/packages/experimental/skill-badge/src/index.ts"
cmp "$fixture_root/skill-badge-package.json" \
  "$upstream/packages/experimental/skill-badge/package.json"

package_manager=$(node -p 'require(process.argv[1]).packageManager' "$upstream/package.json")
[[ "$package_manager" == "pnpm@11.28.5" ]] || {
  echo "unexpected DSH package manager: $package_manager" >&2
  exit 1
}
node_version=$(node -p "process.versions.node")
node_major=${node_version%%.*}
node_minor=${node_version#*.}
node_minor=${node_minor%%.*}
if (( node_major != 24 || node_minor < 9 )); then
  echo "DSH requires Node >=24.9.0 <25, received $node_version" >&2
  exit 1
fi
(cd "$upstream" && corepack pnpm install --frozen-lockfile)
if [[ ! -f "$upstream/packages/experimental/skill-badge/lib/index.js" ]]; then
  (cd "$upstream" && corepack pnpm run build:lib:host)
fi
cmp "$fixture_root/skill-badge-index.js" \
  "$upstream/packages/experimental/skill-badge/lib/index.js"

echo "T055 DSH source, manifest and built entry match $expected_commit"
