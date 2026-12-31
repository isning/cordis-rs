#!/usr/bin/env bash
# guard-protected-paths: Wave 0 immutable referee tamper-lock.
#
# Blocks implementation tickets (T01..T16 and unmarked branches) from modifying
# protected governance/referee files, weakening workspace lints or coverage
# floors, registering unverified Verus targets, adding #[allow(...)] /
# #[ignore] / #[mutants::skip] / #[coverage(off)], or stripping existing test
# assertions without compensating table/assertion coverage.
#
# Usage: ci/guard-protected-paths.sh [--base <git-ref>] [--ticket <id>]
set -euo pipefail

cd "$(dirname "$0")/.."
repo_root="$PWD"

base_ref="${CORDIS_DIFF_BASE:-}"
ticket_arg="${CORDIS_TICKET_ID:-}"

while [ $# -gt 0 ]; do
  case "$1" in
    --base)
      base_ref="${2:?missing value for --base}"
      shift 2
      ;;
    --ticket)
      ticket_arg="${2:?missing value for --ticket}"
      shift 2
      ;;
    *)
      printf 'guard-protected-paths: unknown argument: %s\n' "$1" >&2
      exit 2
      ;;
  esac
done

python3 - "$repo_root" "$base_ref" "$ticket_arg" <<'PY'
import os
import re
import subprocess
import sys
import tomllib

repo_root, base_ref, ticket_arg = sys.argv[1], sys.argv[2], sys.argv[3]
os.chdir(repo_root)


