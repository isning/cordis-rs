#!/usr/bin/env bash
# verus-gate: pure-core formal specification & proof verification gate.
#
# Enforces:
# 1. Zero `vstd` or Verus crates in any production Cargo.toml manifest.
# 2. Every target registered in `ci/verus-verified-targets.toml` must:
#    - reside in an existing `crates/*/src/**/*.rs` file inside a `verus!` /
#      `#[cfg(verus)]` proof block;
#    - prove a biconditional (`<==>`, iff) postcondition in its `ensures` clause
#      (rejecting one-way `==>` postconditions and unverified
#      `#[verifier::external_body]` / `assume(false)` / `admit()` self-assumptions);
#    - carry a production-`rustc` Table-Driven spec-anchor table with >= 10 rows
#      outside `#[cfg(verus)]`;
#    - pass `${VERUS_BIN:-verus}` verification with zero errors.
#
# Usage: ci/verus-gate.sh [--ledger <path>] [--static-only]
set -euo pipefail

cd "$(dirname "$0")/.."
repo_root="$PWD"
ledger_path="ci/verus-verified-targets.toml"
static_only=0

while [ $# -gt 0 ]; do
  case "$1" in
    --ledger)
      ledger_path="${2:?missing value for --ledger}"
      shift 2
      ;;
    --static-only)
      static_only=1
      shift
      ;;
    *)
      printf 'verus-gate: unknown argument: %s\n' "$1" >&2
      exit 2
      ;;
  esac
done

python3 - "$repo_root" "$ledger_path" "$static_only" <<'PY'
import glob
import os
import re
import shutil
import subprocess
import sys
import tomllib

repo_root, ledger_path, static_only_arg = sys.argv[1], sys.argv[2], (sys.argv[3] == "1")
verus_bin = os.environ.get("VERUS_BIN", "verus") or "verus"
os.chdir(repo_root)

violations: list[str] = []
pending_verus_runs: dict[tuple[str, tuple[str, ...]], list[tuple[str, str]]] = {}

# 1. Production Cargo.toml manifests must contain zero `vstd` / `builtin_macros` deps.
manifests = ["Cargo.toml"] + sorted(
    glob.glob("crates/*/Cargo.toml") + glob.glob("examples/*/Cargo.toml")
)
forbidden_dep_keys = {"vstd", "verus_builtin", "verus_builtin_macros", "verus_state_machines_macros"}

for mf in manifests:
    data = tomllib.loads(open(mf, "r", encoding="utf-8").read())
    sections = [
        data.get("dependencies", {}),
        data.get("dev-dependencies", {}),
        data.get("build-dependencies", {}),
        data.get("workspace", {}).get("dependencies", {}),
    ]
    for tgt_cfg in data.get("target", {}).values():
        if isinstance(tgt_cfg, dict):
            sections.extend(
                [
                    tgt_cfg.get("dependencies", {}),
                    tgt_cfg.get("dev-dependencies", {}),
                    tgt_cfg.get("build-dependencies", {}),
                ]
            )
    for sec in sections:
        if isinstance(sec, dict):
            hit = forbidden_dep_keys.intersection(sec.keys())
            if hit:
                violations.append(
                    f"{mf}: forbidden Verus dependency {sorted(hit)} in production Cargo.toml"
                )

if not os.path.exists(ledger_path):
    print(f"verus-gate: missing ledger `{ledger_path}`", file=sys.stderr)
    sys.exit(1)

ledger = tomllib.loads(open(ledger_path, "r", encoding="utf-8").read())
if ledger.get("schema_version") != 1:
    violations.append(f"{ledger_path}: unsupported schema_version {ledger.get('schema_version')!r}")

targets = ledger.get("targets")
if not isinstance(targets, list):
    violations.append(f"{ledger_path}: `targets` must be a list")
    targets = []

required_fields = (
    "crate",
    "source_file",
    "symbol",
    "spec_anchor_test_file",
    "spec_anchor_table",
)

verus_bin = os.environ.get("VERUS_BIN", "verus")

