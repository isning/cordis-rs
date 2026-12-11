# T016 native regression gate

T016 composes the two independently reviewed T006-T015 implementation lines:

- the foreign-plugin lifecycle and generation-capability line through T012;
- the effect-group and synchronous-dispatch line through T015.

The integration merge required no source conflict resolution. It does not add an
engine, package format, V8, WIT, Wasmtime, or product dependency to
`cordis-core`. All foreign entry points remain behind the default-off
`experimental-foreign` feature.

## Authoritative checks

The repository declares Rust 1.98.1. The pinned toolchain was supplied through
the Nix rust-overlay package `rust_1_98_1`; no tracked toolchain or golden file
was changed.

The following checks passed on the integrated tree:

- toolchain contract, formatting, Clippy with `-D warnings`, vocabulary scan,
  rustdoc with `-D warnings`, all examples, and the floating-stable compile;
- the complete locked workspace test suite with the two baseline-only UI
  snapshot functions excluded;
- all T006-T012 focused executor tests (8 tests);
- the T013-T015 effect-group and synchronous-dispatch tests (6 tests);
- `git diff --check`.

The full pinned test command reports two diagnostic-text mismatches:

- `lifecycle_interface` / `fiber_state_has_no_numeric_conversion.rs`;
- `runtime_snapshot_interface` / `no_construction_or_legacy_topology.rs`.

Both mismatches reproduce unchanged at the pinned upstream baseline
`cd540033487f62c1b574bffd39befb717afb8a35` under the same Nix-provided Rust
1.98.1 compiler. They change only standard-library diagnostic rendering; the
compile-fail assertions still fail for the intended semantic reasons. The
integrated tree therefore does not refresh or weaken those golden files.

The ambient Rust 1.99.1 lane additionally reports four pre-existing
`AtomicU64::fetch_update` deprecation warnings and two UI-text differences. Its
floating-stable workspace compile still passes. These are toolchain drift, not
T006-T015 behavior changes.

## Result and boundaries

Native Plugin, Event, Effect, Loader, lifecycle, examples, and documentation
behavior is unchanged outside the explicit experimental feature. T006-T015's
focused acceptance tests all pass together in one tree. The stage is suitable
as the base for concrete JavaScript and Wasm executors.

Stop and reopen this gate if a later executor requires any of the following:

- an engine or product dependency in `cordis-core`;
- a second Fiber, Service, Event, Effect, or generation owner;
- a different cleanup or synchronous-dispatch semantic for each executor;
- changing native default-feature behavior to make a foreign adapter work;
- treating the two documented baseline UI-text mismatches as behavioral
  success without an explicit toolchain/golden maintenance ticket.
