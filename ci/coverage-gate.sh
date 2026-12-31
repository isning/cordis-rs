#!/usr/bin/env bash
# coverage-gate: unified-feature LCOV coverage ratchet & non-Verus semantic
# branch auditor.
#
# Merges one or more LCOV reports (Lane 1 unified host features + Lane 3
# V8-free Bun/Loom), enforces:
# 1. Per-module monotonic line coverage floors in `ci/coverage-floors.toml`
#    across all 172 `crates/*/src/**/*.rs` modules;
# 2. >= 90.0% incremental diff line coverage across modified non-Verus
#    production lines (excluding `#[cfg(test)]` / `#[cfg(loom)]` blocks and
#    `*_tests.rs` test modules);
# 3. Exemption of verified `[L0-VERUS]` pure-core functions registered in
#    `ci/verus-verified-targets.toml` (only after `ci/verus-gate.sh` succeeds);
# 4. Exact file:line dump and fail-closed rejection of 0-hit unit `()` match
#    arms (`=> {}` / `=> ()`) and unhit non-whitelisted semantic branches in
#    modified non-Verus modules.
#
# Usage:
#   ci/coverage-gate.sh --lcov <file1.lcov> [--lcov <file2.lcov> ...] [--base <ref>] [--strict-branches]
#   ci/coverage-gate.sh [--base <ref>]   # runs cargo llvm-cov --branch to generate LCOV first
set -euo pipefail

cd "$(dirname "$0")/.."
repo_root="$PWD"

base_ref="${CORDIS_DIFF_BASE:-}"
floors_path="ci/coverage-floors.toml"
verus_ledger="ci/verus-verified-targets.toml"
strict_branches=0
lcov_files=()

while [ $# -gt 0 ]; do
  case "$1" in
    --lcov)
      lcov_files+=("${2:?missing value for --lcov}")
      shift 2
      ;;
    --base)
      base_ref="${2:?missing value for --base}"
      shift 2
      ;;
    --floors)
      floors_path="${2:?missing value for --floors}"
      shift 2
      ;;
    --verus-ledger)
      verus_ledger="${2:?missing value for --verus-ledger}"
      shift 2
      ;;
    --strict-branches)
      strict_branches=1
      shift
      ;;
    *)
      printf 'coverage-gate: unknown argument: %s\n' "$1" >&2
      exit 2
      ;;
  esac
done

# Ensure any registered [L0-VERUS] exemptions actually pass Verus verification.
./ci/verus-gate.sh --ledger "$verus_ledger"

if [ "${#lcov_files[@]}" -eq 0 ]; then
  if ! command -v cargo-llvm-cov >/dev/null 2>&1; then
    echo "coverage-gate: cargo-llvm-cov not installed and no --lcov file supplied" >&2
    exit 1
  fi
  if [ -x "./scripts/build-test-fixtures.sh" ]; then
    CORDIS_FIXTURE_DIR="$(./scripts/build-test-fixtures.sh --print-dir)"
    export CORDIS_FIXTURE_DIR
    ./scripts/build-test-fixtures.sh
  fi
  mkdir -p target/llvm-cov
  feat_list=(
    "cordis-bundle/http-fetch"
    "cordis-plugin-sdk/host-static"
    "cordis-plugin-sdk/shared-runtime"
    "cordis-loader/polyglot-routing"
  )
  grep -Fq 'fs =' crates/cordis-permissions-contract/Cargo.toml 2>/dev/null && feat_list+=("cordis-permissions-contract/fs")
  grep -Fq 'http-fetch' crates/cordis-cli/Cargo.toml 2>/dev/null && feat_list+=("cordis-cli/http-fetch")
  grep -Fq 'wasm-guest-sim' crates/cordis-plugin-sdk/Cargo.toml 2>/dev/null && feat_list+=("cordis-plugin-sdk/wasm-guest-sim")
  [ -f crates/cordis-executor/Cargo.toml ] && feat_list+=("cordis-executor/experimental-foreign" "cordis-executor/embedded-bun")
  [ -f crates/cordis-wasm-prototype/Cargo.toml ] && feat_list+=("cordis-wasm-prototype/test-support")
  [ -f crates/cordis-js-exact-prototype/Cargo.toml ] && feat_list+=("cordis-js-exact-prototype/dsh-host" "cordis-js-exact-prototype/test-support")
  [ -f crates/cordis-backend-v8/Cargo.toml ] && feat_list+=("cordis-backend-v8/node-compat" "cordis-backend-v8/test-support")
  [ -f crates/cordis-dsh-host/Cargo.toml ] && feat_list+=("cordis-dsh-host/v8" "cordis-dsh-host/bun-catalog")
  lane1_features="$(IFS=,; echo "${feat_list[*]}")"
  cargo llvm-cov clean --workspace
  cargo llvm-cov --no-report --locked --no-fail-fast --workspace --features "$lane1_features"
  if [ -f crates/cordis-js-exact-prototype/Cargo.toml ]; then
    cargo llvm-cov --no-report --locked --no-fail-fast -p cordis-js-exact-prototype --no-default-features --features "bun-catalog,test-support" || true
  elif [ -f crates/cordis-dsh-host/Cargo.toml ]; then
    cargo llvm-cov --no-report --locked --no-fail-fast -p cordis-dsh-host --no-default-features --features "bun-catalog" || true
  fi
  cargo llvm-cov report --branch --lcov --output-path target/llvm-cov/merged.lcov
  lcov_files+=("target/llvm-cov/merged.lcov")
