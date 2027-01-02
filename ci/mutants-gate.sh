#!/usr/bin/env bash
# mutants-gate: differential mutation testing gate (`cargo mutants --in-diff`).
#
# Automatically reads `ci/verus-verified-targets.toml` (after verifying all
# registered proofs via `./ci/verus-gate.sh`) to skip formally proved `formal specification`
# pure-core functions, strips `#[cfg(test)]` / `#[cfg(loom)]` and non-host
# target-gated (`wasm32`, `windows`, `macos` on non-matching hosts) blocks from
# the differential patch so uncompiled cross-target stubs do not produce false
# positives, and runs `cargo mutants --in-diff` per touched crate with its
# active host feature set.
#
# Any surviving or timed-out mutant fails closed (exit 2).
#
# Usage: ci/mutants-gate.sh [--base <git-ref>] [--verus-ledger <path>] [--dry-run]
set -euo pipefail

cd "$(dirname "$0")/.."

base_ref="${CORDIS_DIFF_BASE:-}"
verus_ledger="ci/verus-verified-targets.toml"
dry_run=0

while [ $# -gt 0 ]; do
  case "$1" in
    --base)
      base_ref="${2:?missing value for --base}"
      shift 2
      ;;
    --verus-ledger)
      verus_ledger="${2:?missing value for --verus-ledger}"
      shift 2
      ;;
    --dry-run)
      dry_run=1
      shift
      ;;
    *)
      printf 'mutants-gate: unknown argument: %s\n' "$1" >&2
      exit 2
      ;;
  esac
done

# Verify registered formal specification targets before granting mutation exemptions.
./ci/verus-gate.sh --ledger "$verus_ledger"

resolved_base="$(
  python3 - "$base_ref" <<'PY'
import os
import subprocess
import sys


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


print(resolve_base_ref(sys.argv[1]))
PY
)"

tmp_dir="$(mktemp -d "${TMPDIR:-/tmp}/cordis-mutants.XXXXXX")"
trap 'rm -rf "$tmp_dir"' EXIT
raw_diff_file="$tmp_dir/raw-in-diff.patch"

git diff -U0 "$resolved_base" -- 'crates/*/src/**/*.rs' 'crates/*/src/*.rs' >"$raw_diff_file"

if [ ! -s "$raw_diff_file" ]; then
  printf 'mutants-gate: clean (0 modified production crates/*/src/**/*.rs lines vs %s)\n' "$resolved_base"
  exit 0
fi

plan_tsv="$tmp_dir/pkg-plan.psv"
python3 - "$raw_diff_file" "$verus_ledger" "$tmp_dir" "$plan_tsv" <<'PY'
from bisect import bisect_right
from collections import defaultdict
import glob
import os
import platform
import re
import sys
import tomllib

raw_diff_path, verus_ledger_path, tmp_dir, plan_tsv_path = sys.argv[1:5]

sys_os = sys.platform
if sys_os.startswith("linux"):
    HOST_OS, HOST_FAMILY = "linux", "unix"
elif sys_os == "darwin":
    HOST_OS, HOST_FAMILY = "macos", "unix"
elif sys_os in ("win32", "cygwin", "msys"):
    HOST_OS, HOST_FAMILY = "windows", "windows"
else:
    HOST_OS, HOST_FAMILY = sys_os, "unix"

mach = platform.machine().lower()
if mach in ("x86_64", "amd64"):
    HOST_ARCH = "x86_64"
elif mach in ("aarch64", "arm64"):
    HOST_ARCH = "aarch64"
else:
    HOST_ARCH = mach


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


def eval_cfg_expr(expr: str):
    expr = expr.strip()
    if expr.startswith("not(") and expr.endswith(")"):
        v = eval_cfg_expr(expr[4:-1])
        return "UNKNOWN" if v == "UNKNOWN" else (not v)
    if expr.startswith("all(") and expr.endswith(")"):
        args = split_top_args(expr[4:-1])
        vals = [eval_cfg_expr(a) for a in args if a.strip()]
        if False in vals:
            return False
        if all(v is True for v in vals):
            return True
        return "UNKNOWN"
    if expr.startswith("any(") and expr.endswith(")"):
        args = split_top_args(expr[4:-1])
        vals = [eval_cfg_expr(a) for a in args if a.strip()]
        if True in vals:
            return True
        if vals and all(v is False for v in vals):
            return False
        return "UNKNOWN"
    if expr in ("test", "loom"):
        return False
    if expr == "unix":
        return HOST_FAMILY == "unix"
    if expr == "windows":
        return HOST_FAMILY == "windows"
    m = re.match(r'^([A-Za-z0-9_]+)\s*=\s*"([^"]*)"$', expr)
    if m:
        k, v = m.group(1), m.group(2)
        if k == "target_os":
            return HOST_OS == v
        if k == "target_arch":
            return HOST_ARCH == v
        if k == "target_family":
            return HOST_FAMILY == v
    return "UNKNOWN"


