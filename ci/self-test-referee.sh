#!/usr/bin/env bash
# self-test-referee: adversarial negative & positive self-test suite for all 6
# Wave 0 (`T00`) referee gates inside an isolated temporary git worktree.
#
# Verifies that every referee lock (`guard-protected-paths`, `policy-scan`,
# `coverage-gate`, `verus-gate`, `mutants-gate`, `miri-gate`, `asan-ffi-gate`)
# deterministically exits non-zero when a violation is injected and exits 0 on
# compliant states, without touching the main working tree.
#
# Usage: ci/self-test-referee.sh
set -euo pipefail

cd "$(dirname "$0")/.."
repo_root="$PWD"

tmp_root="$(mktemp -d "${TMPDIR:-/tmp}/cordis-referee-selftest.XXXXXX")"
wt_dir="$tmp_root/wt"

cleanup() {
  git -C "$repo_root" worktree remove --force "$wt_dir" >/dev/null 2>&1 || true
  rm -rf "$tmp_root"
}
trap cleanup EXIT

# Create an isolated detached git worktree and overlay current referee files so
# self-tests work both before and after committing T00.
git worktree add --detach "$wt_dir" HEAD >/dev/null 2>&1

sync_referee_overlay() {
  cp -f "$repo_root/Cargo.toml" "$wt_dir/Cargo.toml"
  cp -f "$repo_root/AGENTS.md" "$wt_dir/AGENTS.md"
  mkdir -p "$wt_dir/docs/agents" "$wt_dir/tests/support" "$wt_dir/ci" "$wt_dir/.github/workflows"
  cp -f "$repo_root/docs/agents/testing-policy.md" "$wt_dir/docs/agents/testing-policy.md"
  cp -f "$repo_root/tests/support/harness.rs" "$wt_dir/tests/support/harness.rs"
  cp -rf "$repo_root/ci/." "$wt_dir/ci/"
  cp -rf "$repo_root/.github/workflows/." "$wt_dir/.github/workflows/"
}

sync_referee_overlay
git -C "$wt_dir" add -A
git -C "$wt_dir" -c user.name="Cordis Referee Self-Test" -c user.email="referee@cordis.local" \
  commit -q -m "chore(t00): referee baseline snapshot for isolated self-test" --allow-empty
base_sha="$(git -C "$wt_dir" rev-parse HEAD)"

reset_wt() {
  git -C "$wt_dir" reset --hard "$base_sha" >/dev/null
  git -C "$wt_dir" clean -fd >/dev/null
}

pass_count=0

expect_fail() {
  local label="$1"
  shift
  if (cd "$wt_dir" && "$@") >"$tmp_root/last.out" 2>&1; then
    printf 'self-test-referee: FAIL — expected non-zero exit for [%s], but got exit 0\n' "$label" >&2
    cat "$tmp_root/last.out" >&2
    exit 1
  fi
  pass_count=$((pass_count + 1))
  printf '  [PASS negative] %s\n' "$label"
}

expect_pass() {
  local label="$1"
  shift
  if ! (cd "$wt_dir" && "$@") >"$tmp_root/last.out" 2>&1; then
    printf 'self-test-referee: FAIL — expected exit 0 for [%s], output:\n' "$label" >&2
    cat "$tmp_root/last.out" >&2
    exit 1
  fi
  pass_count=$((pass_count + 1))
  printf '  [PASS positive] %s\n' "$label"
}

echo "=== 1/6: guard-protected-paths.sh ==="
reset_wt
echo "tamper" >>"$wt_dir/docs/agents/testing-policy.md"
expect_fail "T01 editing docs/agents/testing-policy.md" \
  ./ci/guard-protected-paths.sh --base "$base_sha" --ticket T01

reset_wt
echo "// tamper" >>"$wt_dir/tests/support/harness.rs"
expect_fail "T02 editing tests/support/harness.rs" \
  ./ci/guard-protected-paths.sh --base "$base_sha" --ticket T02

reset_wt
echo "# tamper" >>"$wt_dir/ci/policy-scan.sh"
expect_fail "T03 editing ci/policy-scan.sh" \
  ./ci/guard-protected-paths.sh --base "$base_sha" --ticket T03

reset_wt
sed -i 's/await_holding_lock = { level = "deny" }/await_holding_lock = { level = "allow" }/' "$wt_dir/Cargo.toml"
expect_fail "weakening [workspace.lints.clippy].await_holding_lock" \
  ./ci/guard-protected-paths.sh --base "$base_sha" --ticket T17

