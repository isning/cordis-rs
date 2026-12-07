#!/usr/bin/env python3
"""Stage and verify the Linux x86_64 Rust DSH deployment artifact."""

import argparse
import ctypes
import hashlib
import http.client
import json
import os
from pathlib import Path
import re
import selectors
import shlex
import socket
import shutil
import stat
import subprocess
import sys
import tarfile
import time
import tomllib

DSH = "fcc0ad462172522aaf5c93a7b2e01f6b9f0b0159"
DSH_TREE = "6cccb3ee8c1501c9d623258a660f7413761dd0f0"
LOCK = "b6f0946199db2661e45ac0ceead23e6ceedf148604b48ea9b05a6287a4094bcd"
PROVENANCE = "ae0ffff397ba38e2696342268c0682bc0eaa0e82f852f2370961cc3829ad0c8f"
CLIENT = "77f94cc53698ab0a47747a344ee98359c2c753c8d857f7cbebc62133a84c8c9e"
GRAPH = "db05fa76177dc06a7c3b4352cc4780aa61bcbc3c80e2f0ab2faaed90db9cf4d6"
RUST = "1.98.1"
RUST_COMMIT = "48a229ceaefd4985c50990b14116b6d856af0985"
V8_ARCHIVE_SHA256 = "8c65c63246328268277bbc87e2a32128dd07f54c6e5438ac68e5b44e0b855a75"
TARGET = "x86_64-unknown-linux-gnu"
HOST = "cordis-rs-dsh-host"
MANIFEST = "manifest.json"
PNPM_STATE = ("node_modules/.modules.yaml", "node_modules/.pnpm-workspace-state-v1.json",
              "node_modules/.pnpm-task-run-state-v1")
PHASE = "arguments"


def phase(name):
    global PHASE
    PHASE = name
    print(name, flush=True)


def check(condition, message):
    if not condition:
        raise ValueError(message)


def run(*args, cwd=None, env=None):
    return subprocess.check_output(args, cwd=cwd, env=env, text=True).strip()