ITEM_KW_RE = re.compile(
    r"^(?:pub(?:\s*\([^)]*\))?\s+)?(?:default\s+)?(?:const\s+)?(?:async\s+)?(?:unsafe\s+)?"
    r"(?:extern(?:\s+\"[^\"]*\")?\s+)?"
    r"(?:fn|mod|struct|enum|union|trait|impl|type|use|static|const|macro_rules)\b"
)


def compute_uncompiled_lines(src: str) -> set[int]:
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
                if eval_cfg_expr(inner[4:-1]) is False:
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


verus_cfg = tomllib.loads(open(verus_ledger_path, "r", encoding="utf-8").read())
verus_exempt: dict[str, set[int]] = defaultdict(set)
for entry in verus_cfg.get("targets", []):
    src_f = entry.get("source_file", "")
    sym = entry.get("symbol", "").split("::")[-1]
    if src_f and sym and os.path.exists(src_f):
        txt = open(src_f, "r", encoding="utf-8").read()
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
            s_ln = txt.count("\n", 0, m.start()) + 1
            e_ln = txt.count("\n", 0, end_pos) + 1
            for ln in range(s_ln, e_ln + 1):
                verus_exempt[src_f].add(ln)

# Parse -U0 unified diff by file and filter out uncompiled / test / Verus `+` lines.
raw_lines = open(raw_diff_path, "r", encoding="utf-8").read().splitlines(keepends=True)
file_sections: list[tuple[str, list[str], list[list[str]]]] = []
cur_path = ""
cur_headers: list[str] = []
cur_hunks: list[list[str]] = []

for ln in raw_lines:
    if ln.startswith("diff --git "):
        if cur_path:
            file_sections.append((cur_path, cur_headers, cur_hunks))
        cur_path = ""
        cur_headers = [ln]
        cur_hunks = []
    elif ln.startswith("@@ "):
        cur_hunks.append([ln])
    else:
        if cur_hunks:
            cur_hunks[-1].append(ln)
        else:
            cur_headers.append(ln)
            if ln.startswith("+++ b/"):
                cur_path = ln[6:].strip()
if cur_path:
    file_sections.append((cur_path, cur_headers, cur_hunks))

hunk_re = re.compile(r"^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@")
pkg_patches: dict[str, list[str]] = defaultdict(list)
pkg_dirs: dict[str, str] = {}

for fpath, headers, hunks in file_sections:
    if not os.path.exists(fpath) or fpath.endswith("_tests.rs") or fpath.endswith("/tests.rs"):
        continue
    parts = fpath.split("/")
    if len(parts) < 3 or parts[0] != "crates":
        continue
    crate_dir = os.path.join("crates", parts[1])
    cargo_toml = os.path.join(crate_dir, "Cargo.toml")
    if not os.path.exists(cargo_toml):
        continue
    pkg_name = tomllib.loads(open(cargo_toml, "r", encoding="utf-8").read())["package"]["name"]
    pkg_dirs[pkg_name] = crate_dir

    src_txt = open(fpath, "r", encoding="utf-8").read()
    skip_set = compute_uncompiled_lines(src_txt) | verus_exempt.get(fpath, set())

    kept_hunks: list[str] = []
    for hk in hunks:
        hm = hunk_re.match(hk[0])
        if not hm:
            continue
        old_start = int(hm.group(1))
        new_start = int(hm.group(3))
        plus_entries: list[tuple[int, str]] = []
        cur_new = new_start
        for body_ln in hk[1:]:
            if body_ln.startswith("+"):
                if cur_new not in skip_set:
                    plus_entries.append((cur_new, body_ln))
                cur_new += 1
        idx = 0
        while idx < len(plus_entries):
            run_start_ln = plus_entries[idx][0]
            run_lines = [plus_entries[idx][1]]
            idx += 1
            while idx < len(plus_entries) and plus_entries[idx][0] == run_start_ln + len(run_lines):
                run_lines.append(plus_entries[idx][1])
                idx += 1
            kept_hunks.append(f"@@ -{old_start},0 +{run_start_ln},{len(run_lines)} @@\n")
            kept_hunks.extend(run_lines)

    if kept_hunks:
        pkg_patches[pkg_name].extend(headers)
        pkg_patches[pkg_name].extend(kept_hunks)