for idx, entry in enumerate(targets):
    label = f"targets[{idx}]"
    if not isinstance(entry, dict):
        violations.append(f"{ledger_path} {label}: entry must be a table")
        continue
    missing = [k for k in required_fields if not entry.get(k)]
    if missing:
        violations.append(f"{ledger_path} {label}: missing required fields {missing}")
        continue

    src_file = entry["source_file"]
    symbol = entry["symbol"]
    fn_short = symbol.split("::")[-1]
    anchor_file = entry["spec_anchor_test_file"]
    anchor_table = entry["spec_anchor_table"]
    min_rows = int(entry.get("min_anchor_rows", 10))
    if min_rows < 10:
        violations.append(f"{label} ({symbol}): min_anchor_rows ({min_rows}) cannot be < 10")

    if not os.path.exists(src_file):
        violations.append(f"{label} ({symbol}): source_file `{src_file}` does not exist")
        continue
    src_txt = open(src_file, "r", encoding="utf-8").read()

    if "verus!" not in src_txt and "cfg(verus)" not in src_txt:
        violations.append(
            f"{src_file} ({symbol}): missing `#[cfg(verus)]` / `verus!` formal proof block"
        )
        continue

    # Locate the verified function definition and extract its signature + spec header
    # up to the opening body `{` that follows `ensures`.
    fn_pat = re.compile(
        rf"(?P<attrs>(?:#\[[^\]]*\]\s*)*)"
        rf"(?:pub(?:\([^)]*\))?\s+)?(?:proof\s+|exec\s+)?fn\s+{re.escape(fn_short)}\b"
        rf"(?P<header>[\s\S]*?)\{{",
        re.MULTILINE,
    )
    matches = list(fn_pat.finditer(src_txt))
    verus_match = None
    for m in matches:
        if "ensures" in m.group("header"):
            verus_match = m
            break

    if verus_match is None:
        violations.append(
            f"{src_file} ({symbol}): no Verus function `{fn_short}` with an `ensures` clause found"
        )
    else:
        attrs = verus_match.group("attrs")
        header = verus_match.group("header")
        # Extract matching function body to scan for admit() / assume(false).
        brace_start = verus_match.end() - 1
        depth = 0
        body_end = len(src_txt)
        for pos in range(brace_start, len(src_txt)):
            ch = src_txt[pos]
            if ch == "{":
                depth += 1
            elif ch == "}":
                depth -= 1
                if depth == 0:
                    body_end = pos + 1
                    break
        body_txt = src_txt[brace_start:body_end]

        if "external_body" in attrs or "external" in attrs:
            violations.append(
                f"{src_file} ({symbol}): verified target cannot carry `#[verifier::external_body]` self-assumption"
            )
        if re.search(r"\badmit\s*\(|\bassume\s*\(\s*false\s*\)", body_txt):
            violations.append(
                f"{src_file} ({symbol}): proof body contains forbidden `admit()` or `assume(false)`"
            )
        ensures_part = header.split("ensures", 1)[1]
        if "<==>" not in ensures_part:
            violations.append(
                f"{src_file} ({symbol}): `ensures` must prove a biconditional `<==>` (iff) postcondition; one-way `==>` is insufficient for formal specification exemption"
            )

    # Validate production-rustc spec-anchor table (>= min_rows named-struct rows).
    if not os.path.exists(anchor_file):
        violations.append(
            f"{label} ({symbol}): spec_anchor_test_file `{anchor_file}` does not exist"
        )
    else:
        anchor_txt = open(anchor_file, "r", encoding="utf-8").read()
        tbl_pat = re.compile(
            rf"\b(?:const|static)\s+{re.escape(anchor_table)}\b[^=]*=\s*&?\[(?P<body>[\s\S]*?)\]\s*;",
            re.MULTILINE,
        )
        tm = tbl_pat.search(anchor_txt)
        if tm is None:
            violations.append(
                f"{anchor_file} ({symbol}): missing spec-anchor table `{anchor_table}`"
            )
        else:
            # Ensure the anchor table is not gated under #[cfg(verus)]
            prefix = anchor_txt[max(0, tm.start() - 200) : tm.start()]
            if re.search(r"#\s*\[\s*cfg\s*\(\s*verus\s*\)\s*\]\s*$", prefix.strip()):
                violations.append(
                    f"{anchor_file} ({anchor_table}): spec-anchor table must compile under production `rustc`, not `#[cfg(verus)]`"
                )
            row_count = len(re.findall(r"\bname\s*:", tm.group("body")))
            if row_count < min_rows:
                violations.append(
                    f"{anchor_file} ({anchor_table}): spec-anchor table has {row_count} rows, requires >= {min_rows}"
                )

    if not static_only_arg:
        verus_args = tuple(entry.get("verus_args", ["--crate-type=lib", "--cfg", "verus", src_file]))
        pending_verus_runs.setdefault((src_file, verus_args), []).append((label, symbol))

if not static_only_arg and pending_verus_runs:
    resolved_verus = shutil.which(verus_bin) if "/" not in verus_bin else (
        verus_bin if os.path.exists(verus_bin) else None
    )
    if resolved_verus is None:
        for (src_file, _), items in pending_verus_runs.items():
            for label, symbol in items:
                violations.append(
                    f"{label} ({symbol}): Verus verifier binary `{verus_bin}` not found in PATH"
                )
    else:
        for (src_file, verus_args), items in pending_verus_runs.items():
            res = subprocess.run(
                [resolved_verus, *verus_args],
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                text=True,
            )
            if res.returncode != 0:
                syms = ", ".join(sym for _, sym in items)
                violations.append(
                    f"{src_file} ({syms}): Verus verification failed (exit {res.returncode}):\n{res.stdout.strip()}"
                )

if violations:
    print(f"verus-gate: FAILED ({len(violations)} violation(s)):", file=sys.stderr)
    for v in violations:
        print(f"  - {v}", file=sys.stderr)
    sys.exit(1)

mode_note = "static contract" if static_only_arg else f"{len(pending_verus_runs)} deduplicated Verus run(s)"
print(
    f"verus-gate: clean ({len(targets)} verified formal target(s), {mode_note}; 0 vstd deps across {len(manifests)} manifests)"
)
PY