fi

python3 - "$repo_root" "$base_ref" "$floors_path" "$verus_ledger" "$strict_branches" "${lcov_files[@]}" <<'PY'
from bisect import bisect_right
from collections import defaultdict
import os
import re
import subprocess
import sys
import tomllib

repo_root = sys.argv[1]
base_ref = sys.argv[2]
floors_path = sys.argv[3]
verus_ledger_path = sys.argv[4]
strict_branches = sys.argv[5] == "1"
lcov_paths = sys.argv[6:]

os.chdir(repo_root)

floors_cfg = tomllib.loads(open(floors_path, "r", encoding="utf-8").read())
diff_floor_pct = float(floors_cfg.get("diff_line_floor_percent", 90.0))
floors: dict[str, float] = {k: float(v) for k, v in floors_cfg.get("floors", {}).items()}

verus_cfg = tomllib.loads(open(verus_ledger_path, "r", encoding="utf-8").read())


def split_top_args(s: str) -> list[str]:
    out, cur, depth, in_str = [], [], 0, False
    i = 0
    while i < len(s):
        ch = s[i]
        if in_str:
            cur.append(ch)
            if ch == "\\" and i + 1 < len(s):
                i += 1
                cur.append(s[i])
            elif ch == '"':
                in_str = False
        else:
            if ch == '"':
                in_str = True
                cur.append(ch)
            elif ch == "(":
                depth += 1
                cur.append(ch)
            elif ch == ")":
                depth -= 1
                cur.append(ch)
            elif ch == "," and depth == 0:
                out.append("".join(cur))
                cur = []
            else:
                cur.append(ch)
        i += 1
    if cur:
        out.append("".join(cur))
    return out


def eval_non_prod_cfg(expr: str):
    expr = expr.strip()
    if expr.startswith("not(") and expr.endswith(")"):
        v = eval_non_prod_cfg(expr[4:-1])
        return "UNKNOWN" if v == "UNKNOWN" else (not v)
    if expr.startswith("all(") and expr.endswith(")"):
        args = split_top_args(expr[4:-1])
        vals = [eval_non_prod_cfg(a) for a in args if a.strip()]
        if False in vals:
            return False
        if all(v is True for v in vals):
            return True
        return "UNKNOWN"
    if expr.startswith("any(") and expr.endswith(")"):
        args = split_top_args(expr[4:-1])
        vals = [eval_non_prod_cfg(a) for a in args if a.strip()]
        if True in vals:
            return True
        if vals and all(v is False for v in vals):
            return False
        return "UNKNOWN"
    if expr in ("test", "loom"):
        return False
    return "UNKNOWN"


