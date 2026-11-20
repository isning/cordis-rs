#!/usr/bin/env python3
"""Check the Host jail boundary without building or importing a Host."""

import ctypes
import errno
import os
from pathlib import Path
import runpy
import subprocess
import sys
import tempfile

artifact = runpy.run_path(str(Path(__file__).with_name("t119-artifact.py")))
bind_mount = artifact["bind_mount"]
enter_jail = artifact["enter_jail"]


def probe(root):
    jail = root / "jail"
    jail.mkdir()
    for name in ("artifact", "state"):
        source = root / name
        source.mkdir()
        (source / "probe").write_text("original")
    store = jail / "nix/store"
    store.mkdir(parents=True)
    (store / "probe").write_text("original")
    bind_mount(store, store)
    bind_mount(root / "artifact", jail / "artifact")
    bind_mount(root / "state", jail / "state", readonly=False)

    (jail / "proc").mkdir()
    subprocess.run(["mount", "-t", "proc", "proc", jail / "proc"], check=True)
    enter_jail(jail, "/state")
    status = dict(line.split(":", 1) for line in Path("/proc/self/status").read_text().splitlines())
    for field in ("CapInh", "CapPrm", "CapEff", "CapBnd", "CapAmb"):
        assert int(status[field], 16) == 0, field
    assert status["NoNewPrivs"].strip() == "1"
    libc = ctypes.CDLL(None, use_errno=True)
    # MS_REMOUNT | MS_BIND, deliberately omitting MS_RDONLY.
    assert libc.mount(None, b"/nix/store", None, ctypes.c_ulong(4096 | 32), None) == -1
    assert ctypes.get_errno() == errno.EPERM
    for readonly in (Path("/artifact/probe"), Path("/nix/store/probe")):
        try:
            readonly.write_text("modified")
        except OSError as error:
            assert error.errno == errno.EROFS
        else:
            raise AssertionError("read-only bind accepted a write")
        assert readonly.read_text() == "original"
    Path("probe").write_text("persisted")


if __name__ == "__main__":
    if len(sys.argv) == 2:
        probe(Path(sys.argv[1]))
    else:
        with tempfile.TemporaryDirectory(dir=Path.cwd()) as directory:
            root = Path(directory).resolve()
            subprocess.run(["unshare", "--user", "--map-root-user", "--mount", "--pid", "--fork",
                            sys.executable, __file__, root], check=True)
            assert (root / "state/probe").read_text() == "persisted"
        print("PASS read-only mounts, capability drop, denied remount and durable state")