def git(*args: str, check: bool = True) -> str:
    res = subprocess.run(
        ["git", *args],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    if check and res.returncode != 0:
        raise RuntimeError(f"git {' '.join(args)} failed: {res.stderr.strip()}")
    return res.stdout


def ref_exists(ref: str) -> bool:
    if not ref:
        return False
    res = subprocess.run(
        ["git", "rev-parse", "--verify", "--quiet", f"{ref}^{{commit}}"],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    return res.returncode == 0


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


def resolve_ticket_id(raw: str) -> str:
    candidates = [
        raw,
        os.environ.get("CORDIS_TICKET_ID", ""),
        os.environ.get("GITHUB_HEAD_REF", ""),
        git("rev-parse", "--abbrev-ref", "HEAD", check=False).strip(),
    ]
    pat = re.compile(
        r"(?:^|[^A-Za-z0-9])(t(?:0[0-9]|1[0-7])|wave-?[0-4]|w[0-4])(?:[^A-Za-z0-9]|$)",
        re.IGNORECASE,
    )
    for item in candidates:
        m = pat.search(item or "")
        if m:
            tok = m.group(1).upper().replace("WAVE-", "W").replace("WAVE", "W")
            return tok
    return "UNSPECIFIED"


base = resolve_base_ref(base_ref)
ticket = resolve_ticket_id(ticket_arg)
is_governance = ticket in {"T00", "T17", "W0"}
wave_allowed_ci: dict[str, set[str]] = {
    "W1": {
        "ci/asan-ffi-gate.sh",
        "ci/coverage-floors.toml",
        "ci/coverage-gate.sh",
        "ci/mutants-gate.sh",
        "ci/policy-baseline.json",
        "ci/verus-verified-targets.toml",
    },
    "W2": {
        "ci/coverage-floors.toml",
        "ci/coverage-gate.sh",
        "ci/mutants-gate.sh",
        "ci/policy-baseline.json",
    },
    "W3": {
        "ci/coverage-floors.toml",
        "ci/miri-gate.sh",
        "ci/mutants-gate.sh",
    },
    "W4": {
        "ci/asan-ffi-gate.sh",
        "ci/coverage-floors.toml",
        "ci/coverage-gate.sh",
        "ci/miri-gate.sh",
        "ci/mutants-gate.sh",
        "ci/package-release-crates.sh",
        "ci/policy-baseline.json",
        "ci/self-test-referee.sh",
    },
}
wave_allowed_workflows = {
    ".github/workflows/ci.yml",
    ".github/workflows/plugin-sdk-fast-gate.yml",
    ".github/workflows/correctness-assurance.yml",
}

# Combine committed branch changes since `base` AND uncommitted/staged changes,
# plus untracked non-ignored files under protected / source directories.
changed_files = set()
for line in git("diff", "--name-only", base).splitlines():
    if line.strip():
        changed_files.add(line.strip())
for line in git("ls-files", "--others", "--exclude-standard").splitlines():
    if line.strip():
        changed_files.add(line.strip())

violations: list[str] = []


def read_base_file(path: str) -> str | None:
    res = subprocess.run(
        ["git", "show", f"{base}:{path}"],
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        text=True,
    )
    return res.stdout if res.returncode == 0 else None


# 1. Protected path enforcement for non-governance tickets.
for path in sorted(changed_files):
    if path == "docs/agents/testing-policy.md" and not is_governance:
        violations.append(
            f"{path}: protected testing constitution may only be edited by T00/T17 (active ticket: {ticket})"
        )
    elif path == "tests/support/harness.rs" and not is_governance:
        violations.append(
            f"{path}: shared cordis_test! referee harness is frozen after T00 (active ticket: {ticket})"
        )
    elif path.startswith("ci/"):
        if path == "ci/coverage-floors.toml":
            # Validated monotonically below for all tickets.
            pass
        elif path == "ci/verus-verified-targets.toml":
            # Validated via ci/verus-gate.sh below for all tickets.
            pass
        elif path == "ci/internal-api-contract.sh" and ticket == "T01":
            # Narrow T01 exemption: adding cordis-timer seam assertion.
            if os.path.exists(path):
                cur_txt = open(path, "r", encoding="utf-8").read()
                if "cordis-core" not in cur_txt or "__internal" not in cur_txt:
                    violations.append(
                        f"{path}: T01 exemption must retain existing cordis-core __internal checks"
                    )
            else:
                violations.append(f"{path}: protected script deleted")
        elif path in wave_allowed_ci.get(ticket, set()):
            if not os.path.exists(path):
                violations.append(f"{path}: protected CI referee file deleted")
        elif not is_governance:
            violations.append(
                f"{path}: protected CI referee file cannot be modified by ticket {ticket}"
            )
    elif path.startswith(".github/") and not is_governance:
        allowed_t05_workflows = wave_allowed_workflows
        if ticket in {"W1", "W2", "W4"} and path in wave_allowed_workflows and os.path.exists(path):
            pass
        elif ticket == "T05" and path in allowed_t05_workflows and os.path.exists(path):
            diff_txt = git("diff", "-U0", base, "--", path)
            non_header = [
                ln
                for ln in diff_txt.splitlines()
                if (ln.startswith("+") or ln.startswith("-"))
                and not ln.startswith("+++")
                and not ln.startswith("---")
            ]
            if not non_header or any(
                "cordis-permissions-contract/fs" not in ln
                and "cordis-bundle/http-fetch" not in ln
                for ln in non_header
                if ln.startswith("+")
            ):
                violations.append(
                    f"{path}: T05 may only wire `cordis-permissions-contract/fs` into workflow feature lists"
                )
        else:
            violations.append(
                f"{path}: protected GitHub workflow/action cannot be modified by ticket {ticket}"
            )

# 2. Monotonic [workspace.lints] lock in root Cargo.toml (applies to ALL tickets).
if "Cargo.toml" in changed_files and os.path.exists("Cargo.toml"):
    cur_cargo = tomllib.loads(open("Cargo.toml", "rb").read().decode("utf-8"))
    ws_lints = cur_cargo.get("workspace", {}).get("lints", {})
    clippy_lints = ws_lints.get("clippy", {})
    rust_lints = ws_lints.get("rust", {})

    def lint_level(table: dict, key: str) -> str | None:
        val = table.get(key)
        if isinstance(val, str):
            return val
        if isinstance(val, dict):
            return val.get("level")
        return None

    for req_clippy in ("await_holding_lock", "dbg_macro", "todo"):
        if lint_level(clippy_lints, req_clippy) not in {"deny", "forbid"}:
            violations.append(
                f"Cargo.toml: [workspace.lints.clippy].{req_clippy} must remain `deny` or `forbid`"
            )
    if lint_level(rust_lints, "missing_docs") not in {"warn", "deny", "forbid"}:
        violations.append(
            "Cargo.toml: [workspace.lints.rust].missing_docs must remain at least `warn`"
        )
    if not is_governance:
        base_raw = read_base_file("Cargo.toml")
        if base_raw is not None:
            base_lints = tomllib.loads(base_raw).get("workspace", {}).get("lints", {})
            if ws_lints != base_lints:
                violations.append(
                    f"Cargo.toml: [workspace.lints] is frozen against modification by ticket {ticket}"
                )

# 3. Monotonic coverage-floors.toml lock (no floor reduction or module deletion).
if "ci/coverage-floors.toml" in changed_files:
    if not os.path.exists("ci/coverage-floors.toml"):
        violations.append("ci/coverage-floors.toml: cannot delete coverage floors ledger")
    else:
        cur_cov = tomllib.loads(open("ci/coverage-floors.toml", "r", encoding="utf-8").read())
        diff_floor = float(cur_cov.get("diff_line_floor_percent", 0.0))
        if diff_floor < 90.0:
            violations.append(
                f"ci/coverage-floors.toml: diff_line_floor_percent ({diff_floor}) cannot drop below 90.0"
            )
        cur_floors = cur_cov.get("floors", {})
        base_cov_raw = read_base_file("ci/coverage-floors.toml")
        if base_cov_raw is not None:
            base_floors = tomllib.loads(base_cov_raw).get("floors", {})
            for mod_path, old_floor in base_floors.items():
                if mod_path not in cur_floors:
                    if os.path.exists(mod_path):
                        violations.append(
                            f"ci/coverage-floors.toml: removed existing module `{mod_path}` from floor ledger"
                        )
                elif float(cur_floors[mod_path]) < float(old_floor):
                    violations.append(
                        f"ci/coverage-floors.toml: floor for `{mod_path}` decreased ({old_floor} -> {cur_floors[mod_path]})"
                    )

# 4. Verus target registration lock: any edit to ci/verus-verified-targets.toml
# must pass ci/verus-gate.sh in the same working tree.
if "ci/verus-verified-targets.toml" in changed_files:
    if not os.path.exists("ci/verus-verified-targets.toml"):
        violations.append("ci/verus-verified-targets.toml: cannot delete Verus ledger")
    else:
        base_verus_raw = read_base_file("ci/verus-verified-targets.toml")
        cur_verus = tomllib.loads(
            open("ci/verus-verified-targets.toml", "r", encoding="utf-8").read()
        )
        if base_verus_raw is not None and not is_governance:
            base_targets = {
                (t.get("source_file"), t.get("symbol"))
                for t in tomllib.loads(base_verus_raw).get("targets", [])
            }
            cur_targets = {
                (t.get("source_file"), t.get("symbol"))
                for t in cur_verus.get("targets", [])
            }
            for src_f, sym in sorted(base_targets - cur_targets):
                if src_f and os.path.exists(src_f):
                    violations.append(
                        f"ci/verus-verified-targets.toml: cannot unregister `{sym}` in `{src_f}` without governance ticket"
                    )
        if cur_verus.get("targets"):
            v_run = subprocess.run(
                ["bash", "ci/verus-gate.sh"],
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                text=True,
            )
            if v_run.returncode != 0:
                violations.append(
                    f"ci/verus-verified-targets.toml: registered target failed ci/verus-gate.sh:\n{v_run.stdout.strip()}"
                )

# 5. Banned attributes & net assertion stripping scan across Rust diffs.
mutants_skip_re = re.compile(r"#\s*!\s*\[.*mutants::skip|#\s*\[.*mutants::skip")
coverage_off_re = re.compile(r"#\s*!\s*\[\s*(?:cfg_attr\([^]]*,\s*)?coverage\s*\(\s*off\s*\)|#\s*\[\s*(?:cfg_attr\([^]]*,\s*)?coverage\s*\(\s*off\s*\)")
allow_attr_re = re.compile(r"#\s*!?\s*\[\s*(?:cfg_attr\([^]]*,\s*)?allow\s*\(")
ignore_attr_re = re.compile(r"#\s*\[\s*(?:cfg_attr\([^]]*,\s*)?ignore\b")
assert_signal_re = re.compile(
    r"\b(?:(?:debug_)?assert(?:_eq|_ne|_matches)?!|assert_\w+_table\b)"
    r"|\b\w*Case\s*\{"
)


def is_test_rs(path: str) -> bool:
    if not path.endswith(".rs"):
        return False
    return "/tests/" in path or path.endswith("_tests.rs") or path.endswith("/tests.rs")


def strip_line_comment(line: str) -> str:
    idx = line.find("//")
    return line[:idx] if idx >= 0 else line


added_test_assertions = 0
removed_test_assertions = 0
modified_existing_test_files: list[str] = []

rs_changed = sorted(p for p in changed_files if p.endswith(".rs"))
for path in rs_changed:
    in_crates_or_examples = path.startswith("crates/") or path.startswith("examples/")
    base_content = read_base_file(path)
    is_untracked = base_content is None

    if is_untracked and os.path.exists(path):
        added_lines = open(path, "r", encoding="utf-8").read().splitlines()
        removed_lines: list[str] = []
    else:
        diff_out = git("diff", "-U0", base, "--", path)
        added_lines = []
        removed_lines = []
        for raw in diff_out.splitlines():
            if raw.startswith("+++") or raw.startswith("---"):
                continue
            if raw.startswith("+"):
                added_lines.append(raw[1:])
            elif raw.startswith("-"):
                removed_lines.append(raw[1:])

    for ln in added_lines:
        code = strip_line_comment(ln)
        if mutants_skip_re.search(code):
            violations.append(f"{path}: banned `#[mutants::skip]` attribute added: `{ln.strip()}`")
        if coverage_off_re.search(code):
            violations.append(f"{path}: unauthorized `#[coverage(off)]` attribute added: `{ln.strip()}`")
        if in_crates_or_examples:
            if allow_attr_re.search(code):
                violations.append(f"{path}: banned `#[allow(...)]` attribute added: `{ln.strip()}`")
            if ignore_attr_re.search(code):
                violations.append(f"{path}: banned `#[ignore]` attribute added: `{ln.strip()}`")

    if is_test_rs(path):
        if ticket == "W2" and path.startswith("crates/cordis-wasm-prototype/") and not os.path.exists(path):
            continue
        add_cnt = sum(len(assert_signal_re.findall(strip_line_comment(ln))) for ln in added_lines)
        rem_cnt = sum(len(assert_signal_re.findall(strip_line_comment(ln))) for ln in removed_lines)
        added_test_assertions += add_cnt
        removed_test_assertions += rem_cnt
        if base_content is not None and rem_cnt > add_cnt:
            modified_existing_test_files.append(f"{path} (-{rem_cnt}/+{add_cnt})")

# Documented Category D dead-patch deletions (Table 2.2) have small bounded drops
# only in their specific owning tickets; otherwise net assertion drops across the
# diff fail closed.
wave_assertion_retirement = {"W1": 140, "W2": 0, "W4": 40}
category_d_allowance = wave_assertion_retirement.get(
    ticket, 4 if ticket in {"T04", "T06", "T07", "T10"} else 0
)
if removed_test_assertions > added_test_assertions + category_d_allowance:
    violations.append(
        "net test assertion deletion detected across diff "
        f"(removed={removed_test_assertions}, added={added_test_assertions} in "
        f"{', '.join(modified_existing_test_files)})"
    )

if violations:
    print(f"guard-protected-paths: FAILED (ticket={ticket}, base={base}):", file=sys.stderr)
    for v in violations:
        print(f"  - {v}", file=sys.stderr)
    sys.exit(1)

print(f"guard-protected-paths: clean (ticket={ticket}, base={base}, changed={len(changed_files)})")
PY
