# Testing Policy

Repository-wide testing standards, positive behavioral contract philosophy, formal and empirical verification boundaries, cross-platform CI matrix, and automated invariant gates for `cordis-rs`.

## 1. Positive Behavioral Contract Philosophy

- **Test Forward Domain Contracts**: Test names and assertions must express positive behavioral guarantees and domain contracts (`input / state -> expected output and side effects`), catching functional omissions where an implementation returns `Ok` without performing the required state transition.
- **No Scar or Source-Grep Regression Tests**: Do not write tests named after historical bug IDs, refactor stages, or deleted flags, and do not scan `.rs` / `.h` source text to assert that removed symbols stay deleted. Compile-time boundary invariants belong in `trybuild` UI tests (`ui-pass/` and `ui/`), while runtime contracts belong in executable state and I/O assertions.
- **Durable Domain Terminology**: Identifiers, file names, comments, and commit messages must describe durable domain and system concepts rather than development diaries or issue numbers.

## 2. Verification Layers

| Layer | Surface | Scope & Guarantees |
| :--- | :--- | :--- |
| **Formal Specifications** | `ci/verus-gate.sh` + `ci/verus-verified-targets.toml` (`#[cfg(verus)]`, zero `vstd` in production `Cargo.toml`) | Pure-core functions (permission dominance, path confinement, stream credit conservation, wait-graph acyclicity, bounded buffer growth) prove panic-freedom and biconditional (`<==>`) postconditions, paired with a 10–15 row `rustc` table-driven spec-anchor test. |
| **Unit & Reference-Model Tests** | `src/<mod>/tests.rs` or inline `#[cfg(test)]` | Fast in-memory data structures, state transitions, binary codecs, and deterministic malformed-input seed corpora (`*CorpusCase`) without booting heavy V8/Wasmtime runtimes. |
| **Subsystem & Concurrency Suites** | `crates/<crate>/tests/**` + `trybuild` UI suites | Public crate contracts, `loom` atomic models, `RaceBarrier` deterministic interleavings, cancellation/panic/trap rollback, and compile-time trait/visibility boundaries. |
| **Unified Polyglot Conformance** | `crates/cordis-conformance` (`BackendConformanceDriver`) | Shared semantic contract suite executed across all 6 backends (`Static`, `Stabby`, `C-ABI`, `Wasm Component 0.4.0`, `V8`, and `Embedded Bun`) and all 4 wire codecs (`Rkyv`, `Cbor`, `Json`, `Postcard`), with zero default trait method bodies. |
| **End-to-End & Resource Gates** | `cordis-cli/tests/*`, `examples/*`, `thousand_plugin_rss_gate` | End-to-end CLI/bundle/loader workflows, runnable zero-VM examples, `< 100 MiB` `VmRSS` across 1,000 active mixed plugins, and flat RSS across 500 hot-reload and Wasm hibernation/rehydration cycles. |

## 3. Test File Organization and Layout

- **File Naming & Size Cap**: Organize integration tests under `<subsystem>_<contract>.rs` or `tests/<suite>/main.rs` submodules, keeping every test `.rs` file under **800 lines**.
- **Named-Struct Tables**: Group isomorphic equivalence classes and single-field sensitivity perturbations into named `struct *Case` tables whose runner collects all row failures before panicking once.
- **Supervised Async Execution (`cordis_test!`)**: Async runtime and concurrent integration tests use `cordis_test!` from `tests/support/harness.rs`, which runs each test on both 1-worker and 2-worker Tokio runtimes under a 5-second OS deadlock watchdog and verifies zero leaked file descriptors (`FdLeakGuard` descriptor-set diff) after teardown.

## 4. Automated Repository Gates

- **`ci/guard-protected-paths.sh`**: Enforces `[workspace.lints]` floors, `ci/coverage-floors.toml` monotonicity (`>= 90%` diff line floor), `ci/verus-verified-targets.toml` validity, zero banned suppression attributes (`#[allow]`, `#[ignore]`, `#[mutants::skip]`, `#[coverage(off)]`) in `crates/` and `examples/`, and net test assertion preservation.
- **`ci/policy-scan.sh`**: Enforces the 800-line test file budget, rejects procedural/issue tokens in test file and function names, blocks new raw `#[tokio::test]` / `tokio::runtime::Builder` usage outside `loom` and benchmarks, and verifies `cargo bench --locked --no-run`.
- **`ci/coverage-gate.sh` & `ci/mutants-gate.sh`**: Merges host and V8-free Bun LCOV branch reports against `ci/coverage-floors.toml` and runs differential `cargo-mutants` across modified non-Verus modules.
- **`ci/miri-gate.sh` & `ci/asan-ffi-gate.sh`**: Runs Miri (`-Zmiri-tree-borrows -Zmiri-symbolic-alignment-check`) on pure-Rust `unsafe` crates (`cordis-plugin-abi`, `cordis-plugin-sdk`, `cordis-backend-bun` core) and AddressSanitizer on C11/C++17 headers and Wasmtime/V8-free native `cdylib` targets (`cordis-backend-native` and native `conformance` drivers).
- **`ci/package-release-crates.sh`**: Verifies bidirectional set equality and clean `.crate` packaging across all 12 publishable workspace crates under the zero-VM `default-members` boundary.
