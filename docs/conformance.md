# Multi-language conformance authority

Issue #108 is represented by the versioned inputs under `conformance/` and the generated
`conformance/matrix.json`. The matrix is an umbrella index: it references existing exact-JS,
native, Wasm, interoperability, and fault evidence rather than replacing those authorities.

`scripts/generate-conformance.mjs` expands every row from the pinned exact-JS matrix. The
validator requires set equality, exact owner-test mappings, immutable input digests, resolved
profile/platform references, and evidence-backed exclusions. Structure validation and release
validation are deliberately separate:

```bash
node scripts/generate-conformance.mjs --check
node scripts/validate-conformance.mjs structure
node scripts/validate-conformance.mjs release
node scripts/test-conformance-validator.mjs
node scripts/run-conformance.mjs # lists independently selectable evidence owners
```

Release validation counts the cases covered by owner-specific evidence. Matrix status describes
the mapping and cannot satisfy the release gate. Run the P4 owner verifier on canonical Linux
x86_64, then pass the receipt it prints to the umbrella validator:

```bash
node scripts/verify-p4-conformance.mjs
node scripts/validate-conformance.mjs release conformance/matrix.json P4_RECEIPT
```

The P4 verifier runs the D7 single-plan executable. Its catalog fingerprint identifies the
187-binding plan, and the executable checks the native, JavaScript, and Wasm interoperability
pairs and their terminal ledgers before printing the fingerprint. Keep `receipt.json` and
`d7-load-plan.log` together. The validator checks the integrated Git tree and audited case definitions, exact
command, platform and compiler, three case/profile bindings, log digest, successful verifier completion, catalog fingerprint,
and the Service and capability backend-pair and terminal evidence. It grants
coverage only to P4/native, P4/js, and P4/wasm.

To verify R5 in the same invocation, append the pinned R5 evidence package root. It must contain
`fixtures/`, `artifacts/`, and `cordis/` at `911b19dc13d7c48475ac015682be4d6677d31491`.
Install that Cordis checkout's dependencies with its pinned package manager and frozen lockfile so
`cordis/node_modules/.bin/tsc` is available. Supply `-` in the P4 receipt slot for an R5-only check.
Release checks the source matrix and fixture manifest digests, the Cordis revision, and the
Cordis-rs baseline. It runs the exact owner suite and
validates its freshly generated receipt against the mandatory R5 scope.
Append `--verify-d00-d06` to execute the 15 audited early owner assertions. Append
`--verify-d09-p3` to execute the audited D09–D12 and P1–P3 assertions and the partial D13
typed-factory check. Either suite requires canonical Rust 1.98.1 and one successful exact test
execution per assertion. Logs identify the integrated Git tree and audited case definition
digest. Stage the integration before running the verifiers if working from an uncommitted patch.

D08 and R5 require the historical exact evidence
package. The D13 check covers static factory resolution and leaves the distribution and
dynamic ABI claim open. Remaining early cases and P5 require their own release evidence.
Node, Web, and QuickJS are unclaimed profiles.
Performance and resource measurements cannot satisfy semantic cases.

`negative-cases.json` names the exact rejection phase for unsupported private/environment,
contract, packet, and stale-generation inputs. `performance.json` is deliberately outside the
semantic gate. `run-conformance.mjs` is the language-neutral orchestration layer: each backend or
contract family remains an independently selectable owner and emits a hashed receipt under
`target/conformance/`; it does not normalize backend semantics or reinterpret their results. Each
owner is bound to its declared verifier path, so an unrelated successful command cannot manufacture
an execution receipt. Because trailing arguments may select a partial verifier stage, this harness
records only `command-succeeded` with `semanticStatus: unverified`; only the owner-specific receipt
validator may promote complete semantic evidence into the matrix.

The user ruling supersedes Cordis-specific permission, grant, allowlist, configurable-budget,
controlled-filesystem, and policy-revocation requirements. Generation ownership, stale authority
rejection, cancellation, and terminal cleanup remain mandatory. Mandatory exact cases cannot be
waived green.

Issue #108 (D15) is distinct from ticket T108 / issue #219. The latter is a later deterministic
cleanup-failure race ticket and is not implemented by this matrix.

### Mixed native and exact JS package plan (D07)

The JS case uses the Node-backed `WebT059` environment on Linux x86-64.
The `js-dsh-web-t059` profile covers this D07 workload only.

On canonical Linux x86-64 with Rust 1.98.1 and libclang 21, set
`CORDIS_D07_DSH_ROOT` to the built, clean DSH checkout at
`fcc0ad462172522aaf5c93a7b2e01f6b9f0b0159`. Run
`node scripts/verify-d07-conformance.mjs` for the owner alone or append
`--verify-d07` to the release validation command after the matrix path.

The common Loader plan binds one statically linked native Plugin and all 200
unchanged T062 declarations, including disabled and conditional rows. The
runtime scope activates rows statically enabled by the pinned Web composition.
The trace carries pending rows with their exact missing Services. It also
records a same-Fiber restart for each backend, closed JS instances, and the 54
counters observed before the actor drops the isolate. The graph fingerprint
covers resolved edges from DSH modules and bytes returned by the module loader.
The validator matches the built entry bytes of all 200 declarations against
that graph. The run emits a trace, log, and receipt under `target/conformance/`.

