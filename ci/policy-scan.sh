#!/usr/bin/env bash
# policy-scan: structural test-policy referee gate.
#
# Enforces:
# 1. < 800-line file cap on newly created or split test files, plus shrinking
#    per-file line ceilings on legacy >= 800-line baseline files.
# 2. Ban on ticket/phase/defect ID tokens in test/bench file paths and function
#    names outside immutable FROZEN_HISTORICAL_TARGETS (and shrinking legacy
#    migration targets).
# 3. Ban on new raw #[tokio::test] / tokio::runtime::Builder in async tests
#    outside loom::model, trybuild UI fixtures, benches, and verify-t131 stop
#    markers.
# 4. Benchmark bitrot compilation check (`cargo bench --locked --benches --no-run`).
#
# Usage: ci/policy-scan.sh [--base <git-ref>] [--skip-bench]
set -euo pipefail

cd "$(dirname "$0")/.."
repo_root="$PWD"

base_ref="${CORDIS_DIFF_BASE:-}"
skip_bench="${CORDIS_POLICY_SCAN_SKIP_BENCH:-0}"

while [ $# -gt 0 ]; do
  case "$1" in
    --base)
      base_ref="${2:?missing value for --base}"
      shift 2
      ;;
    --skip-bench)
      skip_bench=1
      shift
      ;;
    *)
      printf 'policy-scan: unknown argument: %s\n' "$1" >&2
      exit 2
      ;;
  esac
done

python3 - "$repo_root" "$base_ref" <<'PY'
import glob
import json
import os
import re
import subprocess
import sys

repo_root, base_ref = sys.argv[1], sys.argv[2]
os.chdir(repo_root)

with open("ci/policy-baseline.json", "r", encoding="utf-8") as f:
    baseline = json.load(f)

max_lines = int(baseline["max_test_file_lines"])
frozen_targets = set(baseline["frozen_historical_targets"])
legacy_migration_paths = set(baseline["legacy_migration_ticket_paths"])
verify_t131_files = set(baseline["verify_t131_stop_marker_files"])
oversized_ceilings: dict[str, int] = baseline["legacy_oversized_test_file_ceilings"]
tokio_ceilings: dict[str, int] = baseline["legacy_raw_tokio_test_ceilings"]
legacy_fn_allowlist: dict[str, set[str]] = {
    k: set(v) for k, v in baseline["legacy_ticket_fn_allowlist"].items()
}

id_re = re.compile(
    r"(?:^|/|_)(?!e2e(?:_|$|\.))((?:t|e|s|d|phase)\d+[a-z]?|punchlist|issue_?\d+|sec_\d+)(?:_|$|\.)",
    re.IGNORECASE,
)
fn_re = re.compile(r"^\s*(?:pub\s+)?(?:async\s+)?fn\s+([A-Za-z0-9_]+)", re.MULTILINE)
tokio_attr_re = re.compile(r"#\[\s*(?:tokio::)?test\s*\(\s*flavor\s*=|#\[\s*tokio::test\b")
tokio_builder_re = re.compile(r"\btokio::runtime::(?:Builder|Runtime)\b")


def is_ui_fixture(path: str) -> bool:
    parts = path.split("/")
    return any(seg == "ui" or seg.startswith("ui-") for seg in parts)