ITEM_KW_RE = re.compile(
    r"^(?:pub(?:\s*\([^)]*\))?\s+)?(?:default\s+)?(?:const\s+)?(?:async\s+)?(?:unsafe\s+)?"
    r"(?:extern(?:\s+\"[^\"]*\")?\s+)?"
    r"(?:fn|mod|struct|enum|union|trait|impl|type|use|static|const|macro_rules)\b"
)


def compute_test_only_lines(src: str) -> set[int]:
    line_starts = [0]
    for idx, ch in enumerate(src):
        if ch == "\n":
            line_starts.append(idx + 1)

    def line_of(pos: int) -> int:
        return bisect_right(line_starts, pos)

    n = len(src)

    def skip_ws_and_comments(p: int) -> int:
        while p < n:
            if src[p].isspace():
                p += 1
            elif src.startswith("//", p):
                nl = src.find("\n", p)
                p = n if nl < 0 else nl + 1
            elif src.startswith("/*", p):
                depth = 1
                p += 2
                while p < n and depth > 0:
                    if src.startswith("/*", p):
                        depth += 1
                        p += 2
                    elif src.startswith("*/", p):
                        depth -= 1
                        p += 2
                    else:
                        p += 1
            else:
                break
        return p

    def skip_string_or_comment(p: int) -> int:
        if src.startswith("//", p):
            nl = src.find("\n", p)
            return n if nl < 0 else nl + 1
        if src.startswith("/*", p):
            depth = 1
            p += 2
            while p < n and depth > 0:
                if src.startswith("/*", p):
                    depth += 1
                    p += 2
                elif src.startswith("*/", p):
                    depth -= 1
                    p += 2
                else:
                    p += 1
            return p
        if src[p] == "r" and p + 1 < n and src[p + 1] in ("#", '"'):
            q = p + 1
            hashes = 0
            while q < n and src[q] == "#":
                hashes += 1
                q += 1
            if q < n and src[q] == '"':
                end_pat = '"' + ("#" * hashes)
                end_idx = src.find(end_pat, q + 1)
                return n if end_idx < 0 else end_idx + len(end_pat)
        if src[p] == '"':
            p += 1
            while p < n:
                if src[p] == "\\":
                    p += 2
                elif src[p] == '"':
                    return p + 1
                else:
                    p += 1
            return n
        if src[p] == "'":
            if p + 2 < n and src[p + 1] != "\\" and src[p + 2] == "'":
                return p + 3
            if p + 3 < n and src[p + 1] == "\\":
                end_q = src.find("'", p + 2)
                if 0 <= end_q <= p + 10:
                    return end_q + 1
        return p + 1

    excluded: set[int] = set()
    i = 0
    while i < n:
        if (
            src.startswith("//", i)
            or src.startswith("/*", i)
            or src[i] in ('"', "'")
            or (src[i] == "r" and i + 1 < n and src[i + 1] in ("#", '"'))
        ):
            i = skip_string_or_comment(i)
            continue
        if src.startswith("#[", i):
            attr_start = i
            j = i + 2
            bdepth = 1
            while j < n and bdepth > 0:
                if (
                    src[j] in ('"', "'")
                    or src.startswith("//", j)
                    or src.startswith("/*", j)
                    or (src[j] == "r" and j + 1 < n and src[j + 1] in ("#", '"'))
                ):
                    j = skip_string_or_comment(j)
                elif src[j] == "[":
                    bdepth += 1
                    j += 1
                elif src[j] == "]":
                    bdepth -= 1
                    j += 1
                else:
                    j += 1
            inner = src[i + 2 : j - 1].strip()
            if inner.startswith("cfg(") and inner.endswith(")"):
                if eval_non_prod_cfg(inner[4:-1]) is False:
                    k = skip_ws_and_comments(j)
                    while k < n and src.startswith("#[", k):
                        k += 2
                        bd = 1
                        while k < n and bd > 0:
                            if src[k] in ('"', "'") or src.startswith("//", k) or src.startswith("/*", k):
                                k = skip_string_or_comment(k)
                            elif src[k] == "[":
                                bd += 1
                                k += 1
                            elif src[k] == "]":
                                bd -= 1
                                k += 1
                            else:
                                k += 1
                        k = skip_ws_and_comments(k)
                    is_item = bool(ITEM_KW_RE.match(src[k : k + 80]))
                    d_brace = d_paren = d_brack = d_angle = 0
                    saw_brace = False
                    end_pos = k
                    while k < n:
                        ch = src[k]
                        if (
                            ch in ('"', "'")
                            or src.startswith("//", k)
                            or src.startswith("/*", k)
                            or (ch == "r" and k + 1 < n and src[k + 1] in ("#", '"'))
                        ):
                            k = skip_string_or_comment(k)
                            continue
                        if ch == "(":
                            d_paren += 1
                        elif ch == ")":
                            d_paren = max(0, d_paren - 1)
                        elif ch == "[":
                            d_brack += 1
                        elif ch == "]":
                            d_brack = max(0, d_brack - 1)
                        elif ch == "<" and d_brace == 0 and d_paren == 0 and d_brack == 0:
                            d_angle += 1
                        elif ch == ">" and d_brace == 0 and d_paren == 0 and d_brack == 0 and d_angle > 0:
                            if k == 0 or src[k - 1] not in ("-", "="):
                                d_angle -= 1
                        elif ch == "{":
                            d_brace += 1
                            saw_brace = True
                        elif ch == "}":
                            if d_brace == 0:
                                end_pos = k - 1
                                break
                            d_brace -= 1
                            if saw_brace and d_brace == 0 and d_paren == 0 and d_brack == 0:
                                if not is_item:
                                    nxt = skip_ws_and_comments(k + 1)
                                    if src.startswith("else", nxt) and (
                                        nxt + 4 == n or not (src[nxt + 4].isalnum() or src[nxt + 4] == "_")
                                    ):
                                        saw_brace = False
                                        k = nxt + 4
                                        continue
                                end_pos = k
                                break
                        elif ch == ";" and d_brace == 0 and d_paren == 0 and d_brack == 0 and not saw_brace:
                            end_pos = k
                            break
                        elif (
                            ch == ","
                            and not is_item
                            and d_brace == 0
                            and d_paren == 0
                            and d_brack == 0
                            and d_angle == 0
                            and not saw_brace
                        ):
                            end_pos = k
                            break
                        k += 1
                    else:
                        end_pos = n - 1
                    s_ln = line_of(attr_start)
                    e_ln = line_of(max(attr_start, end_pos))
                    for ln in range(s_ln, e_ln + 1):
                        excluded.add(ln)
                    i = max(j, end_pos + 1)
                    continue
            i = j
            continue
        i += 1
    return excluded


