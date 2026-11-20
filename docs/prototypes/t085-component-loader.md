# T085: first Component through the shared Loader

Issue: `isning/mygo-int#196`

## One path

The Component does not receive a Wasm-specific Loader. A consumer contributes
one ready binding to the immutable `PreparedTargetCatalog`:

1. the binding pins the Component bytes, WIT bytes, Wasmtime executor id,
   versioned world and trusted host environment profile;
2. its occurrence preparer compiles the real Component through
   `WasmExecutor::prepare` and seals the existing `ForeignPlugin` as a
   `PreparedPlugin`;
3. the unchanged `LoadPlan::load` resolves the declarative `PluginEntry` and
   admits that prepared Plugin through `Context::spawn`;
4. the one `EntryOutcome` carries the resulting real `FiberHandle`.

This is the same package/catalog, Loader, core lifecycle and generation
ownership used by every other prepared target. The Wasm adapter owns only its
Engine/Store resources and exposes no Registry, Loader topology or lifecycle
authority.

## Success trace

`component_catalog_entry_becomes_one_real_generation_owned_fiber` loads the
checked Rust Component fixture through one catalog key and one plan entry. The
outcome is `Spawned`, the Fiber is ACTIVE, and the Engine observer records:

```text
descriptor:g1:cordis.fixture.rust
instantiate:g1
activate:g1
```

The live ledger is exactly one Store, one Component instance, two generation
handles and one guest resource. Disposing the delivered Fiber makes a retained
generation Context return `StaleGeneration`, records `store-drop:g1`, and
returns Store, instance, handle and resource counts to zero.

## Failure trace

`component_loader_failure_reports_activation_rollback_and_leaks_nothing`
loads the same real Component with its controlled trap configuration. The same
Loader returns one `EntryOutcome::Failed(LoaderFailure::Spawn)` whose original
diagnostic contains:

```text
phase=activation terminal=rolled-back
```

No successful FiberHandle is fabricated. The failed Store and instance are
closed, `store-drop:g1` is recorded, and every resource counter is zero.

## Boundary

- This ticket composes already-public package, Loader, executor and core seams;
  it adds no public Wasm Loader API.
- `cordis-loader`, `cordis-package` and `serde_json` are test-only dependencies
  of the disposable prototype.
- The Component SDK, capability policy, dynamic loading and production harness
  remain later tickets.

## Reproduce

```bash
cargo test --locked -p cordis-wasm-prototype --test component_loader
```

The focused test passes 2/2. The inherited shared-Engine suite passes 4/4,
Component lifecycle passes 13/13, and the prepared-target catalog suite passes
4/4 with its one external-fixture case intentionally ignored. Workspace
all-target Clippy, warning-denied rustdoc, format and diff checks pass.

The repository gate run `target/gates/t085-component-loader/` passes 7/8. Its
only failure is the pre-existing canonical compiler-text mismatch in
`fiber_state_has_no_numeric_conversion.stderr`; this ticket does not refresh
that unrelated trybuild snapshot.
