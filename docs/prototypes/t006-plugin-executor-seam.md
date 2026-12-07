# T006 experimental PluginExecutor seam

Baseline: `dshbox/cordis-rs@cd540033487f62c1b574bffd39befb717afb8a35`.

## Historical T006 boundary

The unpublished `cordis-executor` crate adds a default-off
`experimental-foreign` feature. When enabled it provides:

- `PluginExecutor::{prepare, instantiate}`;
- opaque `PreparedForeignDefinition<D>`;
- `ForeignInstance::{activate, close}`;
- `ForeignPlugin<E>`, an ordinary `cordis_core::Plugin`; and
- an intentionally operation-free `ForeignContext` placeholder.

`PluginExecutor::prepare` runs synchronously before lifecycle admission. The
prepared definition becomes the adapter's typed `Plugin::Input` and enters core
only through `PreparedPlugin::from_input`. A fresh instance is allocated during
ordinary Plugin apply. Its terminal `close` is registered before activation as
an ordinary generation Effect, so rollback and disposal use the existing Fiber
terminal barrier.

No change is made to `cordis-core`, the native `Plugin` trait, the application
facade, or existing sibling features. The executor receives no Registry,
Service, Event, Effect, Fiber, or Loader storage authority.

## Focused evidence on the current branch

`foreign_plugin::fake_guest_reaches_active_and_closes_with_its_real_fiber`
records these exact stages:

```text
prepare -> instantiate -> activate -> close
```

Preparation completes before `Context::spawn`; spawn returns the ordinary Fiber
in `Active`; ordinary `FiberHandle::dispose` reaches `Disposed`, runs `close`
exactly once, and returns the live-instance count to zero.

Run it with:

```bash
cargo test -p cordis-executor --features experimental-foreign --test foreign_plugin
```

## Deliberately deferred

The issue-103 proof also explored features that do not belong in T006. This
change therefore does **not** include the later FakeExecutor failure/race
matrix, generation-bound Context operations, Service/Event/task bridges,
Pending convergence, failure or cancellation matrices, EffectGroup strategies,
SyncDispatchSession, engine bindings, serialization, WIT, or package metadata.
Those remain owned by T007–T015 and later executor tickets.
