#!/usr/bin/env bash
set -euo pipefail
script=$(realpath "${BASH_SOURCE[0]}")
[[ $# -eq 1 ]] || { echo "usage: $0 <pinned-deepseek-harness-checkout>" >&2; exit 2; }
upstream=$(realpath "$1")
cd "$(dirname "$script")/../../.."
repo_root=$(cd "$(dirname "$script")/../../.." && pwd)
evidence="$repo_root/crates/cordis-js-exact-prototype/fixtures/dsh/t060-verification.json"
mkdir -p "$repo_root/target"
receipt=$(mktemp -p "$repo_root/target" t060-receipt.XXXXXXXX)
trap 'unlink "$receipt"' EXIT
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
(cd "$upstream" && corepack pnpm@11.28.5 run build:lib:host)
verify_group source_files_sha256
verify_group build_files_sha256
CORDIS_T060_DSH_ROOT="$upstream" CORDIS_T060_RECEIPT="$receipt" \
  cargo test -j 1 -p cordis-js-exact-prototype --features test-support --test http_t060 -- \
    --include-ignored --exact unchanged_webserver_listens_and_follows_fiber_lifecycle
python3 -E - "$receipt" <<'PY'
import json,sys
r=json.load(open(sys.argv[1]))
assert r['result']=='pass' and r['profile']=='WebT059'
assert r['host']=='127.0.0.1' and r['port']==0
assert r['normal_lifecycle']=={
    'actor_shutdown_closed_listener':True,
    'default_get':404,
    'default_head':404,
    'disposed':True,
    'restarted':True,
    'service':'webServer',
    'service_retired_by_shutdown':True,
    'service_removed_after_dispose':True,
    'service_replaced':True,
    'shutdown_terminal':'Closed',
    'terminal':'Closed',
}
assert r['failure']['stage']=='update-apply'
assert r['failure']['fiber_state']=='Failed' and r['failure']['terminal']=='Closed'
assert 'EADDRINUSE' in r['failure']['message'] and 'address already in use' in r['failure']['message']
assert r['hard_interrupt']=={'listener_closed':True,'live_instances':0,'live_isolate_handles':0,'service_uncommitted':True,'terminal':'Interrupted','unjoined_actor_threads':0}
PY

if [[ -n ${CORDIS_T060_OUTPUT_RECEIPT:-} ]]; then
  install -m 600 "$receipt" "$CORDIS_T060_OUTPUT_RECEIPT"
fi
