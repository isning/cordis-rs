#!/usr/bin/env bash
set -euo pipefail
script=$(realpath "${BASH_SOURCE[0]}")
[[ $# -eq 1 ]] || { echo "usage: $0 <pinned-deepseek-harness-checkout>" >&2; exit 2; }
upstream=$(realpath "$1")
cd "$(dirname "$script")/../../.."
[[ -f crates/cordis-js-exact-prototype/tests/node_t059.rs ]] || { echo "T059_FAILURE stage=focused-input missing=tests/node_t059.rs" >&2; exit 1; }
repo_root=$(cd "$(dirname "$script")/../../.." && pwd)
evidence="$repo_root/crates/cordis-js-exact-prototype/fixtures/dsh/t059-verification.json"
receipt="$repo_root/target/t059-receipt.json"
mkdir -p "$repo_root/target"
printf '%s\n' 'receipt was not produced by the T059 lifecycle test' > "$receipt"
verify_source() {
python3 - "$upstream" "$evidence" <<'PY'
import hashlib,json,pathlib,subprocess,sys
root=pathlib.Path(sys.argv[1]); evidence=json.load(open(sys.argv[2]))
assert subprocess.check_output(['git','-C',str(root),'rev-parse','HEAD'],text=True).strip()==evidence['dsh_commit']
assert not subprocess.check_output(['git','-C',str(root),'status','--porcelain'],text=True).strip()
for name,expected in evidence['source_files_sha256'].items():
    assert hashlib.sha256((root/name).read_bytes()).hexdigest()==expected,name
PY
}
verify_build() {
python3 - "$upstream" "$evidence" <<'PY'
import hashlib,json,pathlib,sys
root=pathlib.Path(sys.argv[1]); evidence=json.load(open(sys.argv[2]))
for name,expected in evidence['build_files_sha256'].items():
    assert hashlib.sha256((root/name).read_bytes()).hexdigest()==expected,name
PY
}
verify_source
(cd "$upstream" && corepack pnpm@11.28.5 run build:lib:host)
verify_source
verify_build
cargo test -j 1 -p cordis-js-exact-prototype --features test-support --test node_t059
CORDIS_T059_DSH_ROOT="$upstream" CORDIS_T059_RECEIPT="$receipt" \
  cargo test -j 1 -p cordis-js-exact-prototype --features test-support --lib \
    v8_host::actor::t059_tests::pinned_unmodified_dsh_commands_host_plugin_runs -- \
    --include-ignored --exact
[[ -f "$receipt" ]] || { echo "DSH lifecycle test did not write its receipt" >&2; exit 1; }
cmp "$receipt" "$repo_root/crates/cordis-js-exact-prototype/fixtures/dsh/t059-receipt.json"