def sha(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def encode(value):
    return (json.dumps(value, indent=2, sort_keys=True) + "\n").encode()


def digest(value):
    return hashlib.sha256(encode(value)).hexdigest()


def git(root, *args):
    return run("git", "--no-optional-locks", "-C", root, *args)


def inventory(root, excluded=()):
    def raise_walk_error(error):
        raise error

    rows = {}
    for directory, dirs, files in os.walk(root, onerror=raise_walk_error):
        for name in sorted(dirs + files):
            path = Path(directory) / name
            key = path.relative_to(root).as_posix()
            if key in excluded:
                if name in dirs:
                    dirs.remove(name)
                continue
            mode = path.lstat().st_mode
            if stat.S_ISLNK(mode):
                target = os.readlink(path)
                destination = Path(os.path.abspath(path.parent / target))
                check(not os.path.isabs(target) and destination.is_relative_to(root),
                      f"external symlink: {key}")
                rows[key] = {"type": "symlink", "target": target}
            elif stat.S_ISDIR(mode):
                rows[key] = {"type": "directory", "mode": "0755"}
            else:
                check(stat.S_ISREG(mode), f"unsupported file type: {key}")
                rows[key] = {"type": "file", "mode": "0755" if mode & 0o111 else "0644",
                             "sha256": sha(path)}
    return rows


def compare(left, right):
    differences = sorted(key for key in left.keys() | right.keys()
                         if left.get(key) != right.get(key))
    check(not differences, f"{len(differences)} differences: {differences[:12]}")


def upstream(roots, provenance, evidence):
    phase("verify-upstream-inputs")
    provenance_bytes = provenance.read_bytes()
    provenance_digest = hashlib.sha256(provenance_bytes).hexdigest()
    check(provenance_digest == PROVENANCE, "unapproved DSH build provenance")
    recipe = json.loads(provenance_bytes)
    command = ["node", "./node_modules/tsx/dist/cli.mjs", "scripts/build.ts",
               "--scope", "artifacts", "--profile", "local"]
    canonical = Path(recipe["buildWorktree"])
    check(recipe["schemaVersion"] == 1 and recipe["buildCommand"] == command
          and recipe["profile"] == "local" and recipe["node"] == "24.22.2"
          and canonical.is_absolute() and canonical not in roots, "invalid fixed-path provenance")
    check(len(set(roots)) == 2 and len(recipe["runs"]) == 2, "two independent inputs required")
    graphs, clients, metadata = [], [], []
    for root, record in zip(roots, recipe["runs"], strict=True):
        phase(f'verify-upstream-{record["run"]}')
        check(not re.search(r"^[a-zS] ", git(root, "ls-files", "-v"), re.M)
              and git(root, "rev-parse", "HEAD") == DSH
              and git(root, "rev-parse", "HEAD^{tree}") == DSH_TREE
              and not git(root, "status", "--porcelain", "--untracked-files=all"),
              "pinned DSH worktree differs")
        check(sha(root / "pnpm-lock.yaml") == LOCK and record["lockSha256"] == LOCK
              and record["sourceRevision"] == DSH and record["sourceTree"] == DSH_TREE
              and record["pnpm"] == "11.28.5", "invalid DSH build coordinates")
        for name, expected in record["logs"].items():
            check(Path(name).name == name and sha(provenance.parent / name) == expected,
                  "DSH build log digest differs")
        check((root / "apps/web/dist/index.html").is_file()
              and (root / "apps/cli/lib/profile-boot.js").is_file(), "DSH outputs missing")
        metadata.append({name: digest(inventory(root / name)) if (root / name).is_dir()
                         else sha(root / name) for name in PNPM_STATE if (root / name).exists()})
        clients.append(inventory(root / "apps/web/dist"))
        graphs.append(inventory(root, (".git", *PNPM_STATE)))
    phase("compare-raw-upstream-products")
    evidence["upstream"] = {
        "commit": DSH, "tree": DSH_TREE, "lockSha256": LOCK,
        "buildProvenanceSha256": provenance_digest, "recipe": recipe,
        "clientInventoriesSha256": [digest(client) for client in clients],
        "deploymentInventoriesSha256": [digest(graph) for graph in graphs],
        "excludedPnpmMetadataSha256": metadata,
    }
    compare(clients[0], clients[1])
    compare(graphs[0], graphs[1])
    check(digest(clients[0]) == CLIENT and digest(graphs[0]) == GRAPH,
          "upstream products differ from reviewed inventories")
    return graphs


def closure(host, node, shell, dsh, graph, libraries, output):
    roots = {str(Path(*path.parts[:4])) for path in (node, shell, *libraries)}
    node_headers = run("readelf", "-lW", node)
    loader = re.search(r"Requesting program interpreter: ([^\]]+)", node_headers)[1]
    env = {"PATH": os.environ["PATH"], "LC_ALL": "C",
           "LD_LIBRARY_PATH": ":".join(map(str, libraries))}
    modules = []
    foreign = []
    for name, row in sorted(graph.items()):
        if row["type"] != "file":
            continue
        path = dsh / name
        with path.open("rb") as stream:
            header = stream.read(20)
        if not header.startswith(b"\x7fELF"):
            continue
        if (header[4:6] != b"\x02\x01" or header[18:20] != b"\x3e\x00"
                or any("musl" in part or part.startswith("android-") for part in Path(name).parts)):
            foreign.append(name)
            continue
        modules.append(path)
    audit = {}
    compatibility = {}
    for binary in (host, node, shell, *modules):
        name = binary.relative_to(dsh.parent).as_posix() if binary.is_relative_to(dsh.parent) else str(binary)
        phase(f"audit-elf:{name}")
        headers = run("readelf", "-lW", binary)
        interpreters = re.findall(r"Requesting program interpreter: ([^\]]+)", headers)
        for interpreter in interpreters:
            if interpreter == "/lib64/ld-linux-x86-64.so.2" and binary.is_relative_to(dsh):
                compatibility[interpreter] = loader
            else:
                check(interpreter.startswith("/nix/store/"), f"unpackaged interpreter: {interpreter}")
                roots.add(str(Path(*Path(interpreter).parts[:4])))
        dynamic = run("readelf", "-dW", binary)
        if "(NEEDED)" not in dynamic:
            audit[name] = []
            continue
        output_text = run(compatibility.get(interpreters[0], interpreters[0]) if interpreters else loader,
                          "--inhibit-cache", "--list", binary, env=env)
        check("not found" not in output_text, "unresolved ELF dependency")
        dependencies = []
        for line in output_text.splitlines():
            if "linux-vdso" in line:
                continue
            match = re.search(r"(/[^\s]+)", line)
            check(match, f"unresolved ELF library: {line}")
            library = Path(match[1]).resolve(strict=True)
            if library.is_relative_to(dsh):
                dependencies.append(library.relative_to(dsh.parent).as_posix())
            else:
                check(str(library).startswith("/nix/store/"), f"unpackaged ELF library: {library}")
                roots.add(str(Path(*library.parts[:4])))
                dependencies.append(str(library))
        audit[name] = sorted(set(dependencies))
    phase("export-runtime-closure")
    requisites = run("nix-store", "--query", "--requisites", *sorted(roots)).splitlines()
    with output.open("xb") as stream:
        subprocess.run(["nix-store", "--export", *requisites], stdout=stream, check=True)
    return requisites, {"nativeDependencies": audit, "foreignElf": foreign, "compatibilityInterpreters": compatibility}


def stage(out, root, graph, source, host, node, shell, libraries, build):
    out.mkdir()
    dsh = out / "dsh"
    shutil.copytree(root, dsh, symlinks=True,
                    ignore=lambda path, _: [".git"] if Path(path) == root else
                    [Path(name).name for name in PNPM_STATE]
                    if Path(path) == root / "node_modules" else [])
    compare(graph, inventory(dsh))
    shutil.copyfile(host, out / HOST)
    (out / HOST).chmod(0o755)
    shutil.copytree(source / "crates/cordis-js-exact-prototype/fixtures/scenarios/t072-profile-mount",
                    out / "profile-mount")
    effects = out / "effect-fixtures"
    effects.mkdir()
    scenarios = source / "crates/cordis-js-exact-prototype/fixtures/scenarios"
    for name in ("promise-effects.mjs", "iterator-effects.mjs"):
        shutil.copyfile(scenarios / name, effects / name)
    launcher = out / "launch"
    library_path = ":".join(map(str, libraries))
    launcher.write_text(f"""#!{shell}
set -eu
root=$(cd -- "${{BASH_SOURCE[0]%/*}}" && pwd -P)
export LD_LIBRARY_PATH={shlex.quote(library_path)}
export CORDIS_T067_DSH_ROOT="$root/dsh"
export CORDIS_DSH_PROFILE_MOUNT="$root/profile-mount"
export CORDIS_DSH_EFFECT_FIXTURE_ROOT="$root/effect-fixtures"
export CORDIS_T067_NODE={shlex.quote(str(node))}
export CORDIS_JS_NODE_EXECUTABLE={shlex.quote(str(node))}
exec "$root/{HOST}" "$@"
""")
    launcher.chmod(0o755)
    runtime, audit = closure(out / HOST, node, shell, dsh, graph, libraries, out / "runtime-store.export")
    (out / "native-audit.json").write_bytes(encode(audit))
    files = inventory(out)
    for name, row in files.items():
        if row["type"] != "symlink":
            (out / name).chmod(int(row["mode"], 8))
    (out / MANIFEST).write_bytes(encode({"schemaVersion": 1, "build": build,
                                        "runtimeStorePaths": sorted(set(runtime)), "files": files}))
    phase("verify-staged-artifact")
    verify(out)


def bind_mount(source, mountpoint, readonly=True):
    if source != mountpoint:
        mountpoint.parent.mkdir(parents=True, exist_ok=True)
        if Path(source).is_dir():
            mountpoint.mkdir()
        else:
            mountpoint.touch()
    subprocess.run(["mount", "--bind", source, mountpoint], check=True)
    if readonly:
        subprocess.run(["mount", "-o", "remount,bind,ro", mountpoint], check=True)


def enter_jail(jail, cwd):
    libc = ctypes.CDLL(None, use_errno=True)
    last_cap = int(Path("/proc/sys/kernel/cap_last_cap").read_text())

    def checked(result):
        if result != 0:
            code = ctypes.get_errno()
            raise OSError(code, os.strerror(code))

    os.chroot(jail)
    os.chdir(cwd)
    # Drop the bounding set while CAP_SETPCAP is still effective.
    for capability in range(last_cap + 1):
        checked(libc.prctl(24, capability, 0, 0, 0))  # PR_CAPBSET_DROP
    checked(libc.prctl(38, 1, 0, 0, 0))  # PR_SET_NO_NEW_PRIVS
    # Linux capability ABI v3 has two words of effective, permitted and
    # inheritable bits. Clearing permitted/inheritable also clears ambient.
    header = (ctypes.c_uint32 * 2)(0x20080522, 0)
    data = (ctypes.c_uint32 * 6)()
    checked(libc.capset(ctypes.byref(header), ctypes.byref(data)))


def mount_artifact(artifact, manifest, state, state_mount):
    check({name for _, name in socket.if_nameindex()} == {"lo"}, "requires a private loopback network")
    jail = state.parent / (state.name + "-root")
    jail.mkdir()
    audit_path = artifact / "native-audit.json"
    audit = json.loads(audit_path.read_bytes()) if audit_path.exists() else {}

    bind_mount(artifact, jail / "artifact")
    bind_mount(state, jail / state_mount.lstrip("/"), readonly=False)
    (jail / "proc").mkdir()
    subprocess.run(["mount", "-t", "proc", "proc", jail / "proc"], check=True)
    phase("import-isolated-runtime-closure")
    with (artifact / "runtime-store.export").open("rb") as stream:
        imported = subprocess.check_output(
            ["nix-store", "--option", "build-users-group", "",
             "--store", f"local?root={jail}", "--import"], stdin=stream, text=True)
    check(sorted(imported.splitlines()) == manifest["runtimeStorePaths"],
          "imported Nix paths differ from artifact manifest")
    bind_mount(jail / "nix/store", jail / "nix/store")
    for device in ("/dev/null", "/dev/urandom", "/dev/random"):
        bind_mount(device, jail / device.lstrip("/"), readonly=False)
    for name, target in audit.get("compatibilityInterpreters", {}).items():
        check(name == "/lib64/ld-linux-x86-64.so.2" and (jail / target.lstrip("/")).is_file(),
              "invalid compatibility interpreter")
        link = jail / name.lstrip("/")
        link.parent.mkdir(exist_ok=True)
        link.symlink_to(target)

    return jail, sorted(imported.splitlines())


def replay(artifact, state, node, script, fixture, trace, report):
    manifest = verify(artifact)
    check(digest(inventory(artifact / "dsh")) == GRAPH, "staged DSH graph differs from reviewed inventory")
    state.mkdir()
    jail, imported = mount_artifact(artifact, manifest, state, str(state))
    launcher = [sys.executable, __file__, "enter", str(jail)]
    version = subprocess.check_output(
        [*launcher, "--embedded-v8-version"], cwd=state, text=True, stderr=subprocess.DEVNULL,
        env={"HOME": str(state), "TMPDIR": str(state), "PATH": "/artifact"}).strip()
    check(re.fullmatch(r"\d+\.\d+\.\d+[^\s]*", version), "invalid embedded V8 version")
    subprocess.run([node, script, fixture, trace, "rust", sys.executable, *launcher[1:]],
                   env={**os.environ, "CORDIS_T117_REPLAY_STATE": str(state)}, check=True)
    check(verify(artifact) == manifest, "artifact changed during replay")
    generations = json.loads(trace.read_bytes())["generations"]
    with report.open("xb") as output:
        output.write(encode({
            "network": "private-loopback", "filesystem": "artifact-and-runtime-closure",
            "manifestSha256": sha(artifact / MANIFEST),
            "hostSha256": sha(artifact / HOST),
            "runtimeClosureSha256": sha(artifact / "runtime-store.export"),
            "importedStorePaths": imported, "v8RuntimeVersion": version,
            "generations": [{"pid": row["pid"], "inventorySha256":
                sha(Path(f"{trace}.inventory-{number}.json"))}
                for number, row in enumerate(generations, 1)],
            "traceSha256": sha(trace), "rowsSha256": sha(Path(f"{trace}.rows.json")),
        }))


def smoke(artifact, state):
    manifest = verify(artifact)
    state.mkdir(parents=True)
    (state / "runtime").mkdir()
    env = {"PATH": "/artifact", "HOME": "/state", "TMPDIR": "/state",
           "DSH_HOME": "/state/home", "CORDIS_T067_RUNTIME_ROOT": "/state/runtime",
           "DSH_TELEMETRY_DISABLED": "1", "DEEPSEEK_API_KEY": "loopback-fixture",
           "CORDIS_T117_ROW_RECEIPT": "/state/host-cleanup.json",
           "DEEPSEEK_BASE_URL": "http://127.0.0.1:1"}
    jail, _ = mount_artifact(artifact, manifest, state, "/state")

    phase("launch-isolated-host")
    # Startup publishes an authenticated URL and raw stderr can contain credentials.
    with subprocess.Popen(
            ["/artifact/launch"], env=env, preexec_fn=lambda: enter_jail(jail, "/state"),
            stdout=subprocess.PIPE, stderr=subprocess.DEVNULL) as child:
        try:
            with selectors.DefaultSelector() as selector:
                selector.register(child.stdout, selectors.EVENT_READ)
                deadline = time.monotonic() + 60
                data, url = b"", None
                while time.monotonic() < deadline:
                    if not selector.select(max(0, deadline - time.monotonic())):
                        break
                    chunk = os.read(child.stdout.fileno(), 4096)
                    if not chunk:
                        break
                    data = (data + chunk)[-8192:]
                    url = re.search(
                        rb"^cordis dsh ready: http://127\.0\.0\.1:(\d+)(/\?token=[A-Za-z0-9_-]+)\r?\n",
                        data, re.MULTILINE)
                    if url:
                        break
            if not url:
                raise ValueError("Host did not publish a loopback Web endpoint")
            connection = http.client.HTTPConnection("127.0.0.1", int(url[1]), timeout=10)
            try:
                connection.request("GET", url[2].decode())
                response = connection.getresponse()
                cookies = [value.split(";", 1)[0] for name, value in response.getheaders()
                           if name.lower() == "set-cookie"]
                check(response.status == 303 and cookies, "invalid launch token exchange")
                response.read()
                connection.request("GET", "/", headers={"Cookie": "; ".join(cookies)})
                response = connection.getresponse()
                check(response.status == 200 and response.read(1), "invalid Web root response")
            except (OSError, http.client.HTTPException):
                raise ValueError("Web root request failed") from None
            finally:
                connection.close()
        finally:
            child.terminate()
            try:
                child.wait(timeout=35)
            except subprocess.TimeoutExpired:
                child.kill()
                child.wait()
                raise ValueError("Host shutdown timed out") from None
        if child.returncode != 0:
            raise ValueError(f"Host shutdown failed ({child.returncode})")
    cleanup = json.loads((state / "host-cleanup.json").read_bytes())
    check(cleanup.get("pid") == child.pid, "cleanup receipt came from another Host process")
    ledger = cleanup["preDropDomainLedger"]
    schema = Path(__file__).resolve().parents[1] / (
        "crates/cordis-js-exact-prototype/scripts/t082-terminal-ledger.json")
    check(isinstance(ledger, dict) and set(ledger) == set(json.loads(schema.read_bytes()))
          and all(type(count) is int and count == 0 for count in ledger.values()),
          "Host pre-drop Domain ledger did not settle")
    print(f"Authenticated Web root HTTP 200, Host exit 0, {len(ledger)} zero terminal counters")


def verify(root):
    manifest = json.loads((root / MANIFEST).read_bytes())
    check(manifest["schemaVersion"] == 1, "unsupported artifact manifest")
    compare(manifest["files"], inventory(root, (MANIFEST,)))
    for name, row in manifest["files"].items():
        if "mode" in row:
            check(stat.S_IMODE((root / name).stat().st_mode) == int(row["mode"], 8),
                  f"mode differs: {name}")
    return manifest


def embedded_extensions(lock, cargo_home, output):
    """Use the exact locked archives and change only file-source representation."""
    edits = {
        ("deno_core", "0.413.0"): (
            "extensions.rs",
            '$crate::ExtensionFileSource::loaded_during_snapshot($specifier, concat!($dir, "/", $file))',
            '$crate::ExtensionFileSource::loaded_from_memory_during_snapshot($specifier, '
            '$crate::ascii_str_include!(concat!($dir, "/", $file)))',
        ),
        ("deno_runtime", "0.268.0"): (
            "shared.rs",
            'ExtensionFileSource::loaded_during_snapshot(\n'
            '        "ext:runtime_main/js/99_main.js",\n'
            '        concat!(env!("CARGO_MANIFEST_DIR"), "/js/99_main.js"),',
            'ExtensionFileSource::loaded_from_memory_during_snapshot(\n'
            '        "ext:runtime_main/js/99_main.js",\n'
            '        deno_core::ascii_str_include!("js/99_main.js"),',
        ),
    }
    packages = tomllib.loads(lock.read_text())["package"]
    paths, inputs = [], {}
    for (name, version), (filename, original, embedded) in edits.items():
        package, = (row for row in packages if (row["name"], row["version"]) == (name, version)
                    and row.get("source") == "registry+https://github.com/rust-lang/crates.io-index")
        crate = f"{name}-{version}"
        archives = sorted((cargo_home / "registry" / "cache").glob(f"*/{crate}.crate"))
        archive = next((path for path in archives if sha(path) == package["checksum"]), None)
        check(archive is not None, f"missing lockfile-verified archive: {crate}")
        with tarfile.open(archive) as stream:
            check(all(Path(member.name).parts[:1] == (crate,) for member in stream.getmembers()),
                  f"unexpected archive contents: {crate}")
            stream.extractall(output, filter="data")
        path = output / crate / filename
        contents = path.read_text()
        check(contents.count(original) == 1, f"unexpected source declaration: {crate}/{filename}")
        path.write_text(contents.replace(original, embedded))
        paths.append(str(path.parent))
        inputs[crate] = {"archiveSha256": package["checksum"], "modifiedFile": filename,
                         "modifiedSha256": sha(path)}
    return paths, inputs


def verify_candidate_source(source, revision, tree):
    check(re.fullmatch(r"[0-9a-f]{40}", revision)
          and git(source, "rev-parse", "HEAD") == revision
          and git(source, "rev-parse", "HEAD^{tree}") == tree,
          "Rust source revision or committed tree differs from the approved candidate")
    ignored = git(source, "ls-files", "--others", "--ignored", "--exclude-standard", "--",
                  ".", ":(exclude)target")
    check(not ignored, "ignored files present in Rust source")
    check(git(source, "write-tree") == tree
          and not re.search(r"^[a-zS] ", git(source, "ls-files", "-v"), re.M)
          and not git(source, "diff-files", "--name-only", "--ignore-submodules=none")
          and not git(source, "ls-files", "--others", "--exclude-standard"),
          "Rust source differs from the expected staged tree")
    return {
        "revision": revision,
        "buildTree": tree,
        "cargoLockSha256": sha(source / "Cargo.lock"),
    }


def build_host(args, evidence):
    source, slot = args.source, args.work / "build-slot"
    intermediate = args.work / "intermediate-slot"
    phase("verify-rust-inputs")
    overrides = sorted(key for key in os.environ if key.startswith(
        ("RUSTC", "RUSTFLAGS", "RUSTUP_TOOLCHAIN", "CARGO_BUILD_", "CARGO_TARGET_",
         "CARGO_ENCODED_", "CARGO_PROFILE_", "CARGO_INCREMENTAL", "CARGO_OVERSTAY",
         "LD_PRELOAD", "LD_LIBRARY_PATH", "V8_FROM_SOURCE", "RUSTY_V8", "GIT_INDEX_FILE")))
    check(not overrides, f"disallowed build overrides: {', '.join(overrides)}")
    evidence["source"] = verify_candidate_source(source, args.revision, args.tree)
    cargo_home = Path(os.environ.get("CARGO_HOME", Path.home() / ".cargo"))
    for directory in (cargo_home, *(parent / ".cargo" for parent in (source, *source.parents))):
        check(not any((directory / name).exists() for name in ("config", "config.toml")),
              f"ambient Cargo configuration: {directory}")
    args.node = args.node.resolve(strict=True)
    args.shell = args.shell.resolve(strict=True)
    args.cxx = args.cxx.resolve(strict=True)
    check(all(str(path).startswith("/nix/store/") for path in (args.node, args.shell, args.cxx)),
          "runtime tools must come from the Nix store")
    check(run(args.node, "--version") == "v24.22.2", "unexpected Node version")
    env = {**os.environ, "CARGO_INCREMENTAL": "0", "LC_ALL": "C", "TZ": "UTC",
           "CORDIS_DSH_CXX_RUNTIME_LIB": str(args.cxx)}
    clang = args.libclang.resolve(strict=True)
    check((clang / "libclang.so").is_file(), "libclang directory lacks libclang.so")
    env["LIBCLANG_PATH"] = str(clang)
    rustc = run("rustc", "-vV", cwd=source, env=env)
    cargo = run("cargo", "-V", cwd=source, env=env)
    check({f"release: {RUST}", f"host: {TARGET}", f"commit-hash: {RUST_COMMIT}"}.issubset(rustc.splitlines())
          and cargo.split()[:2] == ["cargo", RUST], f"requires native Rust and Cargo {RUST}")
    check(f'channel = "{RUST}"' in (source / "rust-toolchain.toml").read_text().splitlines(),
          "canonical Rust pin differs")
    phase("verify-v8-archive")
    archive = args.v8_archive.resolve(strict=True)
    check(sha(archive) == V8_ARCHIVE_SHA256, "V8 static archive digest differs")
    env["RUSTY_V8_ARCHIVE"] = str(archive)
    phase("prepare-embedded-deno-extensions")
    deno_paths, embedded = embedded_extensions(
        source / "Cargo.lock", cargo_home, args.work / "deno-sources")
    env["CARGO_BUILD_BUILD_DIR"] = str(intermediate)
    command = ["cargo", "--config", f"paths={json.dumps(deno_paths)}", "build",
               "--locked", "--offline", "--release", "--target-dir", str(slot),
               "--target", TARGET, "-j", str(args.jobs), "-p",
               "cordis-js-exact-prototype", "--features", "dsh-host", "--bin", HOST]
    build = {"source": evidence["source"], "upstream": {key: evidence["upstream"][key] for key in
                          ("commit", "tree", "lockSha256")}, "command": command,
             "embeddedDenoExtensions": embedded, "v8ArchiveSha256": V8_ARCHIVE_SHA256,
             "sourceDirectory": str(source), "intermediateDirectory": str(intermediate), "rustc": rustc,
             "cargo": cargo, "node": str(args.node),
             "cc": run("cc", "--version", cwd=source, env=env).splitlines()[0],
             "cxxRuntime": str(args.cxx), "libclang": str(clang), "upstreamFixedBuildPath":
             evidence["upstream"]["recipe"]["buildWorktree"]}
    hosts = []
    for number in (1, 2):
        phase(f"build-release-{number}")
        check(not slot.exists() and not intermediate.exists(), "build and target slots must be fresh")
        with (args.work / f"build-{number}.log").open("xb") as log:
            completed = subprocess.run(command, cwd=source, env=env, stdout=log, stderr=log)
        evidence.setdefault("buildAttempts", []).append({
            "targetDirectory": slot.name, "log": f"build-{number}.log",
            "logSha256": sha(args.work / f"build-{number}.log"), "exitCode": completed.returncode,
        })
        completed.check_returncode()
        check(verify_candidate_source(source, args.revision, args.tree) == evidence["source"],
              "Rust source changed during release build")
        saved = args.work / f"build-{number}"
        slot.rename(saved)
        if intermediate.exists():
            intermediate.rename(args.work / f"intermediate-{number}")
        hosts.append(saved / TARGET / "release" / HOST)
        evidence.setdefault("hostSha256", []).append(sha(hosts[-1]))
    phase("compare-raw-release-hosts")
    check(len(set(evidence["hostSha256"])) == 1, "release Host bytes differ")
    check(sha(archive) == V8_ARCHIVE_SHA256, "V8 static archive changed during release builds")
    return hosts, build


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    for command in ("upstream", "build"):
        options = commands.add_parser(command)
        options.add_argument("--work", type=Path, required=True)
        options.add_argument("--provenance", type=Path, required=True)
        options.add_argument("--dsh", type=Path, nargs=2, required=True)
        if command == "build":
            for name in ("source", "node", "shell", "cxx", "libclang", "v8-archive"):
                options.add_argument(f"--{name}", type=Path, required=True)
            options.add_argument("--tree", required=True)
            options.add_argument("--revision", required=True)
            options.add_argument("--runtime-lib", type=Path, action="append", default=[])
            options.add_argument("--jobs", type=int, default=8)
    smoke_command = commands.add_parser("smoke")
    smoke_command.add_argument("artifact", type=Path)
    smoke_command.add_argument("state", type=Path)
    commands.add_parser("verify").add_argument("artifact", type=Path)
    replay_command = commands.add_parser("replay")
    for name in ("artifact", "state", "node", "script", "fixture", "trace", "report"):
        replay_command.add_argument(name, type=Path)
    enter = commands.add_parser("enter")
    enter.add_argument("jail", type=Path)
    enter.add_argument("--embedded-v8-version", action="store_true")
    args = parser.parse_args()
    if args.command == "enter":
        enter_jail(args.jail, os.getcwd())
        argv = ["/artifact/launch"]
        if args.embedded_v8_version:
            argv.append("--embedded-v8-version")
        os.execve(argv[0], argv, os.environ)
    if args.command == "replay":
        phase("replay-staged-artifact")
        replay(args.artifact, args.state, args.node, args.script, args.fixture, args.trace, args.report)
        return
    if args.command == "smoke":
        phase("smoke-staged-artifact")
        smoke(args.artifact.resolve(strict=True), args.state.resolve())
        return
    if args.command == "verify":
        phase("verify-artifact-manifest")
        verify(args.artifact.resolve())
        return
    args.work = args.work.resolve()
    args.work.mkdir(parents=True, exist_ok=False)
    evidence = {"schemaVersion": 1, "ticket": "T119", "ticketReceipt": "pending"}
    try:
        phase("resolve-inputs")
        roots = [path.resolve(strict=True) for path in args.dsh]
        graphs = upstream(roots, args.provenance.resolve(), evidence)
        if args.command == "build":
            args.source = args.source.resolve(strict=True)
            hosts, build = build_host(args, evidence)
            libraries = [args.cxx, *(path.resolve(strict=True) for path in args.runtime_lib)]
            check(all(path.is_dir() and str(path).startswith("/nix/store/") for path in libraries),
                  "runtime library directories must come from the Nix store")
            manifests = []
            evidence["artifacts"] = []
            for number, (root, graph, host) in enumerate(zip(roots, graphs, hosts, strict=True), 1):
                phase(f"stage-artifact-{number}")
                output = args.work / f"artifact-{number}"
                stage(output, root, graph, args.source, host, args.node, args.shell, libraries, build)
                manifests.append(sha(output / MANIFEST))
                evidence["artifacts"].append({
                    "directory": output.name,
                    "manifestSha256": manifests[-1],
                    "runtimeExportSha256": sha(output / "runtime-store.export"),
                    "nativeAuditSha256": sha(output / "native-audit.json"),
                    "buildLogSha256": sha(args.work / f"build-{number}.log"),
                })
            evidence["artifactManifestSha256"] = manifests
            phase("compare-artifact-manifests")
            check(len(set(manifests)) == 1, "artifact manifests differ")
            for number in (1, 2):
                phase(f"smoke-staged-artifact-{number}")
                output = args.work / f"artifact-{number}"
                with (args.work / f"smoke-{number}.log").open("xb") as log:
                    completed = subprocess.run(
                        ["unshare", "--user", "--map-root-user", "--mount", "--net",
                         "--pid", "--fork", "sh", "-c", 'ip link set lo up && exec "$@"',
                         "t119-smoke", sys.executable, __file__, "smoke", output,
                         args.work / f"smoke-state-{number}"], stdout=log, stderr=log)
                evidence["artifacts"][number - 1]["smokeLogSha256"] = sha(args.work / f"smoke-{number}.log")
                completed.check_returncode()
                cleanup = args.work / f"smoke-state-{number}" / "host-cleanup.json"
                evidence["artifacts"][number - 1]["cleanupSha256"] = sha(cleanup)
                phase(f"verify-after-smoke-{number}")
                verify(output)
                check(sha(output / MANIFEST) == manifests[number - 1],
                      "manifest changed during smoke")
                evidence["artifacts"][number - 1]["smoke"] = {
                    "tokenExchange": 303, "authenticatedWebRoot": 200, "shutdown": 0,
                    "network": "private-loopback", "filesystem": "artifact-and-runtime-closure",
                }
            check(verify_candidate_source(args.source, args.revision, args.tree) == evidence["source"],
                  "Rust source changed during artifact staging or smoke")
            phase("complete-release-artifacts")
        else:
            phase("complete-upstream-comparison")
        evidence.update(status="pass", phase=PHASE)
    except (Exception, KeyboardInterrupt) as error:
        evidence.update(status="interrupted" if isinstance(error, KeyboardInterrupt) else "fail",
                        phase=PHASE, error=str(error))
        raise
    finally:
        (args.work / "result.json").write_bytes(encode(evidence))


if __name__ == "__main__":
    try:
        main()
    except (Exception, KeyboardInterrupt) as error:
        sys.exit(f"{PHASE}: {error}")