### Native distribution (D13)

On canonical Linux x86-64, run `node scripts/verify-d13-conformance.mjs`
with Rust 1.98.1 and GNU `ar`, `readelf`, and `objdump` on PATH. A per-run Cargo target records newly compiled release library
outputs for `cordis-core`, `cordis-loader`, `cordis-rs`, and `cordis-timer`.
The verifier inspects metadata and object members in each Rust archive, records its digest, and runs the exact typed
factory test from the optimized facade executable. ELF inspection checks that
executable's platform dependencies, dynamic loader imports, and dynamic exports.
The canonical Rust standard library references `dlsym` from its Unix thread
constructor. The verifier checks the disassembly for that specific reference.
The scope is these default-feature Cargo library outputs and this facade
executable on the canonical target.

Add `--verify-d13` to the release validator to build and execute the D13
probe on the staged or committed tree. The resulting receipt, log, and
executable are kept together under `target/conformance`.

### Version, build, cache, and packaging (D14)

D14 covers `x86_64-unknown-linux-gnu`. Use canonical Rust 1.98.1 and
libclang 21 for the V8 check. Make Rust and Cargo 1.88.0 and 1.97.0
available through rustup or set `CORDIS_D14_RUST_1_88_0_BIN` and
`CORDIS_D14_RUST_1_97_0_BIN` to directories containing the corresponding
`rustc` and `cargo`. Stage a patch before running these commands.

| Phase | Exact command | Success evidence |
| --- | --- | --- |
| Coordinates | `node scripts/verify-d14-conformance.mjs coordinates` | `D14_COORDINATES` records the tree, compiler, pinned Cordis semantic profile, JS environment, Wasmtime engine and WIT ABI. |
| Native MSRV | `node scripts/verify-d14-conformance.mjs native-msrv` | Rust and Cargo 1.88.0 plus exit zero from locked all-target Cargo check for the four release crates, package parser and executor with `experimental-foreign`. |
| Prototype compiler floor | `node scripts/verify-d14-conformance.mjs prototype-msrv` | Rust and Cargo 1.97.0 plus exit zero from `cargo check --locked --workspace --all-targets --features cordis-js-exact-prototype/dsh-host`. |
| Build and cache | `node scripts/verify-d14-conformance.mjs build-cache` | Canonical Rust runs that same check twice with empty output directories at fixed paths, then once warm. Workspace Cargo artifacts report fresh on the warm check and their paths and SHA-256 digests match the second cold check. The first-to-second digest comparison is recorded separately. |
| Native Cargo package | `node scripts/verify-d14-conformance.mjs crate-package` | The CI `ci/package-release-crates.sh` lane packages and verifies the four release crates from a tracked-tree export. The output includes all four archive hashes. |

The MSRV probe uses the existing CI lane's locked all-target check with
explicit package and feature selection. The CI workspace-wide 1.88 lane
has broader dependency coverage. T115's `msrv-nix.log` records rejection
at Cargo's compiler-version check for the workspace, including Wasmtime
50.0.1's 1.97.0 requirement. The native probe enables the executor feature
because `msrv-native-nix.log` hit E0432 in `portable_event_registration`
without it. T115's feature-enabled native compile succeeded on tree
`9b6c1843f10103d98420467e649e452bb5498742` (`msrv-native-features.log`).
The 1.97.0 prototype compile succeeded on tree
`2886c4324c8e03e0706fccb145715ee95e789d2c` (`msrv-wasmtime-nix.log`).
These compile results establish tested floors for those commands and trees.

T115's `verified-cache.json` records a warm comparison on tree
`4ad9ffd4693f201c3f27c65fd1e571572b5251c0`. Its fixed-path
`cold-comparison.json` records a differing Wasm prototype `.rmeta` digest
on tree `835a05a2556d9a69648eaf7c9a7398febe7f51f3`. D14 claims warm Cargo
reuse only. Cold byte reproducibility and reusable build products across
hosts or output paths remain unclaimed.

Other OS and architecture combinations remain unclaimed for D14. The CI
macOS and Windows workspace test jobs exercise a different command and
provide no D14 prototype build, cache or package receipt. The D07 catalog
proof identifies tree `0c09023bbeb64ee0596046d07b05595cb2f6abd8` and binds
its verdicts to its own matrix digest. It grants no coverage for the
expanded D14 rows or a new candidate. D07 runtime evidence remains with
its own verifier. The native Cargo packaging lane covers library crates.
The prototype manifests set `publish = false`. The final DSH binary and
bundle belong to T119, downstream of #108 and T114–T118. D14 can run before
that product packaging work and makes no product or deployment claim.

Run every phase in one invocation for release credit.

```bash
node scripts/validate-conformance.mjs release conformance/matrix.json --verify-d14
```

Each run writes its command logs and `result.json` under the reported
`D14_EVIDENCE_DIR`. A phase failure writes its phase and diagnostic and
exits nonzero before any D14 row receives credit. The umbrella gate still
requires evidence for its other mandatory rows.