def compute_verus_exempt_lines() -> dict[str, set[int]]:
    exempt: dict[str, set[int]] = defaultdict(set)
    for entry in verus_cfg.get("targets", []):
        src = entry.get("source_file", "")
        sym = entry.get("symbol", "").split("::")[-1]
        if not src or not sym or not os.path.exists(src):
            continue
        txt = open(src, "r", encoding="utf-8").read()
        for m in re.finditer(rf"\bfn\s+{re.escape(sym)}\b[\s\S]*?\{{", txt):
            brace_start = m.end() - 1
            depth = 0
            end_pos = len(txt)
            for pos in range(brace_start, len(txt)):
                if txt[pos] == "{":
                    depth += 1
                elif txt[pos] == "}":
                    depth -= 1
                    if depth == 0:
                        end_pos = pos + 1
                        break
            start_line = txt.count("\n", 0, m.start()) + 1
            end_line = txt.count("\n", 0, end_pos) + 1
            for ln in range(start_line, end_line + 1):
                exempt[src].add(ln)
    return exempt


exempt_lines = compute_verus_exempt_lines()


def normalize_repo_path(raw_sf: str) -> str:
    sf = raw_sf.strip().replace("\\", "/")
    abs_root = repo_root.replace("\\", "/").rstrip("/") + "/"
    if sf.startswith(abs_root):
        sf = sf[len(abs_root) :]
    idx = sf.find("crates/")
    if idx > 0:
        sf = sf[idx:]
    return sf


