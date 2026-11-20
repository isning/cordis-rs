# T046 official disposer and Promise Effect behavior

Baseline: parent-reviewed T045 plus the Tokio/V8 actor startup fix at
`bafef47d52a1f90e102b772967fb218c0d9bbbe8`.

The exact `promise-effects.mjs` bytes run against official Cordis
`4.0.0-rc.13` and the Cordis-rs V8 actor. The checked oracle fixes:

- a direct apply disposer and a Promise resolving to an apply disposer;
- callable, non-Promise, thenable wrapper shape and `Context.effect` labels;
- one-shot manual disposal and the disposer returned by `ctx.provide()`;
- reverse registration order with concurrent starts and a complete join;
- contained cleanup failure without skipping older cleanup;
- synchronous throw and asynchronous rejection rollback traces;
- restart, terminal disposal and cancellation after disposal commits.

## Authority boundary

Every foreign activation creates one core-owned
`ReverseStartConcurrentJoin` EffectGroup. Each automatic V8 cleanup callback is
registered as a child in that group. The core Fiber journal alone decides when
rollback, restart or disposal claims the group, its reverse-start order, its
attempt-all failure containment and the terminal barrier.

JavaScript retains the official callable/thenable wrapper state and the actual
V8 callback/Promise identity. Rust bridge state retains the callback handle and
a generation-bound opaque child token. Calling the public wrapper asks core to
disarm that exact child before invoking it locally. Once core has claimed the
child, the wrapper cannot steal or replay it. Dropping a claim token is inert.
There is no JavaScript cleanup list, ordering policy or fallback drain.

The actor batches only callbacks already claimed concurrently by one core
drain, so they begin in one JavaScript job like official Cordis. The batch count
is coordination metadata: it cannot select, reorder, disarm or execute a child.
Per-callback Promise settlement is returned to the corresponding core cleanup,
where failures remain contained and every sibling is joined.

## TDD evidence

The initial focused test failed at compile time because no Promise Effect
workload or resource accounting existed. The first executable RED exposed two
observable differences: callbacks were consumed one actor message at a time,
and a synchronous apply throw crossed the native boundary after V8 had drained
its microtasks. The final implementation groups core-claimed callbacks and
preserves the official synchronous-failure microtask boundary. The byte-exact
oracle now matches across active, restart, dispose, throw and reject checkpoints.

Focused verification:

```bash
cargo test -p cordis-core --features experimental-foreign --test effect_group
cargo test -p cordis-js-exact-prototype --test promise_effects_differential
R5_ROOT=/path/to/r5 \
  bash crates/cordis-js-exact-prototype/verify.sh oracle
```

The cancellation acceptance aborts the public `dispose()` waiter after core has
claimed cleanup, releases the actor barrier, and proves the Fiber still reaches
`Disposed` with zero live V8 callbacks, opaque tokens and guest instances.
Throw/reject failures retain the `activate` phase, roll back every child, remove
the failed Fiber and leave the actor `Running`; normal shutdown ends `Closed`.

## Boundary

The `ctx.provide()` call in this fixture validates only the official disposer
shape, label and Promise behavior left open by T030. It does not publish a
dynamic Service value; that still requires the language-neutral Service seam
described in the prototype README. Iterator and async-iterator Effect algebra
belongs to T047 and is intentionally not implemented here.
