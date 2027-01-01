#!/usr/bin/env bash
set -euo pipefail
script=$(realpath "${BASH_SOURCE[0]}")
umask 077

[[ $# -eq 1 ]] || { echo "usage: $0 <pinned-deepseek-harness-checkout>" >&2; exit 2; }
upstream=$(realpath "$1")
cd "$(dirname "$script")/../../.."
expected=fcc0ad462172522aaf5c93a7b2e01f6b9f0b0159
source_tree=6cccb3ee8c1501c9d623258a660f7413761dd0f0
authority_root=$(realpath "${CORDIS_T082_AUTHORITY_ROOT:-$upstream}")
authority=${CORDIS_DSH_INVENTORY_AUTHORITY-historical}
check_pinned_checkout() {
  local checkout=$1 identity changes
  identity=$(git -C "$checkout" rev-parse HEAD HEAD^{tree}) || return 1
  [[ $identity == "$expected"$'\n'"$source_tree" ]] || return 1
  changes=$(git -C "$checkout" status --porcelain) || return 1
  [[ -z $changes ]]
}
for checkout in "$upstream" "$authority_root"; do
  check_pinned_checkout "$checkout" || {
    echo "T082 requires clean checkouts of the same pinned DSH tree" >&2
    exit 1
  }
done
case "$authority" in
  historical|fixed-path-v1) ;;
  *) echo "unknown DSH inventory authority: $authority" >&2; exit 2 ;;
esac
if [[ $authority_root == "$upstream" ]]; then
  echo 'T082 requires a separate CORDIS_T082_AUTHORITY_ROOT with the selected build artifacts' >&2
  exit 2
fi
repo=$(git rev-parse --show-toplevel)
scratch=$repo/.scratch
# A selected range is a diagnostic replay. Full stage evidence always runs all children.
range=${CORDIS_T082_CHILD_RANGE:-55-81}
if [[ ! $range =~ ^(5[5-9]|[67][0-9]|8[01])-(5[5-9]|[67][0-9]|8[01])$ ]] ||
    (( BASH_REMATCH[1] > BASH_REMATCH[2] )); then
  echo 'CORDIS_T082_CHILD_RANGE must be an ascending range within 55-81' >&2
  exit 2
fi
first=${BASH_REMATCH[1]} last=${BASH_REMATCH[2]}
scripts=$repo/crates/cordis-js-exact-prototype/scripts
for number in $(seq 55 81); do
  ticket=$(printf 'T%03d' "$number")
  [[ -x $scripts/verify-${ticket,,}.sh ]] || {
    printf 'T082_FAILURE stage=verifier-inventory ticket=%s exit_status=1\n' "$ticket" >&2
    exit 1
  }
done
evidence_dir=
if [[ -n ${CORDIS_T082_EVIDENCE_DIR:-} ]]; then
  mkdir -p "$CORDIS_T082_EVIDENCE_DIR"
  evidence_dir=$(realpath "$CORDIS_T082_EVIDENCE_DIR")
fi
mkdir -p "$scratch"

wait_group_empty() {
  local group=$1
  for _ in $(seq 1 100); do
    kill -0 -- "-$group" 2>/dev/null || return 0
    sleep 0.05
  done
  return 1
}

terminate_group() {
  local group=$1
  kill -0 -- "-$group" 2>/dev/null || return 0
  kill -TERM -- "-$group" 2>/dev/null || return 1
  wait_group_empty "$group" && return 0
  kill -KILL -- "-$group" 2>/dev/null || return 1
  wait_group_empty "$group"
}

cleanup_tree() {
  local root=$1 failed=0
  [[ -d $root ]] || return 0
  if ! find "$root" -type f -exec unlink {} \;; then failed=1; fi
  if ! find "$root" -depth -mindepth 1 -type d -exec rmdir {} \;; then failed=1; fi
  if ! rmdir "$root"; then failed=1; fi
  return "$failed"
}