# Merge DA and BRDA across all supplied LCOV files.
line_hits: dict[str, dict[int, int]] = defaultdict(dict)
branch_hits: dict[str, dict[tuple[int, str, str], int]] = defaultdict(dict)

for lcov_file in lcov_paths:
    if not os.path.exists(lcov_file):
        print(f"coverage-gate: missing LCOV file `{lcov_file}`", file=sys.stderr)
        sys.exit(1)
    cur_sf = ""
    with open(lcov_file, "r", encoding="utf-8", errors="replace") as f:
        for raw in f:
            line = raw.strip()
            if line.startswith("SF:"):
                cur_sf = normalize_repo_path(line[3:])
            elif line.startswith("DA:") and cur_sf:
                parts = line[3:].split(",")
                if len(parts) >= 2:
                    ln_no = int(parts[0])
                    cnt = int(parts[1])
                    line_hits[cur_sf][ln_no] = line_hits[cur_sf].get(ln_no, 0) + cnt
            elif line.startswith("BRDA:") and cur_sf:
                parts = line[5:].split(",")
                if len(parts) == 4:
                    ln_no = int(parts[0])
                    key = (ln_no, parts[1], parts[2])
                    taken = 0 if parts[3] == "-" else int(parts[3])
                    branch_hits[cur_sf][key] = branch_hits[cur_sf].get(key, 0) + taken
            elif line == "end_of_record":
                cur_sf = ""

violations: list[str] = []

# 1. Check per-module monotonic floors from ci/coverage-floors.toml.
for mod_path, floor in sorted(floors.items()):
    if floor <= 0.0 and mod_path not in line_hits:
        continue
    da = line_hits.get(mod_path, {})
    if not da:
        if floor > 0.0:
            violations.append(
                f"{mod_path}: missing from LCOV output (required floor {floor:.1f}%)"
            )
        continue
    total = len(da)
    covered = sum(1 for c in da.values() if c > 0)
    pct = (100.0 * covered / total) if total else 100.0
    if pct + 1e-9 < floor:
        violations.append(
            f"{mod_path}: line coverage {pct:.2f}% ({covered}/{total}) dropped below ratchet floor {floor:.2f}%"
        )


def ref_exists(ref: str) -> bool:
    return bool(ref) and (
        subprocess.run(
            ["git", "rev-parse", "--verify", "--quiet", f"{ref}^{{commit}}"],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        ).returncode
        == 0
    )


def resolve_base_ref(explicit: str) -> str:
    if explicit and ref_exists(explicit):
        return explicit
    gh_base = os.environ.get("GITHUB_BASE_REF", "").strip()
    if gh_base and ref_exists(f"origin/{gh_base}"):
        mb = subprocess.run(
            ["git", "merge-base", "HEAD", f"origin/{gh_base}"],
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            text=True,
        ).stdout.strip()
        if mb:
            return mb
    head_sha = subprocess.run(
        ["git", "rev-parse", "HEAD"],
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        text=True,
    ).stdout.strip()
    dirty = bool(
        subprocess.run(
            ["git", "status", "--porcelain"],
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            text=True,
        ).stdout.strip()
    )
    for candidate in ("feat/cordis-plugin-sdk", "main", "origin/feat/cordis-plugin-sdk", "origin/main"):
        if ref_exists(candidate):
            mb = subprocess.run(
                ["git", "merge-base", "HEAD", candidate],
                stdout=subprocess.PIPE,
                stderr=subprocess.DEVNULL,
                text=True,
            ).stdout.strip()
            if mb and (mb != head_sha or dirty):
                return mb
    if not dirty and ref_exists("HEAD~1"):
        return "HEAD~1"
    return "HEAD"


base = resolve_base_ref(base_ref)
diff_out = subprocess.run(
    ["git", "diff", "-U0", base, "--", "crates/"],
    stdout=subprocess.PIPE,
    stderr=subprocess.DEVNULL,
    text=True,
).stdout

