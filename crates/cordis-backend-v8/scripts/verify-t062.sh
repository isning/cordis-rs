#!/usr/bin/env bash
set -euo pipefail
script=$(realpath "${BASH_SOURCE[0]}")
[[ $# -eq 1 ]] || { echo "usage: $0 <pinned-deepseek-harness-checkout>" >&2; exit 2; }
upstream=$(realpath "$1")
cd "$(dirname "$script")/../../.."
repo_root=$(cd "$(dirname "$script")/../../.." && pwd)
expected=fcc0ad462172522aaf5c93a7b2e01f6b9f0b0159
[[ $(git -C "$upstream" rev-parse HEAD) == "$expected" ]] || { echo "unexpected DSH commit" >&2; exit 1; }
[[ -z $(git -C "$upstream" status --porcelain) ]] || { echo "pinned DSH checkout is dirty" >&2; exit 1; }
mkdir -p "$repo_root/target"
run_root=$(mktemp -d -p "$repo_root/target" verify-t062.XXXXXXXX)
cleanup() {
  find "$run_root" -type f -exec unlink {} \; 2>/dev/null || true
  find "$run_root" -depth -type d -exec rmdir {} \; 2>/dev/null || true
}
trap cleanup EXIT
nix shell github:NixOS/nixpkgs/5d2b81a7a3be3e2f832879028e4d60abbf58e9a0#nodejs_24 -c node \
  "$repo_root/scripts/cordis-rs/dsh-inventory/verify.mjs" \
  --upstream "$upstream" \
  --authority "${CORDIS_DSH_INVENTORY_AUTHORITY-historical}" \
  --work "$run_root/inventory" \
  --expected-inventory "$repo_root/docs/research/cordis-rs/dsh-web-inventory.json" \
  --expected-report "$repo_root/docs/research/cordis-rs/dsh-web-inventory-report.md" || {
  status=$?
  printf 'T062_FAILURE stage=inventory-comparison exit_status=%s\n' "$status" >&2
  exit "$status"
}
CORDIS_T062_VERIFIED_INVENTORY="$run_root/inventory/first/inventory.json" \
CORDIS_T062_DSH_ROOT="$upstream" cargo test -p cordis-js-exact-prototype --features dsh-host --lib -- \
  --include-ignored --exact \
  dsh_web::tests::complete_fixed_standard_composition_prepares_without_omission
[[ -z $(git -C "$upstream" status --porcelain) ]] || { echo "T062 verification dirtied pinned DSH checkout" >&2; exit 1; }
if [[ -n ${CORDIS_DSH_VERIFIED_OUTPUT:-} ]]; then
  install -m 600 "$run_root/inventory/first/inventory.json" "$CORDIS_DSH_VERIFIED_OUTPUT.inventory.json"
  install -m 600 "$run_root/inventory/first/report.md" "$CORDIS_DSH_VERIFIED_OUTPUT.report.md"
  node "$repo_root/scripts/cordis-rs/dsh-inventory/artifacts.mjs" "$upstream" \
    "$CORDIS_DSH_VERIFIED_OUTPUT.inventory.json" >"$CORDIS_DSH_VERIFIED_OUTPUT.artifacts.json"
  printf '%s\n' "${CORDIS_DSH_INVENTORY_AUTHORITY-historical}" >"$CORDIS_DSH_VERIFIED_OUTPUT.authority"
fi
echo "T062 complete 200-row Web composition, unchanged pin, 200 resolved PreparedPlugins, controlled failure retention, and terminal-zero actor ledger match"