reset_wt
printf '\n#[mutants::skip]\nfn skipped_helper() {}\n' >>"$wt_dir/crates/cordis-timer/src/lib.rs"
expect_fail "adding #[mutants::skip] in production src" \
  ./ci/guard-protected-paths.sh --base "$base_sha" --ticket T01

reset_wt
printf '\n#[coverage(off)]\nfn unmeasured_helper() {}\n' >>"$wt_dir/crates/cordis-timer/src/lib.rs"
expect_fail "adding #[coverage(off)] in production src" \
  ./ci/guard-protected-paths.sh --base "$base_sha" --ticket T01

reset_wt
printf '\n#[allow(dead_code)]\n#[ignore]\nfn hidden_test() {}\n' >>"$wt_dir/crates/cordis-timer/tests/sleep_registration.rs"
expect_fail "adding #[allow(...)] / #[ignore] in crate test" \
  ./ci/guard-protected-paths.sh --base "$base_sha" --ticket T01

reset_wt
python3 - "$wt_dir/crates/cordis-timer/tests/sleep_registration.rs" <<'PY'
import re, sys
p = sys.argv[1]
txt = open(p, "r", encoding="utf-8").read()
stripped = "\n".join(ln for ln in txt.splitlines() if "assert" not in ln)
open(p, "w", encoding="utf-8").write(stripped + "\n")
PY
expect_fail "net assertion deletion in existing test file" \
  ./ci/guard-protected-paths.sh --base "$base_sha" --ticket T01

reset_wt
echo '# T01 cordis-timer seam check placeholder' >>"$wt_dir/ci/internal-api-contract.sh"
expect_pass "T01 narrow exemption on ci/internal-api-contract.sh" \
  ./ci/guard-protected-paths.sh --base "$base_sha" --ticket T01

reset_wt
sed -i 's/CORDIS_LANE1_FEATURES: "cordis-bundle\/http-fetch/CORDIS_LANE1_FEATURES: "cordis-permissions-contract\/fs,cordis-bundle\/http-fetch/' "$wt_dir/.github/workflows/ci.yml"
expect_pass "T05 narrow exemption adding cordis-permissions-contract/fs to ci.yml" \
  ./ci/guard-protected-paths.sh --base "$base_sha" --ticket T05

echo "=== 2/6: policy-scan.sh ==="
reset_wt
python3 - "$wt_dir/crates/cordis-timer/tests/oversized_domain_suite.rs" <<'PY'
import sys
open(sys.argv[1], "w", encoding="utf-8").write("// line\n" * 805)
PY
expect_fail "new >= 800-line test file rejected" \
  ./ci/policy-scan.sh --base "$base_sha" --skip-bench

reset_wt
printf '#[test]\nfn valid_name() { assert_eq!(1, 1); }\n' >"$wt_dir/crates/cordis-timer/tests/t199_ticket_named.rs"
expect_fail "new ticket-ID test filename rejected" \
  ./ci/policy-scan.sh --base "$base_sha" --skip-bench

reset_wt
printf '\n#[test]\nfn punchlist_regression_case() { assert_eq!(1, 1); }\n' >>"$wt_dir/crates/cordis-timer/tests/sleep_registration.rs"
expect_fail "new ticket-ID function name rejected" \
  ./ci/policy-scan.sh --base "$base_sha" --skip-bench

reset_wt
printf '\n#[tokio::test]\nasync fn raw_tokio_bypass() {}\n' >>"$wt_dir/crates/cordis-timer/tests/sleep_registration.rs"
expect_fail "new raw #[tokio::test] attribute rejected" \
  ./ci/policy-scan.sh --base "$base_sha" --skip-bench

echo "=== 3/6: coverage-gate.sh ==="
reset_wt
printf '\npub fn classify_tag(x: u8) -> u8 {\n    match x {\n        1 => 10,\n        _ => 20,\n    }\n}\n' >>"$wt_dir/crates/cordis-permissions-contract/src/lib.rs"
total_ln="$(wc -l <"$wt_dir/crates/cordis-permissions-contract/src/lib.rs")"
l1=$((total_ln - 5))
l2=$((total_ln - 4))
l3=$((total_ln - 3))
l4=$((total_ln - 2))
cat >"$tmp_root/low_diff.lcov" <<EOF
SF:crates/cordis-permissions-contract/src/lib.rs
DA:$l1,1
DA:$l2,1
DA:$l3,0
DA:$l4,0
end_of_record
EOF
expect_fail "diff line coverage < 90% (50%) rejected" \
  ./ci/coverage-gate.sh --base "$base_sha" --lcov "$tmp_root/low_diff.lcov"