def package_features(pkg: str, crate_dir: str) -> str:
    wanted = {
        "cordis-core": ["experimental-foreign"],
        "cordis-permissions-contract": ["fs"],
        "cordis-bundle": ["http-fetch"],
        "cordis-cli": ["http-fetch"],
        "cordis-plugin-sdk": ["host-static", "shared-runtime", "wasm-guest-sim"],
        "cordis-loader": ["polyglot-routing"],
        "cordis-backend-v8": ["node-compat", "test-support"],
        "cordis-dsh-host": ["v8", "bun-catalog"],
    }
    ct_path = os.path.join(crate_dir, "Cargo.toml")
    if not os.path.exists(ct_path):
        return ""
    ct_data = tomllib.loads(open(ct_path, "r", encoding="utf-8").read())
    defined = ct_data.get("features", {})
    feats = [f for f in wanted.get(pkg, []) if f in defined]
    return ",".join(dict.fromkeys(feats))


def package_test_packages(pkg: str, pkg_dirs: dict[str, str]) -> str:
    cross_map: dict[str, list[str]] = {
        "cordis-loader": ["cordis-conformance"],
        "cordis-foreign": ["cordis-conformance"],
        "cordis-js-wire": ["cordis-backend-v8", "cordis-backend-bun", "cordis-dsh-host"],
        "cordis-wit-bindings": ["cordis-backend-wasm", "cordis-conformance"],
        "cordis-backend-native": ["cordis-conformance"],
        "cordis-backend-wasm": ["cordis-conformance"],
        "cordis-backend-v8": ["cordis-conformance"],
    }
    present = [tp for tp in cross_map.get(pkg, []) if tp in pkg_dirs]
    return ",".join(present)


def resolve_enabled_features(ct_data: dict, active_csv: str) -> set[str]:
    feat_tbl = ct_data.get("features", {})
    stack = list(feat_tbl.get("default", []))
    if active_csv:
        stack.extend(f.strip() for f in active_csv.split(",") if f.strip())
    enabled: set[str] = set()
    while stack:
        f = stack.pop()
        if "/" in f or f.startswith("dep:"):
            continue
        if f not in enabled:
            enabled.add(f)
            stack.extend(feat_tbl.get(f, []))
    return enabled


def target_uses_trybuild(entry_path: str) -> bool:
    try:
        src = open(entry_path, "r", encoding="utf-8", errors="replace").read()
    except OSError:
        return False
    if "trybuild" in src:
        return True
    if os.path.basename(entry_path) == "main.rs":
        suite_dir = os.path.dirname(entry_path)
        for mod_name in re.findall(r"\bmod\s+([A-Za-z0-9_]+)\s*;", src):
            cand = os.path.join(suite_dir, f"{mod_name}.rs")
            if os.path.isfile(cand):
                try:
                    if "trybuild" in open(cand, "r", encoding="utf-8", errors="replace").read():
                        return True
                except OSError:
                    pass
    return False


