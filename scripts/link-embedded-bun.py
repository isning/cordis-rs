"""Relink the Cordis Bun build graph and expose the Node-API ABI to addons."""
import pathlib
import shlex
import subprocess
import sys

build, ninja, output = (pathlib.Path(path).resolve() for path in sys.argv[1:])
target = "bun-profile"


def inspect(tool):
    return subprocess.check_output([ninja, "-t", tool, target], cwd=build, text=True)


query = inspect("query").splitlines()
if len(query) < 2 or query[1].strip() != "input: link":
    sys.exit(f"unexpected Ninja link graph for {target}")
inputs = []
for row in query[2:]:
    if not row.startswith("    ") or row.lstrip().startswith("|"):
        break
    inputs.append(row.strip())

command = shlex.split(inspect("commands").splitlines()[-1])
if len(command) < 4 or command[1] != "@bun-profile.rsp" or command[-2:] != ["-o", target]:
    sys.exit(f"unexpected Ninja link command for {target}")
if not inputs or any(not (build / name).is_file() for name in inputs):
    sys.exit(f"missing Ninja link inputs for {target}")
response = output.with_suffix(".rsp")
response.write_text("\n".join(shlex.quote(name) for name in inputs) + "\n")
exports = output.with_suffix(".map")
exports.write_text("{ global: cordis_bun_probe_module; cordis_bun_domain_*; napi_*; node_api_*; local: *; };\n")
prefixes = ("-Wl,-Map=", "-Wl,--symbol-ordering-file=", "-Wl,--version-script=",
            "-Wl,--export-dynamic-symbol-list=")
skip = {"-fno-pic", "-Wl,-no-pie", "-Wl,--no-eh-frame-hdr"}
flags = [
    flag for flag in command[2:-2] if flag not in skip and not flag.startswith(prefixes)
]
subprocess.run(
    [command[0], "-shared", f"@{response}", *flags, "-Wl,-Bsymbolic", "-Wl,-z,defs", "-Wl,-u,cordis_bun_probe_module",
     f"-Wl,--version-script={exports}", "-o", output],
    cwd=build, check=True,
)