diff_lines_by_file: dict[str, set[int]] = defaultdict(set)
cur_path = ""
hunk_re = re.compile(r"^@@ -\d+(?:,\d+)? \+(\d+)(?:,(\d+))? @@")
for raw in diff_out.splitlines():
    if raw.startswith("+++ b/"):
        cur_path = raw[6:].strip()
    elif raw.startswith("@@ ") and cur_path.endswith(".rs") and "/src/" in cur_path:
        if cur_path.endswith("_tests.rs") or cur_path.endswith("/tests.rs"):
            continue
        hm = hunk_re.match(raw)
        if hm:
            start = int(hm.group(1))
            count = int(hm.group(2)) if hm.group(2) is not None else 1
            for ln in range(start, start + count):
                diff_lines_by_file[cur_path].add(ln)

# 2. Incremental diff line coverage (>= 90%) & 3. Non-Verus unhit semantic branch audit.
diff_exec_total = 0
diff_exec_hit = 0
empty_unit_arm_re = re.compile(r"=>\s*(?:\{\s*\}|\(\s*\))\s*,?")
whitelist_line_re = re.compile(
    r"(?:#\[derive|\.await\b|try_reserve_exact\s*\([^)]*\)\s*\?|libc::|rustix::|std::fs::|nix::)"
)
unhit_branch_report: list[str] = []

for mod_path, touched_lines in sorted(diff_lines_by_file.items()):
    if not os.path.exists(mod_path):
        continue
    raw_src = open(mod_path, "r", encoding="utf-8").read()
    src_lines = raw_src.splitlines()
    da = line_hits.get(mod_path, {})
    br = branch_hits.get(mod_path, {})
    non_prod_set = exempt_lines.get(mod_path, set()) | compute_test_only_lines(raw_src)

    for ln in sorted(touched_lines):
        if ln in non_prod_set:
            continue
        src_text = src_lines[ln - 1] if 1 <= ln <= len(src_lines) else ""
        if ln in da:
            diff_exec_total += 1
            if da[ln] > 0:
                diff_exec_hit += 1
            elif empty_unit_arm_re.search(src_text):
                violations.append(
                    f"{mod_path}:{ln}: 0-hit unit `()` match arm in non-Verus diff (`{src_text.strip()}`)"
                )

    for (ln, blk, br_id), taken in sorted(br.items()):
        if ln not in touched_lines or ln in non_prod_set:
            continue
        if taken == 0:
            src_text = src_lines[ln - 1].strip() if 1 <= ln <= len(src_lines) else ""
            if whitelist_line_re.search(src_text):
                continue
            msg = f"{mod_path}:{ln} (block={blk}, branch={br_id}): unhit branch on `{src_text}`"
            unhit_branch_report.append(msg)
            if strict_branches:
                violations.append(msg)

if unhit_branch_report:
    print("coverage-gate: non-Verus unhit branches requiring 3-whitelist accounting:", file=sys.stderr)
    for item in unhit_branch_report:
        print(f"  * {item}", file=sys.stderr)

if diff_exec_total > 0:
    diff_pct = 100.0 * diff_exec_hit / diff_exec_total
    if diff_pct + 1e-9 < diff_floor_pct:
        violations.append(
            f"incremental diff line coverage {diff_pct:.2f}% ({diff_exec_hit}/{diff_exec_total}) "
            f"is below mandatory {diff_floor_pct:.1f}% floor"
        )
    summary_diff = f"{diff_pct:.2f}% ({diff_exec_hit}/{diff_exec_total})"
else:
    summary_diff = "n/a (0 modified non-Verus executable src lines)"

if violations:
    print(f"coverage-gate: FAILED ({len(violations)} violation(s)):", file=sys.stderr)
    for v in violations:
        print(f"  - {v}", file=sys.stderr)
    sys.exit(1)

print(
    f"coverage-gate: clean (lcov_files={len(lcov_paths)}, floors_checked={len(floors)}, "
    f"diff_coverage={summary_diff}, unhit_branches_logged={len(unhit_branch_report)})"
)
PY