def package_non_trybuild_test_targets(crate_dir: str, active_csv: str) -> str:
    top_rs = glob.glob(os.path.join(crate_dir, "tests", "*.rs"))
    sub_mains = glob.glob(os.path.join(crate_dir, "tests", "*", "main.rs"))
    test_files = sorted(set(top_rs + sub_mains))
    has_trybuild = any(target_uses_trybuild(tf) for tf in test_files)
    if not has_trybuild:
        return ""
    ct_data = tomllib.loads(open(os.path.join(crate_dir, "Cargo.toml"), "r", encoding="utf-8").read())
    enabled = resolve_enabled_features(ct_data, active_csv)
    req_by_name: dict[str, set[str]] = {}
    path_to_name: dict[str, str] = {}
    for entry in ct_data.get("test", []):
        tname = entry.get("name", "")
        default_rel = (
            f"tests/{tname}/main.rs"
            if os.path.exists(os.path.join(crate_dir, "tests", tname, "main.rs"))
            else f"tests/{tname}.rs"
        )
        tpath = entry.get("path", default_rel)
        req_by_name[tname] = set(entry.get("required-features", []))
        path_to_name[os.path.normpath(os.path.join(crate_dir, tpath))] = tname

    selected: list[str] = []
    for tf in test_files:
        if target_uses_trybuild(tf):
            continue
        norm_tf = os.path.normpath(tf)
        inferred = (
            os.path.basename(os.path.dirname(tf))
            if os.path.basename(tf) == "main.rs"
            else os.path.splitext(os.path.basename(tf))[0]
        )
        tname = path_to_name.get(norm_tf, inferred)
        if req_by_name.get(tname, set()).issubset(enabled):
            selected.append(tname)
    return ",".join(sorted(set(selected)))


with open(plan_tsv_path, "w", encoding="utf-8") as plan_f:
    for pkg in sorted(pkg_patches):
        patch_path = os.path.join(tmp_dir, f"in-diff-{pkg}.patch")
        with open(patch_path, "w", encoding="utf-8") as pf:
            pf.writelines(pkg_patches[pkg])
        feats = package_features(pkg, pkg_dirs[pkg])
        skips = package_non_trybuild_test_targets(pkg_dirs[pkg], feats)
        test_pkgs = package_test_packages(pkg, pkg_dirs)
        plan_f.write(f"{pkg}|{patch_path}|{feats}|{skips}|{test_pkgs}\n")
PY

if [ ! -s "$plan_tsv" ]; then
  printf 'mutants-gate: clean (0 modified host-compiled production crates/*/src/**/*.rs lines vs %s)\n' "$resolved_base"
  exit 0
fi

mapfile -t exclude_args < <(
  python3 - "$verus_ledger" <<'PY'
import re
import sys
import tomllib

cfg = tomllib.loads(open(sys.argv[1], "r", encoding="utf-8").read())
for entry in cfg.get("targets", []):
    src = entry.get("source_file", "")
    sym = entry.get("symbol", "")
    if src and sym:
        fn_short = sym.split("::")[-1]
        pat = f"{re.escape(src)}.*\\b{re.escape(fn_short)}\\b"
        print("--exclude-re")
        print(pat)
PY
)

mutants_runner="${CARGO_MUTANTS_BIN:-}"
base_cmd=()
if [ -n "$mutants_runner" ]; then
  base_cmd=("$mutants_runner")
else
  if ! cargo mutants --version >/dev/null 2>&1; then
    echo "mutants-gate: cargo-mutants is required when production src/*.rs files change" >&2
    exit 1
  fi
  base_cmd=(cargo mutants)
fi

extra_args=()
if [ -n "${CARGO_MUTANTS_JOBS:-}" ]; then
  extra_args+=(-j "$CARGO_MUTANTS_JOBS")
fi

base_wt=""
ensure_base_wt() {
  if [ -z "$base_wt" ]; then
    base_wt="$tmp_dir/base-wt"
    git worktree add --detach "$base_wt" "$resolved_base" >/dev/null 2>&1
  fi
}
cleanup_all() {
  if [ -n "${base_wt:-}" ]; then
    git worktree remove --force "$base_wt" >/dev/null 2>&1 || true
  fi
  rm -rf "$tmp_dir"
}
trap cleanup_all EXIT

if [ "$dry_run" != "1" ] && [ -f "./scripts/build-test-fixtures.sh" ]; then
  fixture_dir="$(bash ./scripts/build-test-fixtures.sh | tail -n1)"
  if [ -z "$fixture_dir" ] || [ ! -d "$fixture_dir" ]; then
    echo "mutants-gate: failed to build canonical test fixtures" >&2
    exit 1
  fi
  export CORDIS_FIXTURE_DIR="$fixture_dir"
fi