if [[ ${CORDIS_T082_NIX_SHELL:-0} != 1 ]]; then
  umask 077
  outer_state=$(mktemp -p "$scratch" t082-supervisor.XXXXXXXX)
  outer_nix_pid=
  outer_cleanup() {
    status=$?
    trap - EXIT INT TERM HUP
    cleanup_failed=0
    state_root=
    state_group=
    IFS=$'\t' read -r state_root state_group <"$outer_state" || true
    if [[ -n $state_group ]] && ! terminate_group "$state_group"; then cleanup_failed=1; fi
    if [[ -n $outer_nix_pid ]] && ! terminate_group "$outer_nix_pid"; then cleanup_failed=1; fi
    if [[ -n $state_root ]]; then
      if [[ $(dirname "$state_root") != "$scratch" || $(basename "$state_root") != t082-run.* ]]; then
        echo "invalid T082 supervised run root" >&2
        cleanup_failed=1
      elif ! cleanup_tree "$state_root"; then
        cleanup_failed=1
      fi
    fi
    if ! unlink "$outer_state"; then cleanup_failed=1; fi
    if [[ $status -eq 0 && $cleanup_failed -ne 0 ]]; then status=1; fi
    exit "$status"
  }
  trap outer_cleanup EXIT
  trap 'exit 130' INT
  trap 'exit 143' TERM
  trap 'exit 129' HUP
  rust_overlay=github:oxalica/rust-overlay/67f1944c7c99d8dbb57fa3d83043bc0a92cbcc56
  nixpkgs=github:NixOS/nixpkgs/5d2b81a7a3be3e2f832879028e4d60abbf58e9a0
  libclang_root=$(nix eval --raw "$nixpkgs#libclang.lib")
  compiler_runtime=$(nix eval --raw "$nixpkgs#stdenv.cc.cc.lib")
  setsid env CORDIS_T082_SUPERVISOR_STATE="$outer_state" nix shell \
    "$rust_overlay#rust_1_98_1" "$nixpkgs#clang" "$nixpkgs#libclang" \
    "$nixpkgs#chromium" "$nixpkgs#nodejs_24" -c env CORDIS_T082_NIX_SHELL=1 \
    CORDIS_T082_SUPERVISOR_STATE="$outer_state" \
    LIBCLANG_PATH="$libclang_root/lib" \
    LD_LIBRARY_PATH="$compiler_runtime/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}" \
    bash "$script" "$upstream" &
  outer_nix_pid=$!
  set +e
  wait "$outer_nix_pid"
  status=$?
  set -e
  if ! wait_group_empty "$outer_nix_pid"; then exit 1; fi
  outer_nix_pid=
  exit "$status"
fi

[[ $(rustc --version) == 'rustc 1.98.1 '* ]] || { echo "T082 requires Rust 1.98.1" >&2; exit 1; }
[[ $(cargo --version) == 'cargo 1.98.1 '* ]] || { echo "T082 requires Cargo 1.98.1" >&2; exit 1; }
[[ $(node --version) == v24.* ]] || { echo "T082 requires Node 24" >&2; exit 1; }
run_root=$(mktemp -d -p "$scratch" t082-run.XXXXXXXX)
chmod 700 "$run_root"
if [[ -n $evidence_dir ]]; then
  evidence_dir=$(mktemp -d -p "$evidence_dir" t082-evidence.XXXXXXXX)
  printf 'T082 evidence directory %s\n' "$evidence_dir"
fi
composition=$run_root/composition.json
children=$run_root/children.tsv
receipt=$run_root/receipt.json
bootstrap_log=$run_root/bootstrap.log
: >"$children"; : >"$composition"; : >"$receipt"; : >"$bootstrap_log"
chmod 600 "$children" "$composition" "$receipt" "$bootstrap_log"
child_pid=
lock_fd=
record_supervisor_state() {
  if [[ -n ${CORDIS_T082_SUPERVISOR_STATE:-} ]]; then
    printf '%s\t%s\n' "$run_root" "$child_pid" >"$CORDIS_T082_SUPERVISOR_STATE"
  fi
}
record_supervisor_state