def ref_exists(ref: str) -> bool:
    if not ref:
        return False
    return (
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
violations: list[str] = []

test_files = sorted(glob.glob("crates/*/tests/**/*.rs", recursive=True))
bench_files = sorted(glob.glob("crates/*/benches/**/*.rs", recursive=True))
src_files = sorted(glob.glob("crates/*/src/**/*.rs", recursive=True))

# 1. File path ticket-ID check & function ticket-ID check across src, tests, benches.
for path in sorted(src_files + test_files + bench_files):
    m = id_re.search(path)
    if m and path not in frozen_targets and path not in legacy_migration_paths:
        violations.append(
            f"{path}: banned ticket/phase/defect ID token `{m.group(1)}` in path "
            "(outside FROZEN_HISTORICAL_TARGETS)"
        )
    with open(path, "r", encoding="utf-8") as f:
        txt = f.read()
    allowed_fns = legacy_fn_allowlist.get(path, set())
    for fm in fn_re.finditer(txt):
        fn_name = fm.group(1)
        tm = id_re.search(fn_name)
        if tm and fn_name not in allowed_fns:
            violations.append(
                f"{path}: banned ticket/phase/defect ID token `{tm.group(1)}` in fn `{fn_name}`"
            )

# 2. < 800-line cap & raw #[tokio::test] / Builder shrinking ceiling across tests.
for path in test_files:
    if is_ui_fixture(path):
        continue
    with open(path, "r", encoding="utf-8") as f:
        txt = f.read()
    line_count = txt.count("\n") + (0 if txt.endswith("\n") or not txt else 1)
    ceiling = oversized_ceilings.get(path)
    if ceiling is None:
        if line_count >= max_lines:
            violations.append(
                f"{path}: {line_count} lines exceeds < {max_lines}-line policy cap "
                "(split into 4-section domain files or `*_parts/` submodules)"
            )
    elif line_count > ceiling:
        violations.append(
            f"{path}: legacy oversized test file grew from {ceiling} to {line_count} lines "
            "(must shrink via `*_parts/` extraction, never grow)"
        )

    if not os.path.basename(path).startswith("loom_"):
        raw_tokio_cnt = len(tokio_attr_re.findall(txt)) + len(tokio_builder_re.findall(txt))
        allowed_cnt = tokio_ceilings.get(path, 0)
        if raw_tokio_cnt > allowed_cnt:
            violations.append(
                f"{path}: raw `#[tokio::test]` / `tokio::runtime::Builder` count ({raw_tokio_cnt}) "
                f"exceeds shrinking baseline ceiling ({allowed_cnt}); use `cordis_test!`"
            )

# Check src/**/*.rs inline test blocks for newly added raw #[tokio::test].
for path in src_files:
    with open(path, "r", encoding="utf-8") as f:
        txt = f.read()
    raw_tokio_cnt = len(tokio_attr_re.findall(txt))
    allowed_cnt = tokio_ceilings.get(path, 0)
    if raw_tokio_cnt > allowed_cnt:
        violations.append(
            f"{path}: inline `#[tokio::test]` count ({raw_tokio_cnt}) exceeds baseline ({allowed_cnt}); use `cordis_test!`"
        )

# 3. Diff-level check: reject newly added raw #[tokio::test] / Builder lines in
# modified async integration test files even if old lines were deleted elsewhere.
diff_proc = subprocess.run(
    ["git", "diff", "-U0", base, "--", "crates/"],
    stdout=subprocess.PIPE,
    stderr=subprocess.DEVNULL,
    text=True,
)
cur_file = ""
for raw in diff_proc.stdout.splitlines():
    if raw.startswith("+++ b/"):
        cur_file = raw[6:].strip()
        continue
    if not raw.startswith("+") or raw.startswith("+++"):
        continue
    if not cur_file.endswith(".rs") or is_ui_fixture(cur_file):
        continue
    if "/benches/" in cur_file or os.path.basename(cur_file).startswith("loom_"):
        continue
    if cur_file in verify_t131_files:
        continue
    added = raw[1:]
    code = added.split("//", 1)[0]
    if tokio_attr_re.search(code) or tokio_builder_re.search(code):
        violations.append(
            f"{cur_file}: newly added raw `#[tokio::test]` or `tokio::runtime::Builder` in diff (`{added.strip()}`); use `cordis_test!`"
        )

if violations:
    print(f"policy-scan: FAILED ({len(violations)} violation(s)):", file=sys.stderr)
    for v in violations:
        print(f"  - {v}", file=sys.stderr)
    sys.exit(1)

print(
    f"policy-scan: AST & layout checks clean ({len(test_files)} test files, "
    f"{len(src_files)} src modules)"
)
PY

if [ "$skip_bench" != "1" ]; then
  mapfile -t bench_pkgs < <(
    python3 - <<'PY'
import json
import subprocess

meta = json.loads(
    subprocess.check_output(["cargo", "metadata", "--no-deps", "--format-version", "1"])
)
for pkg in meta["packages"]:
    if any("bench" in t.get("kind", []) for t in pkg.get("targets", [])):
        print(pkg["name"])
PY
  )
  if [ "${#bench_pkgs[@]}" -eq 0 ]; then
    echo "policy-scan: expected at least one workspace [[bench]] target" >&2
    exit 1
  fi
  offline_args=()
  if [ "${CORDIS_CI_OFFLINE:-0}" = "1" ]; then
    offline_args+=(--offline)
  fi
  pkg_args=()
  for pkg in "${bench_pkgs[@]}"; do
    pkg_args+=(-p "$pkg")
  done
  cargo bench --locked "${offline_args[@]}" "${pkg_args[@]}" --benches --no-run
  printf 'policy-scan: benchmark targets compiled cleanly (%s)\n' "${bench_pkgs[*]}"
fi