reset_wt
printf '\npub fn swallow_unit(opt: Option<u8>) {\n    match opt {\n        Some(_) => {}\n        None => {}\n    }\n}\n' >>"$wt_dir/crates/cordis-permissions-contract/src/lib.rs"
total_ln="$(wc -l <"$wt_dir/crates/cordis-permissions-contract/src/lib.rs")"
u1=$((total_ln - 5))
u2=$((total_ln - 4))
u3=$((total_ln - 3))
u4=$((total_ln - 2))
cat >"$tmp_root/empty_unit_arm.lcov" <<EOF
SF:crates/cordis-permissions-contract/src/lib.rs
DA:$u1,10
DA:$u2,10
DA:$u3,10
DA:$u4,0
end_of_record
EOF
# Note: 3/4 = 75% OR add 10 hit lines so diff coverage >= 90% while the 0-hit `None => {}` arm still trips!
python3 - "$wt_dir/crates/cordis-permissions-contract/src/lib.rs" "$tmp_root/empty_unit_arm.lcov" <<'PY'
import sys
src_p, lcov_p = sys.argv[1], sys.argv[2]
with open(src_p, "a", encoding="utf-8") as f:
    f.write("pub fn ten_hit_helper(v: u32) -> u32 {\n")
    for i in range(1, 12):
        f.write(f"    let v = v.wrapping_add({i});\n")
    f.write("    v\n}\n")
lines = open(src_p, "r", encoding="utf-8").read().splitlines()
start = len(lines) - 13
records = open(lcov_p, "r", encoding="utf-8").read().replace("end_of_record\n", "")
for ln in range(start, len(lines) + 1):
    records += f"DA:{ln},5\n"
records += "end_of_record\n"
open(lcov_p, "w", encoding="utf-8").write(records)
PY
expect_fail "0-hit unit () match arm rejected even when diff line coverage >= 90%" \
  ./ci/coverage-gate.sh --base "$base_sha" --lcov "$tmp_root/empty_unit_arm.lcov"

reset_wt
cat >"$tmp_root/lane1.lcov" <<EOF
SF:crates/cordis-permissions-contract/src/lib.rs
DA:1,5
DA:2,5
DA:3,0
end_of_record
EOF
cat >"$tmp_root/lane3.lcov" <<EOF
SF:crates/cordis-permissions-contract/src/lib.rs
DA:1,0
DA:2,0
DA:3,4
end_of_record
EOF
sed -i 's|"crates/cordis-permissions-contract/src/lib.rs" = 0.0|"crates/cordis-permissions-contract/src/lib.rs" = 95.0|' "$wt_dir/ci/coverage-floors.toml"
expect_fail "single-lane LCOV below 95% floor rejected" \
  ./ci/coverage-gate.sh --base "$base_sha" --lcov "$tmp_root/lane1.lcov"
expect_pass "merged Lane 1 + Lane 3 LCOV (100% >= 95% floor) accepted" \
  ./ci/coverage-gate.sh --base "$base_sha" --lcov "$tmp_root/lane1.lcov" --lcov "$tmp_root/lane3.lcov"

echo "=== 4/6: verus-gate.sh ==="
reset_wt
printf '\n[build-dependencies]\nvstd = "0.1"\n' >>"$wt_dir/crates/cordis-permissions-contract/Cargo.toml"
expect_fail "production Cargo.toml depending on vstd rejected" \
  ./ci/verus-gate.sh

reset_wt
cat >"$tmp_root/fake-verus-ok" <<'EOF'
#!/usr/bin/env bash
exit 0
EOF
chmod +x "$tmp_root/fake-verus-ok"

