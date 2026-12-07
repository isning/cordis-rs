# T042 official listener registration and routing on the V8 actor

Baseline: reviewed T041 commit
`04ec2b72862d751c2f5229a6505dab56a03b6882`.

The exact `listener-routing.mjs` bytes run against official Cordis
`4.0.0-rc.13` and the Cordis-rs V8 actor. The checked oracle covers `on`,
`once`, boolean and object-form prepend, global routing, scoped filter results,
callback receiver and value identity, disposer return values, synchronous
throw, Promise rejection, nested dispatch and two concurrently live dispatch
sessions.

## Ownership

Each guest registration creates one ordinary listener occurrence in the real
core `EventStore`. The bridge transfers the three option bits and retains only
the resulting move-only `ListenerRegistration` plus the opaque V8 callback
handle. `once` is `ListenerOptions::once()`; there is no JavaScript wrapper,
active flag, listener table or claim ledger.

The fixture represents official filter ancestry with Context extension
ancestry. Each derived Context owns a real core child Scope. Routed dispatch
passes the selected Context handle to core as `Routing::Scoped`; unscoped
dispatch uses `Routing::Unscoped`. The JavaScript filter function remains an
opaque guest value. Core selects ancestor-or-self and global occurrences,
orders prepend occurrences, and claims once under the EventStore lock before
V8 receives a callback request.

The actor invokes the selected V8 function only after the core operation has
yielded. Arguments and `this` never cross Rust as serialized values, while the
core `SyncDispatchSession` retains the operation cursor and terminal outcome.

## TDD and verification

The initial official differential ran the committed T042 fixture oracle against
the unchanged T040 workload and failed on the complete trace. The green change
added only the T042 event contract, registration options, core Scope routing
projection and actor workloads.

```bash
nix shell github:oxalica/rust-overlay#rust_1_98_1 -c \
  cargo test -p cordis-js-exact-prototype --test listener_routing_differential
R5_ROOT=/path/to/r5 bash crates/cordis-js-exact-prototype/verify.sh oracle
```

The acceptance restarts the Fiber, rejects the stale generation handle and
repeats the official trace. The failure workload records `TaskFailed` during
activation, closes the failed instance, proves the domain still accepts a
healthy workload, and reaches terminal zero for every implemented resource
counter.

The local eight-gate runner reports 7/8 PASS. Its test gate stops at the
pre-existing `fiber_state_has_no_numeric_conversion` trybuild text drift under
the fixed Rust 1.98.1 toolchain. Running the remaining workspace tests while
skipping that harness exposes one second pre-existing standard-library
source-line shortening in `no_construction_or_legacy_topology`; after skipping
both baseline UI harnesses, the complete remaining workspace regression passes.
Neither unrelated `.stderr` golden was changed.

## Boundary

This fixed fixture does not add general dynamic Event contracts, add/remove
mutation inside an active listener snapshot, or a general Around/`next()`
surface. T043 and T044 own those behaviors.
