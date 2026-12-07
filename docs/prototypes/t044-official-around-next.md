# T044 official Around and single-use `next()`

Baseline: reviewed T043 commit
`e2844283540951200dd8ef5d3b62a6d3bb967864`.

The exact `around-next.mjs` bytes run against official Cordis `4.0.0-rc.13`
and the Cordis-rs V8 actor. The oracle fixes the value and Promise identities,
tail count, order, public Error prototype/message, and the phase at which a
consumed `next` is called again: synchronously, after a completed waterfall
and root disposal, and after an asynchronous Around Promise settles.

## Ownership

The EventStore owns listener selection and claims. `SyncDispatchSession` owns
progress, and core's move-only `Next` alone advances the Around cursor. The
JavaScript compatibility module receives opaque session and invocation tokens;
it has no hook array, cursor or `called` flag.

After core consumes `Next`, the Rust bridge retains a non-authoritative
consumption receipt only to reproduce the official repeated-call diagnostic
after the session has reached terminal state. Receipts are keyed by the opaque
token, attributed to the actor instance active during dispatch, and removed on
that exact instance's close. They cannot select, advance or replay a listener.

## TDD and verification

The first focused test failed because no T044 workload existed. The official
oracle then established that both immediate double use and later stale use are
the same `Error("next() called multiple times")`. The first implementation
passed the value trace; resource accounting was then made explicit so the
three live receipts are replaced on restart and reach zero on dispose.

```bash
nix shell github:oxalica/rust-overlay#rust_1_98_1 -c \
  cargo test --locked -p cordis-js-exact-prototype --test around_next_differential
R5_ROOT=/path/to/r5 bash crates/cordis-js-exact-prototype/verify.sh oracle
```

Separate unhandled double and stale workloads both fail at actor activation
with the official public Error name/message; each failed instance rolls its
receipts back before a healthy workload runs in the same domain. The acceptance
also restarts the healthy Fiber, rejects the prior generation handle, repeats
the official trace, disposes the replacement, and shuts down the actor.
Domains, instances, Context/generation handles, dispatch sessions, callbacks,
registrations, continuation receipts, isolate handles and actor threads all
reach zero.

## Boundary

This ticket adds one fixed Event identity and the reusable opaque-token
consumption rule. It does not implement T045 aggregation, T046 Effect return
algebra, or a general dynamic Event API.