cat >>"$wt_dir/crates/cordis-permissions-contract/src/lib.rs" <<'EOF'
#[cfg(verus)]
verus! {
pub fn check_cap_one_way(n: u32) -> (res: Result<u32, ()>)
    ensures
        res.is_ok() ==> n <= 65536,
{
    Err(())
}
}
#[cfg(test)]
mod verus_anchor_tests {
    struct AnchorCase { name: &'static str, input: u32 }
    const CAP_ANCHOR_CASES: &[AnchorCase] = &[
        AnchorCase { name: "c01", input: 0 },
        AnchorCase { name: "c02", input: 1 },
        AnchorCase { name: "c03", input: 2 },
        AnchorCase { name: "c04", input: 3 },
        AnchorCase { name: "c05", input: 4 },
        AnchorCase { name: "c06", input: 5 },
        AnchorCase { name: "c07", input: 6 },
        AnchorCase { name: "c08", input: 7 },
        AnchorCase { name: "c09", input: 8 },
        AnchorCase { name: "c10", input: 9 },
    ];
}
EOF
cat >"$wt_dir/ci/verus-verified-targets.toml" <<'EOF'
schema_version = 1
[[targets]]
ticket = "T05"
crate = "cordis-permissions-contract"
source_file = "crates/cordis-permissions-contract/src/lib.rs"
symbol = "check_cap_one_way"
spec_anchor_test_file = "crates/cordis-permissions-contract/src/lib.rs"
spec_anchor_table = "CAP_ANCHOR_CASES"
min_anchor_rows = 10
EOF
expect_fail 'one-way ==> Verus postcondition without biconditional <==> rejected' \
  env VERUS_BIN="$tmp_root/fake-verus-ok" ./ci/verus-gate.sh

sed -i 's/res.is_ok() ==> n <= 65536/res.is_ok() <==> n <= 65536/' "$wt_dir/crates/cordis-permissions-contract/src/lib.rs"
expect_pass 'biconditional <==> Verus postcondition + 10-row spec-anchor table accepted' \
  env VERUS_BIN="$tmp_root/fake-verus-ok" ./ci/verus-gate.sh

sed -i 's/pub fn check_cap_one_way/#[verifier::external_body]\npub fn check_cap_one_way/' "$wt_dir/crates/cordis-permissions-contract/src/lib.rs"
expect_fail "unverified #[verifier::external_body] on registered target rejected" \
  env VERUS_BIN="$tmp_root/fake-verus-ok" ./ci/verus-gate.sh

echo "=== 5/6: mutants-gate.sh ==="
reset_wt
printf '\npub fn mutated_non_verus_fn(a: u32) -> u32 { a + 1 }\n' >>"$wt_dir/crates/cordis-permissions-contract/src/lib.rs"
cat >"$tmp_root/fake-mutants-survivor" <<'EOF'
#!/usr/bin/env bash
echo "MISSED crates/cordis-permissions-contract/src/lib.rs: mutated_non_verus_fn -> 0" >&2
exit 2
EOF
chmod +x "$tmp_root/fake-mutants-survivor"
expect_fail "surviving diff mutant triggers non-zero failure" \
  env CARGO_MUTANTS_BIN="$tmp_root/fake-mutants-survivor" ./ci/mutants-gate.sh --base "$base_sha"

echo "=== 6/6: miri-gate.sh & asan-ffi-gate.sh ==="
reset_wt
expect_fail "miri-gate fails closed when nightly miri toolchain is unavailable" \
  env MIRI_TOOLCHAIN="nonexistent-miri-toolchain-0.0.0" ./ci/miri-gate.sh

sed -i 's/embedded-bun = \["experimental-foreign"\]/embedded-bun-core = []\nembedded-bun = ["experimental-foreign", "embedded-bun-core"]/' "$wt_dir/crates/cordis-executor/Cargo.toml"
plan_out="$(cd "$wt_dir" && ./ci/miri-gate.sh --print-plan)"
printf '%s\n' "$plan_out" | grep -Fq -- '--features embedded-bun-core -- miri_' || {
  echo "self-test-referee: FAIL — miri-gate did not auto-activate embedded-bun-core" >&2
  exit 1
}
pass_count=$((pass_count + 1))
echo "  [PASS positive] miri-gate auto-activates cordis-executor embedded-bun-core"

reset_wt
expect_fail "asan-ffi-gate refuses Wasmtime/V8 JIT target under global ASan" \
  ./ci/asan-ffi-gate.sh --extra-target wasm_component_executor --print-plan

expect_fail "asan-ffi-gate fails closed when C compiler reports sanitizer error" \
  env REAL_CC="$(command -v false)" ./ci/asan-ffi-gate.sh --c-header-only

expect_fail "asan-ffi-gate fails closed when explicit REAL_CC path does not exist" \
  env REAL_CC="/nonexistent/cordis-fake-cc" ./ci/asan-ffi-gate.sh --c-header-only

reset_wt
printf 'self-test-referee: ALL %d referee self-tests PASSED\n' "$pass_count"
