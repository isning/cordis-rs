# T041 official `bail` and `waterfall` on the V8 actor

Baseline: reviewed T040 commit
`d24acae790e082a32990729193460f77f790b512`.

The exact `bail-waterfall.mjs` bytes run against official Cordis
`4.0.0-rc.13` and the Cordis-rs V8 actor. The checked oracle covers the
official answer predicate, values and object/Promise identity, listener and
tail order, Around veto, synchronous throw, Promise rejection, empty streams
and synchronous re-entry.

## Ownership

`bail` registers responders in core and calls core `query`. The existing
`SyncDispatchSession` pauses only while V8 evaluates the core-selected opaque
callback. V8 reports Answer/Miss/failure; core owns selection, order and the
terminal outcome.

`waterfall` registers Around occurrences in core. Each callback request carries
an opaque V8 handle plus a channel to its consuming core `Next`. When guest
code invokes `next`, the same dispatch session advances until core selects the
next callback or resolves the tail. JavaScript never stores the listener list,
claim state or dispatch cursor. It keeps the actual arguments, return objects,
errors and Promises inside V8, so identity is not serialized through Rust.

The compatibility domain owns only:

- opaque V8 callback handles;
- consuming core `ListenerRegistration` cleanup controls;
- in-flight callback reply channels; and
- the core-owned `SyncDispatchSession` currently being driven.

## TDD and verification

The initial focused acceptance was red because `V8GuestConfig::bail` did not
exist. The first green slice established official synchronous `bail` through
core `query`; waterfall was then added through core Around/Next rather than a
JavaScript cursor.

```bash
cargo test --locked -p cordis-js-exact-prototype --test bail_waterfall_differential
R5_ROOT=/path/to/r5 bash crates/cordis-js-exact-prototype/verify.sh oracle
```

The acceptance restarts the waterfall Fiber, invalidates its old exact-
generation handle, reruns the official trace, and then closes it. An unhandled
waterfall rejection records `TaskFailed` in activation, closes that instance,
leaves the domain usable for another workload, and reaches a final terminal
snapshot with every owned resource count at zero.

## Boundary

This ticket does not add `once`, prepend, global/filter routing, mutation
snapshots, general dynamic Event names, or the complete reusable `next()`
surface. T042, T043 and T044 own those contracts respectively.
