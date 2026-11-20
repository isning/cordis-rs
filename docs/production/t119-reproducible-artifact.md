# T119 reproducible Rust DSH artifact

The deployment payload contains the locked Linux x86_64 release Host, the
original DSH Web distribution and plugin graph, the Host's compiled profile
mount package, a launcher and the Nix runtime export. Each artifact directory
has a version 1 manifest with the SHA-256 of every regular payload file and
the executable mode, directory mode or relative symlink target for each entry.
Use its SHA-256 from the run result as the manifest's integrity anchor.

## Inputs and build

Use a staged Git source tree reconstructed from base
`2a5b24400d073cf65e801f237fe64ed69ce3aa45` and the approved T119 canonical integration patch.
The pipeline checks the patch digest and reconstructs the integrated tree
`259569975f0231b4065c02f5fb68fc6bb089dae0` by reversing the optional T119
increment in a temporary index. The build requires native Rust and Cargo 1.98.1. Select both on PATH. It rejects ambient Cargo configuration and compiler overrides. Pass `--libclang` a Nix libclang
library directory built against the same glibc as the Rust build scripts. Preserve the same toolchain, linker, loaded
Nix build environment, Cargo cache, absolute source directory and build-slot
path for another comparison. Do not set ambient Cargo or rustc overrides.

Use the two preserved DSH worktrees and their reviewed `build-provenance.json`.
The verifier pins the provenance digest, which binds the fixed path, Nixpkgs
revision and all six install, build and generation log hashes. It also pins
the raw Web and full deployment inventories, including ignored build products.
The upstream recipe uses commit `fcc0ad462172522aaf5c93a7b2e01f6b9f0b0159`,
Node 24.22.2 and pnpm 11.28.5 from Nixpkgs revision
`5d2b81a7a3be3e2f832879028e4d60abbf58e9a0`. At the exact absolute
`buildWorktree` path in the provenance, prepare each clean checkout with
`corepack pnpm install --frozen-lockfile` and run:

```sh
node ./node_modules/tsx/dist/cli.mjs scripts/build.ts --scope artifacts --profile local
```

Move the first checkout away before creating the second fresh checkout at the
same path. Keep separate build logs and worktrees. The fixed path matters
because CSS IDs depend on the upstream build path. The pipeline compares the
raw Web files and raw original plugin files. It records the two pnpm install
metadata digests separately. The deployment omits `.git` and
`node_modules/.modules.yaml`, `node_modules/.pnpm-workspace-state-v1.json`
and `node_modules/.pnpm-task-run-state-v1/`, which pnpm uses for install
and task state.

```sh
python3 scripts/t119-artifact.py upstream --work "$input_check" \
  --dsh "$dsh_first" "$dsh_second" --provenance "$build_provenance"

python3 scripts/t119-artifact.py build --work "$output" \
  --source "$staged_source" --tree "$staged_tree" --patch "$integrated_patch" \
  --increment "$t119_patch" --dsh "$dsh_first" "$dsh_second" \
  --provenance "$build_provenance" --node "$node" --shell "$bash" \
  --cxx "$nix_libstdcxx_directory" --libclang "$nix_libclang_directory" \
  --v8-archive "$verified_v8_archive" \
  --runtime-lib "$libx11" --runtime-lib "$libxcb" \
  --runtime-lib "$libxi" --runtime-lib "$libxkbcommon"

python3 scripts/t119-artifact.py verify "$output/artifact-1"
```

Supply a fresh output path under the checkout's ignored `target/` directory.
Both Cargo invocations use fresh target and intermediate directories at the
same absolute paths. Cargo runs offline with its lockfile. `result.json`
records the terminal phase, both attempts, raw Host digests, and an index of
the manifest, runtime export, native audit and build and smoke logs.

T117 consumes this same-tree paired build result from `$output`. Build from
the final integration commit with a clean index and supply the Git delta
from the documented integrated tree as `--increment`. Use Node 24.21.0
for the official replay driver only.

```sh
build_result_sha256=$(sha256sum "$output/result.json" | cut -d ' ' -f 1)
node scripts/verify-t117.mjs "$official_dsh_fixture" "$official_oracle" \
  "$verified_v8_archive" "$output" "$build_result_sha256" "${conformance_args[@]}"
node scripts/validate-ticket-evidence.mjs T117 target/production/T117/receipt.json
```

The T117 run retains a verified copy of `artifact-1`. Both Rust generations
launch through its launcher in a chroot with a read-only artifact mount and
a read-only Nix store imported from that artifact's export. The launcher drops
all Linux capabilities before executing the Host. Both generations share a fresh writable
profile directory and a private loopback network with the replay driver.
The T119 runtime Node comes from the artifact's store closure. The
`result.json` input is produced by the build command before T119 ticket
validation.

The native audit scans regular files by ELF header. It resolves Linux x86_64
objects with the intended glibc loader and records packaged libraries and Nix
store dependencies separately. Foreign architecture, Android and musl ELF
objects remain in the raw graph and are listed separately. X11, XCB, Xi and
xkbcommon supply dependencies used by the CUA desktop and Pi TUI modules.
The audit also records the compatibility loader path required by the packaged
Claude and jscpd executables.

The smoke imports the runtime export into an independent Nix store under a
fresh chroot. It launches the real artifact read-only with fresh profile and
runtime state on private loopback, exchanges its launch token, requests the
authenticated Web root and checks clean shutdown. This exercises Web startup
and shutdown. The ELF audit is a dependency-resolution check for the broader
graph. The smoke has no model service, display server or external network.
Run `python3 scripts/test-t119-isolation.py` to exercise the read-only mounts,
denied remount, capability drop and writable profile without building the Host.

The build verifies the `deno_core` and `deno_runtime` crate archives against
`Cargo.lock` and applies two Cargo path overrides for the artifact build. This
embeds the exact upstream bytes for all file-backed regular and lazy Deno
extension macro entries and the runtime's explicit `js/99_main.js` entry.
Inline extension sources already reside in memory. The manifest records the
two archive hashes and the hashes of the Rust files that change how Deno
stores those sources. Extension specifiers and the pinned upstream graph are
preserved. The launcher points the Host at the two existing Effect cleanup
fixtures copied into the payload. The smoke also checks the Host's zero-valued pre-drop Domain ledger.

The ticket validator requires the actual plan-owned T117 and T118 receipts.
It validates each through its own ticket entrypoint and checks that each
receipt describes the same source tree. Use
`CORDIS_T118_APPROVED_T117_SHA256`, `CORDIS_T119_APPROVED_T118_SHA256` and
`CORDIS_T119_APPROVED_RESULT_SHA256` to supply independently approved hashes.
T118 also requires its DSH fixture and oracle directories. The T119 receipt
references `target/production/T119/run/result.json` by `resultSha256` and
carries the two approved dependency digests under `dependencies`. A passing
run requires two matching artifacts, runtime exports, canonical compiler
metadata, and both isolated smoke results. The build tool emits local evidence.
