# T040 official `emit`, `parallel`, and `serial` on the V8 actor

Baseline: T025 commit `071009036b3a5c540ebaa602ab94f21ec3da09c6`.

The unchanged `event-modes.mjs` fixture runs against official Cordis
`4.0.0-rc.13` and against the real T025 V8 actor. The checked oracle covers
synchronous return and throw behavior, floating `emit` Promises, parallel
start/settlement and listener-ordered `AggregateError.errors`, sequential
`serial` settlement that skips `false` and accepts `0`, empty streams, and
synchronous nested dispatch.

## Ownership

Every registration is an ordinary responder occurrence in the real core
`EventStore`. A `SyncDispatchSession` owns each ordinary `emit`,
`emit_parallel`, or `query` future. When that future reaches a guest callback,
it enqueues only an opaque callback request and returns `Pending`. The V8 host
module executes the corresponding engine handle after the host op has returned,
then reports miss, answer, or failure into the same session.

The compatibility domain retains opaque V8 callback handles and consuming
`ListenerRegistration` cleanup capabilities. It has no listener order, routing,
claim, once, or dispatch cursor table. Core selects and claims occurrences and
therefore also determines the callback request order. Nested `emit` in the
official differential trace proves guest execution occurs after the EventStore
lock is released.

## TDD evidence

The initial focused test failed to compile because the event workload and
resource projections did not exist. After the first implementation it failed on
parallel rejection order: completion order was `RangeError`, then `TypeError`,
while official `Promise.allSettled` preserves listener order. The corrected
bridge indexes errors by the core-issued invocation order. A later fixture slice
was red until the official oracle gained the synchronous nested-dispatch trace.

## Verification

```bash
cargo test --locked -p cordis-js-exact-prototype --test event_modes_differential
R5_ROOT=/path/to/r5 bash crates/cordis-js-exact-prototype/verify.sh oracle
```

The focused acceptance also restarts the owning Fiber, rejects the old exact
generation probe, reruns the official trace on the replacement, disposes it and
asserts zero domains, instances, Context handles, generation handles, dispatch
sessions, callback handles, listener registrations, isolate handles and
unjoined actor threads.

## Deliberate boundary

This prototype binds only the fixed T040 event contract and append-only `on`
needed by its fixture. It does not claim `bail`, `waterfall`, `once`, prepend,
global/filter routing, general dynamic event names, or a stabilized public
executor API. Those remain T041 and T042 work.
