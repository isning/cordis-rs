# T007 deterministic FakeExecutor

Baseline: T006 commit `3788bfcd81a2ae735add489750db7dc790c29ab2` over
`dshbox/cordis-rs@cd540033487f62c1b574bffd39befb717afb8a35`.

## Contract seam

The test drives only the public executor and lifecycle seam:

```text
PluginExecutor::prepare
  -> PreparedPlugin::from_input
  -> Context::spawn
  -> FiberHandle::state
  -> FiberHandle::dispose
```

`tests/support/fake_executor.rs` is a deterministic test-only guest backend. It
records typed `Prepare`, `Instantiate`, `Activate`, and `Close` events, allocates
monotonic guest-generation identities, and exposes one immutable snapshot with
live and closed instance counts. The ledger supports several live generations,
so later lifecycle tickets can extend the fixture without changing this first
success contract. It has no Registry, Service, Event, Effect, or Loader storage
authority.

The focused contract proves one definition and one fresh guest allocation move
through the ordinary Cordis Fiber states:

```text
prepare -> instantiate(1) -> activate(1)
Fiber: Active
dispose -> close(1)
Fiber: Disposed; live instances: 0; close count: 1
```

Run it with:

```bash
cargo test -p cordis-executor --features experimental-foreign --test foreign_plugin
```

## Deferred

This success fixture does not yet control barriers or inject failures. Pending
convergence, instantiate/apply rollback, pre/post-delivery cancellation,
generation-bound handles, and cleanup-strategy races remain the explicit scope
of T008–T015. No concrete JavaScript or Wasm engine is introduced here.