cleanup() {
  status=$?
  trap - EXIT INT TERM HUP
  cleanup_failed=0
  if [[ -n $child_pid ]] && ! terminate_group "$child_pid"; then cleanup_failed=1; fi
  if ! cleanup_tree "$run_root"; then cleanup_failed=1; fi
  if [[ $status -eq 0 && $cleanup_failed -ne 0 ]]; then status=1; fi
  exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
trap 'exit 129' HUP

exec {lock_fd}>"$scratch/t082-stage.lock"
flock "$lock_fd"

failure_report() {
  local stage=$1 ticket=$2 status=$3
  local upstream_state=changed
  if check_pinned_checkout "$upstream"; then upstream_state=clean; fi
  printf 'T082_FAILURE stage=%s ticket=%s exit_status=%s cleanup=armed upstream=%s\n' "$stage" "$ticket" "$status" "$upstream_state" >&2
}

set +e
node_executable=$(pnpm --store-dir "$scratch/pnpm-store" --config.auto-install-peers=false \
  dlx --package=node-linux-x64@24.21.0 node -p 'process.execPath' 2>"$bootstrap_log" | awk '/^\// { print; exit }')
status=$?
set -e
if [[ $status -ne 0 || ! -x $node_executable || $("$node_executable" --version 2>>"$bootstrap_log") != v24.21.0 ]]; then
  [[ $status -ne 0 ]] || status=1
  if [[ -n $evidence_dir ]]; then install -m 600 "$bootstrap_log" "$evidence_dir/bootstrap.log"; fi
  failure_report node-resolution T082 "$status"
  exit "$status"
fi

run_private() {
  local ticket=$1 verifier=$2 log=$3
  local -a receipt_env=()
  if [[ $ticket =~ ^T0(60|7[4-9]|8[01])$ ]]; then
    receipt_env+=("CORDIS_${ticket}_OUTPUT_RECEIPT=$run_root/$ticket.json")
  fi
  local -a restart_env=()
  if [[ $ticket == T073 ]]; then
    restart_env+=("CORDIS_T073_OUTPUT_RECEIPT_DIR=$run_root")
  fi
  local -a inventory_env=()
  local child_root=$upstream
  if [[ $ticket == T062 || $ticket == T065 ]]; then
    child_root=$authority_root
    inventory_env+=("CORDIS_DSH_VERIFIED_OUTPUT=$run_root/$ticket")
  fi
  setsid env "${inventory_env[@]}" "${receipt_env[@]}" "${restart_env[@]}" bash "$verifier" "$child_root" >"$log" 2>&1 &
  child_pid=$!
  record_supervisor_state
  set +e
  wait "$child_pid"
  status=$?
  set -e
  if [[ -n $evidence_dir ]]; then
    install -m 600 "$log" "$evidence_dir/$ticket.log"
  fi
  if [[ $status -ne 0 ]]; then
    local child_stage
    child_stage=$(sed -nE "s/^${ticket}_FAILURE stage=([a-z0-9-]+)( .*)?$/\1/p" "$log")
    if [[ $child_stage =~ ^[a-z0-9-]+$ ]]; then
      printf 'T082_CHILD_FAILURE ticket=%s phase=%s\n' "$ticket" "$child_stage" >&2
    fi
    failure_report child-verifier "$ticket" "$status"
    exit "$status"
  fi
  if ! wait_group_empty "$child_pid"; then
    failure_report child-process-group "$ticket" 1
    exit 1
  fi
  child_pid=
  record_supervisor_state
  if (( ${#receipt_env[@]} > 0 )); then
    [[ -s $run_root/$ticket.json ]] || { failure_report standalone-receipt "$ticket" 1; exit 1; }
    if [[ -n $evidence_dir ]]; then install -m 600 "$run_root/$ticket.json" "$evidence_dir/$ticket.json"; fi
  fi
  if [[ $ticket == T073 ]]; then
    [[ -s $run_root/T073-write.json ]] || { failure_report standalone-receipt "$ticket" 1; exit 1; }
    if [[ -n $evidence_dir ]]; then install -m 600 "$run_root/T073-write.json" "$evidence_dir/"; fi
  fi
  printf '%s\t%s\t%s\t0\tpassed\n' "$ticket" "$(basename "$verifier")" "$(sha256sum "$verifier" | awk '{print $1}')" >>"$children"
}

stage_validator=$scripts/test-t082-stage-receipt.mjs
if [[ $range == 55-81 ]]; then
  node "$stage_validator" capture-tree >"$run_root/cordis-tree" || {
    failure_report cordis-integrity T082 1
    exit 1
  }
  source "$scripts/t074-t077-addon-authority.sh"
  addon_authority=${CORDIS_T074_T077_ADDON_AUTHORITY-historical}
  addon=$upstream/native/system/packages/linux-x64/bin/glibc/system.node
  addon_digest=$(sha256sum "$addon")
  addon_digest=${addon_digest%% *}
  [[ $addon_digest == "$expected_addon_sha256" ]] || { failure_report addon-integrity T082 1; exit 1; }
  printf '{"authority":"%s","sha256":"%s"}\n' "$addon_authority" "$addon_digest" >"$run_root/addon.json"
fi

for number in $(seq "$first" "$last"); do
  ticket=$(printf 'T%03d' "$number")
  run_private "$ticket" "$scripts/verify-${ticket,,}.sh" "$run_root/$ticket.log"
done
if [[ $range != 55-81 ]]; then
  printf 'T082 diagnostic child range %s passed\n' "$range"
  exit 0
fi

node "$repo/scripts/cordis-rs/dsh-inventory/artifacts.mjs" "$authority_root" \
  "$run_root/T065.inventory.json" >"$run_root/composition.artifacts.json"
for ticket in T062 T065; do
  if ! cmp "$run_root/$ticket.artifacts.json" "$run_root/composition.artifacts.json"; then
    failure_report composition-artifacts "$ticket" 1
    exit 1
  fi
done
artifact_sha=$(sha256sum "$run_root/composition.artifacts.json" | awk '{print $1}')
if [[ $authority == fixed-path-v1 && $artifact_sha != 143da9a97185548e7a37ee760599b42191892d26048b5e54b14806c009d8cfc0 ]]; then
  failure_report composition-artifacts T082 1
  exit 1
fi

chromium=$(command -v chromium) || { failure_report chromium-resolution T082 1; exit 1; }
setsid env CORDIS_T067_DSH_ROOT="$authority_root" \
  CORDIS_T082_ARTIFACT_SHA256="$artifact_sha" \
  CORDIS_T082_VERIFIED_INVENTORY="$run_root/T065.inventory.json" \
  CORDIS_T082_VERIFIED_REPORT="$run_root/T065.report.md" CORDIS_T067_CHROMIUM="$chromium" \
  CORDIS_T067_NODE="$node_executable" CORDIS_JS_NODE_EXECUTABLE="$node_executable" \
  CORDIS_T082_STAGE=1 CORDIS_T082_COMPOSITION_RECEIPT="$composition" \
  cargo run --locked -j 1 -p cordis-js-exact-prototype --features dsh-host --bin cordis-rs-dsh-host \
    >"$run_root/composition.log" 2>&1 &
child_pid=$!
record_supervisor_state
set +e
wait "$child_pid"
status=$?
set -e
if [[ -n $evidence_dir ]]; then
  install -m 600 "$run_root/composition.log" "$evidence_dir/composition.log"
fi
if [[ $status -ne 0 || ! -s $composition ]]; then
  [[ $status -ne 0 ]] || status=1
  failure_report composition T082 "$status"
  exit "$status"
fi
if ! wait_group_empty "$child_pid"; then
  failure_report composition-process-group T082 1
  exit 1
fi
child_pid=
record_supervisor_state

if ! node "$repo/scripts/cordis-rs/dsh-inventory/verify.mjs" \
  --upstream "$authority_root" --authority "$authority" --work "$run_root/post-composition" \
  --expected-inventory "$repo/docs/research/cordis-rs/dsh-web-inventory.json" \
  --expected-report "$repo/docs/research/cordis-rs/dsh-web-inventory-report.md" \
  >"$run_root/artifact-verification.log" 2>&1; then
  if [[ -n $evidence_dir ]]; then install -m 600 "$run_root/artifact-verification.log" "$evidence_dir/"; fi
  failure_report composition-artifacts T082 1
  exit 1
fi
if [[ -n $evidence_dir ]]; then install -m 600 "$run_root/artifact-verification.log" "$evidence_dir/"; fi

node "$repo/scripts/cordis-rs/dsh-inventory/artifacts.mjs" "$authority_root" \
  "$run_root/post-composition/first/inventory.json" >"$run_root/post-composition.artifacts.json"
if ! cmp "$run_root/composition.artifacts.json" "$run_root/post-composition.artifacts.json"; then
  failure_report composition-artifacts T082 1
  exit 1
fi

if [[ -n $evidence_dir ]]; then
  for file in children.tsv cordis-tree addon.json T0{62,65}.{inventory.json,report.md,authority,artifacts.json} composition.json {,post-}composition.artifacts.json; do
    install -m 600 "$run_root/$file" "$evidence_dir/$file"
  done
fi
addon_after=$(sha256sum "$addon")
[[ ${addon_after%% *} == "$addon_digest" ]] || { failure_report addon-integrity T082 1; exit 1; }
set +e
"$node_executable" "$stage_validator" \
  build "$receipt" "$run_root" "$expected" >"$run_root/build.log" 2>&1
status=$?
if [[ $status -eq 0 ]]; then
  "$node_executable" "$stage_validator" \
    verify "$receipt" "$run_root" >"$run_root/verify.log" 2>&1
  status=$?
fi
set -e
if [[ $status -ne 0 ]]; then
  if [[ -n $evidence_dir ]]; then
    install -m 600 "$run_root/build.log" "$evidence_dir/build.log"
    if [[ -f $run_root/verify.log ]]; then
      install -m 600 "$run_root/verify.log" "$evidence_dir/verify.log"
    fi
  fi
  failure_report receipt-verification T082 "$status"
  exit "$status"
fi
for checkout in "$upstream" "$authority_root"; do
  check_pinned_checkout "$checkout" || { failure_report upstream-integrity T082 1; exit 1; }
done
if [[ -n $evidence_dir ]]; then
  for file in receipt.json build.log verify.log; do
    install -m 600 "$run_root/$file" "$evidence_dir/$file"
  done
fi

if [[ -n ${CORDIS_T082_RECEIPT:-} ]]; then
  # Keep the evidence needed to verify a receipt exported on its own.
  if [[ -z $evidence_dir ]]; then
    evidence_dir=$(mktemp -d "${CORDIS_T082_RECEIPT}.evidence.XXXXXXXX")
    for file in "$run_root"/T*.{log,json,md,authority} "$run_root"/{children.tsv,cordis-tree,addon.json,composition.json,{,post-}composition.artifacts.json,composition.log,artifact-verification.log}; do
      if [[ -f $file ]]; then install -m 600 "$file" "$evidence_dir/"; fi
    done
    printf 'T082 evidence directory %s\n' "$evidence_dir"
  fi
  install -m 600 "$receipt" "$CORDIS_T082_RECEIPT"
fi
echo "T082 proved T055-T081, all 200 unchanged DSH rows, normal generation replacement, and terminal-zero stage cleanup"
