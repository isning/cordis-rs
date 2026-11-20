# T012 generation-bound foreign handles

Baseline: T011 commit `5de3f4a455f500a3da67c112f98f49ec457ce017`.

## Boundary

The core Context owner now issues one opaque `ForeignContextCapability` for an
exact Fiber apply generation. It retains Runtime membership and the immutable
isolate, Scope, and intercept positions privately, names the Fiber weakly, and
captures an unforgeable pointer-identity generation token. The sibling seam
exposes only capture and validation; it cannot recover `Context`, Root, Fiber,
Registry, ServiceStore, EventStore, or Effect storage.

`cordis-executor` wraps the capability as `ForeignContext`. The later executor
work now uses that same capability for complete Service, Event, Effect, and
exact-generation lifecycle operations. Each operation revalidates at its own
Core semantic commit boundary; standalone `validate()` remains point-in-time
evidence, not a reservation. A stale capability cannot register, dispatch, or
dispose a replacement generation, and the foreign executor owns no Service
store, Event store, cleanup journal, or lifecycle table of its own.

Core remains the only generation authority. A Fiber installs a fresh opaque
identity before each `Loading` apply boundary. Validation compares that exact
identity while holding the existing generation-close gate and also requires
the generation to admit registrations. The executor owns no parallel
generation counter, current-generation table, or semantic occurrence ledger.

## Deterministic trace

The public-boundary FakeExecutor test retains four escaped wrappers from each
activation: the `ForeignContext` plus guards standing in for a Service
occurrence, callback, and resource. It uses no elapsed sleeps.

```text
prepare
instantiate(1) -> activate(1)
all generation-1 handles valid
restart commit -> generation-1 authority stale -> close(1)
instantiate(2) -> activate(2)
all generation-1 handles StaleGeneration; all generation-2 handles valid
dispose -> generation-2 authority stale -> close(2)
Fiber Disposed; guest live=0; probe table=0; Runtime root only; Services=0
```

The fake's `close` additionally asserts that revocation has already happened,
so terminal executor cleanup cannot use a still-live old capability. Escaped
probe sets are drained into the test rather than retained as an executor-side
authority table.

## Scope limit

At T012 this ticket deliberately did not implement dynamic Service contracts,
Event callback invocation, resource allocation, or async dispatch. Those later
operations now reuse its engine-neutral generation guard and the existing Core
stores; they do not introduce an executor-owned semantic table or expose native
typed store internals.

## Verification

Focused T007–T012 contracts:

```bash
cargo test -p cordis-executor --features experimental-foreign \
  --test foreign_plugin \
  --test pending_convergence \
  --test failure_rollback \
  --test pre_delivery_cancellation \
  --test post_delivery_cancellation \
  --test generation_handles
```

The repository CI gates cover native/default behavior, the experimental
feature, workspace checks, Rustdoc, formatting, and source-diff hygiene.
