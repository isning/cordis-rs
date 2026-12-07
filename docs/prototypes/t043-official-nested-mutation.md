# T043 official nested dispatch and listener mutation on the V8 actor

Baseline: reviewed T042 commit
`1b09aa1aca010433d3386af1029755216c1dd22c`.

The exact `nested-mutation.mjs` bytes run against official Cordis
`4.0.0-rc.13` and the Cordis-rs V8 actor. The checked oracle covers add,
prepend, self-removal, removal of a not-yet-reached listener, once disposal
after claim, synchronous and asynchronous same-Event re-entry, ordinary and
nested value identity, Promise shape, callback receiver, exact order, failure
and terminal cleanup across `emit`, `parallel`, query-backed `serial`, and
`waterfall`.

## Ownership

Each registration is one ordinary occurrence in core `EventStore`. Each
dispatch is one ordinary core future held by `SyncDispatchSession`; a nested
dispatch creates another independent core session. Core alone owns the fixed
eligible snapshot, prepend order, exact removal/once claims and the dispatch or
waterfall cursor. Callback execution occurs only after core yields an opaque
request, outside the EventStore lock.

The JavaScript host retains only opaque V8 callbacks and values, consuming
`ListenerRegistration` disposers, and the opaque current session token. It has
no listener list, removed/active flag, claim ledger, cursor or routing table.
Only a registered Context becomes `Routing::Scoped`; a plain object remains an
unscoped V8 `thisArg` with exact identity.

## TDD and verification

The first focused differential was red because the mutation workloads did not
exist. The next run exposed that the host incorrectly required every object
receiver to be a Context. Restricting routing projection to registered Context
objects preserved arbitrary official `thisArg` identity without adding guest
routing authority, after which the official trace passed.

```bash
nix shell github:oxalica/rust-overlay#rust_1_98_1 -c \
  cargo test --locked -p cordis-js-exact-prototype --test nested_mutation_differential
R5_ROOT=/path/to/r5 bash crates/cordis-js-exact-prototype/verify.sh oracle
```

The acceptance restarts the owning Fiber, rejects the stale generation handle,
repeats the official trace, and disposes it. A separate unhandled mutation
failure records `TaskFailed`, closes that instance, preserves the domain for a
healthy workload, and reaches terminal zero for domains, instances, Context and
generation handles, dispatch sessions, callbacks, registrations, isolate
handles and actor threads.

## Boundary

This ticket adds only four fixed fixture Event identities. It does not add a
general dynamic Event API, T044 reusable/double `next()` semantics, or T045
error aggregation.