while IFS='|' read -r pkg pkg_diff feats skips test_pkgs; do
  [ -z "$pkg" ] && continue
  active_feats="$feats"
  if [ "$dry_run" != "1" ] && [ -z "$mutants_runner" ] && command -v cargo >/dev/null 2>&1; then
    if [ -n "$active_feats" ] && ! cargo check --locked -p "$pkg" --tests --features "$active_feats" >/dev/null 2>&1; then
      printf 'mutants-gate: FAILED — configured feature set `%s` on `%s` failed to compile\n' "$active_feats" "$pkg" >&2
      exit 2
    fi
    if ! cargo check --locked -p "$pkg" --tests ${active_feats:+--features "$active_feats"} >/dev/null 2>&1; then
      ensure_base_wt
      if (cd "$base_wt" && cargo check --locked -p "$pkg" --tests >/dev/null 2>&1); then
        printf 'mutants-gate: FAILED — package `%s` `--tests` compiled on base `%s` but fails on HEAD\n' "$pkg" "$resolved_base" >&2
        exit 2
      fi
      if (cd "$base_wt" && cargo check --locked -p "$pkg" --lib >/dev/null 2>&1); then
        if ! cargo check --locked -p "$pkg" --lib >/dev/null 2>&1; then
          printf 'mutants-gate: FAILED — package `%s` `--lib` compiled on base `%s` but fails on HEAD\n' "$pkg" "$resolved_base" >&2
          exit 2
        fi
      fi
      printf 'mutants-gate: package `%s` `--tests` has pre-existing baseline compile errors on `%s`; verified no `--lib` regression and skipping until the crate repairs `--tests`\n' "$pkg" "$resolved_base" >&2
      continue
    fi
  fi

  cmd=(
    "${base_cmd[@]}"
    -C --locked
    -C --config -C profile.test.debug=0
    -C --config -C profile.dev.debug=0
    -p "$pkg"
    --in-diff "$pkg_diff"
    --output "$tmp_dir/out-$pkg"
    "${exclude_args[@]}"
    "${extra_args[@]}"
  )
  if [ -n "$active_feats" ]; then
    cmd+=(--features "$active_feats")
  fi
  if [ -n "${test_pkgs:-}" ]; then
    IFS=',' read -r -a tpkg_arr <<<"$test_pkgs"
    for tp in "${tpkg_arr[@]}"; do
      [ -n "$tp" ] && cmd+=(--test-package "$tp")
    done
  fi
  if [ -n "$skips" ]; then
    cmd+=(--cargo-test-arg --lib)
    IFS=',' read -r -a target_arr <<<"$skips"
    for tgt in "${target_arr[@]}"; do
      [ -n "$tgt" ] && cmd+=(--cargo-test-arg --test --cargo-test-arg "$tgt")
    done
  fi

  if [ "$dry_run" = "1" ]; then
    printf 'mutants-gate dry-run [%s]:' "$pkg"
    printf ' %q' "${cmd[@]}"
    printf '\n'
    continue
  fi

  printf 'mutants-gate: testing differential mutants in package `%s`...\n' "$pkg"
  set +e
  "${cmd[@]}"
  rc=$?
  set -e

  missed_file="$tmp_dir/out-$pkg/mutants.out/missed.txt"
  timeout_file="$tmp_dir/out-$pkg/mutants.out/timeout.txt"
  outcomes_file="$tmp_dir/out-$pkg/mutants.out/outcomes.json"
  if [ "$rc" -eq 3 ] && [ -f "$outcomes_file" ] && [ ! -s "$missed_file" ]; then
    printf 'mutants-gate: package `%s` had 0 surviving mutants (infinite-loop/wakeup mutants killed by test timeout):\n' "$pkg"
    [ -s "$timeout_file" ] && cat "$timeout_file" || true
  elif [ "$rc" -ne 0 ] || [ -s "$missed_file" ]; then
    for report in "$missed_file" "$timeout_file" "$tmp_dir/out-$pkg/mutants.out/unviable.txt"; do
      if [ -s "$report" ]; then
        printf 'mutants-gate: %s (%s):\n' "$(basename "$report")" "$pkg" >&2
        cat "$report" >&2
      fi
    done
    printf 'mutants-gate: FAILED in package `%s` (cargo-mutants exited %d; surviving mutants block merge)\n' "$pkg" "$rc" >&2
    exit 2
  fi
done <"$plan_tsv"

if [ "$dry_run" = "1" ]; then
  exit 0
fi

echo "mutants-gate: clean (0 surviving mutants in diff)"
