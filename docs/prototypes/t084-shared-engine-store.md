# T084: shared Engine, generation-local Store

T084 makes the Wasmtime ownership boundary explicit without adding another
Cordis authority. `WasmEngine` owns one Wasmtime Engine, one monotonic
generation allocator and aggregate resource observation. Cloned owners and
their `WasmExecutor` frontends share compilation infrastructure only. Every
call to `instantiate` allocates a fresh Store, typed Component instance, actor
mailbox, handle table and guest resource for one real Cordis Fiber generation.

`WasmDefinition` retains the Engine owner used during preparation. Instantiating
it through another owner is rejected before Store allocation with:

```text
phase=instantiate terminal=rejected
```

Raw `Engine`, `Store`, generated bindings and guest resources stay private to
the adapter. Core sees the existing `ForeignPlugin`, `ForeignContext` and
`ForeignInstance` contracts; there is no executor Registry, Service map, Event
table, Loader plan or cleanup journal.

## TDD evidence

The first RED compile failed because the public proof could not name a shared
`WasmEngine` or construct two executor frontends from it. GREEN introduced that
owner and ran real Rust and C Components concurrently through two frontends.
The second RED required a trapping activation to retain its exact phase and
rollback terminal; GREEN preserves `FailureKind::Trap` while adding
`phase=activation terminal=rolled-back`.

The focused public-boundary suite proves:

- concurrent Rust and C generations receive distinct generation ids, Stores,
  instances, handle tables and guest resources while sharing one Engine;
- sequential restart drops the old Store, creates a fresh generation, rejects
  the old `ForeignContext` with `StaleGeneration`, and leaves the peer ACTIVE;
- activation trap and caller cancellation drop only their generation Store and
  leave the peer ACTIVE;
- a prepared definition cannot cross Engine authority; and
- normal disposal returns the aggregate ledger to exact zero.

The active resource ledger is intentionally exact:

| State | Stores | instances | handles | guest resources |
| --- | ---: | ---: | ---: | ---: |
| Rust + C active | 2 | 2 | 3 | 2 |
| C peer after Rust dispose/trap/cancel | 1 | 1 | 1 | 1 |
| all terminal | 0 | 0 | 0 | 0 |

Rust registers two real Effect handles and C registers one; the unequal counts
are fixture behavior, not inferred Store identity. Generation traces record
`instantiate:gN`, `activate:gN` and `store-drop:gN`, so peer isolation and exact
retirement are externally repeatable without exposing raw Store handles.

## Verification

Run with the pinned Rust 1.98.1 toolchain:

```bash
cargo test --locked -p cordis-wasm-prototype --test shared_engine_store
cargo test --locked -p cordis-wasm-prototype --test component_lifecycle
```

The T084 run passes all 17 prototype integration tests (13 inherited lifecycle
tests plus four shared-Engine tests), all eight experimental foreign-executor
tests, workspace all-feature Clippy and warning-denied rustdoc. The repository
gate runner passes seven of eight gates; its workspace-test gate reaches only
the pre-existing Rust compiler-text drift in
`fiber_state_has_no_numeric_conversion.stderr`. T084 does not refresh that
unrelated trybuild snapshot.

## Deliberate boundary

This is still the disposable Wasm Component prototype. T084 does not integrate
the Cordis Loader (T085), stabilize a Wasm SDK, add a shadow core registry, or
make the Wasmtime Engine/Store public. The aggregate observer is test evidence,
not lifecycle authority. The generation is owned by the real Cordis Fiber; the
adapter's numeric id only seals engine resources and diagnostics to that
generation.
