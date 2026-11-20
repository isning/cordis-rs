# T115 release matrix evidence

The versioned T115 record in [the dependency plan](dependency-plan.json) owns
the three #226 assertions and names T114 as its prerequisite. T120 requires a
fresh T115 receipt for the exact checked-out candidate commit and tree. The
replay extracts the commit and verifies every tracked entry, including blob
bytes, executable bits and symlink targets. The verifier repeats this source
check for the independent replay lanes. The reviewed historical T114 receipt,
matrix and D14 evidence remain pinned by digest.
The reviewed D14 run on `4a3280e9984999c1fa13898861c49af570221859` had one
cold metadata difference, in the Wasmtime prototype, and matching cold-to-warm
bytes. Its reviewed cache result is recorded separately from the fresh Host
release and package byte comparisons.

The platform manifest declares Linux x86_64 GNU for `js-minimal-exact`,
`js-dsh-web-t059` and `native-rust`. T114 owns their exact conformance evidence.
The T115 verifier records the following build evidence for this platform.

| Lane | Evidence |
| --- | --- |
| Host release | The approved same-tree T119 build result supplies both locked, offline canonical Host builds. T115 checks the source and command in each manifest, both build logs, and the raw and staged ELF digests. The T119 run can supply this evidence before a T119 ticket receipt exists. |
| Native packaging | Two fresh Cargo package runs with a traced invocation and successful verification for each of the four native crates. The four raw release archives are compared independently. |
| D14 cold and warm checks | The all-target workspace check records two cold artifact inventories and a warm inventory. Cold byte differences are recorded. The warm run must report fresh Cargo units and preserve the second cold inventory. |
| D14 compile floors | Native release crates, package and experimental foreign executor on 1.88.0. All-target prototype workspace with `dsh-host` on 1.97.0. |

Host equality is scoped to the fixed build inputs and paths. Deployable DSH
payload reproducibility, runtime export and smoke belong to the deployment
lanes. T115 uses the conformance platform manifest for its coverage. Cross-OS,
cross-architecture and cross-path reproducibility, Rust-floor runtime and UI
behavior, and dependency-cache bytes remain unverified.

Use a writable, initialized offline Cargo cache, the canonical Rust and Cargo
1.98.1 bin directory, both complete D14 toolchains, a compatible libclang,
and the reviewed V8 archive
(`f48762ca10d1f1fc605a441c5ae430ec8ce1e9e80f14d78fbc42cb878c30b476`).
The replay script reads these inputs and writes build outputs below `target/`.
It disables Cargo compiler wrappers and incremental compilation. It accepts
`check`, `msrv`, `package` or `all`. Each phase records its command and hashes its
completed logs. Use an unused absolute directory for every invocation.

```sh
candidate=$(git rev-parse HEAD)
run="$PWD/target/t115-run"
T115_RUN="$run" T115_CANDIDATE="$candidate" \
T115_CANONICAL_BIN="$rust_1_98_1_bin" \
T115_NATIVE_BIN="$rust_1_88_0_bin" \
T115_PROTOTYPE_BIN="$rust_1_97_0_bin" \
CARGO_HOME="$writable_offline_cache" LIBCLANG_PATH="$libclang" \
RUSTY_V8_ARCHIVE="$reviewed_v8_archive" \
bash scripts/replay-t115.sh all

export CORDIS_T119_APPROVED_RESULT_SHA256="$approved_t119_result_sha256"
node scripts/verify-t115.mjs "$candidate" "$reviewed_t114_dir" "$reviewed_d14_dir" \
  "$t119_run" "$run" "$run" "$run"
node scripts/validate-ticket-evidence.mjs T115 target/production/T115/receipt.json
```

Use the absolute T119 run directory and the independently approved digest of
its `result.json`. Preserve the raw builds, staged manifests and embedded Deno
source inputs at their recorded paths.

The T114 directory contains the approved receipt and its matrix. The reviewed
D14 directory contains `result.json`, `artifact-sha256.json` and
`package-sha256.json` from that matrix's release tree. Preserve the build
directories at their recorded paths for validation. A replay failure records the
stage and exit code beside the run logs. A rejected receipt attempt writes
`failure.json` in its own ticket run directory.
