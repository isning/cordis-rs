#!/usr/bin/env bash
set -euo pipefail
script=$(realpath "${BASH_SOURCE[0]}")
[[ $# -eq 1 ]] || { echo "usage: $0 <pinned-deepseek-harness-checkout>" >&2; exit 2; }
upstream=$(realpath "$1")
cd "$(dirname "$script")/../../.."
repo_root=$(cd "$(dirname "$script")/../../.." && pwd)
evidence="$repo_root/crates/cordis-js-exact-prototype/fixtures/dsh/t060-verification.json"
verify_group() {
  python3 -E - "$upstream" "$evidence" "$1" <<'PY'
import hashlib,json,pathlib,subprocess,sys
root=pathlib.Path(sys.argv[1]); evidence=json.load(open(sys.argv[2])); group=sys.argv[3]
assert subprocess.check_output(['git','-C',str(root),'rev-parse','HEAD'],text=True).strip()==evidence['dsh_commit']
assert not subprocess.check_output(['git','-C',str(root),'status','--porcelain'],text=True).strip()
for name,expected in evidence[group].items():
    assert hashlib.sha256((root/name).read_bytes()).hexdigest()==expected,name
PY
}
verify_group source_files_sha256
(cd "$upstream" && corepack pnpm@11.28.5 run build:lib:host && corepack pnpm@11.28.5 run build:lib:client)
verify_group source_files_sha256
verify_group build_files_sha256
cargo test -p cordis-core --features internal-api,experimental-foreign --test event_dispatch --test event_occurrences --test event_roles
CORDIS_T061_DSH_ROOT="$upstream" \
  cargo test -j 1 -p cordis-js-exact-prototype --test websocket_t061 -- \
    --include-ignored --exact unchanged_connection_and_event_path_establishes_delivers_and_closes
