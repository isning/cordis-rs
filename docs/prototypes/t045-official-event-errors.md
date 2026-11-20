# T045 official Event error behavior

Baseline: reviewed T044 commit
`b52c896a486eb4e34e70a4fb159780a46de397bf`.

The exact `event-errors.mjs` bytes run against official Cordis `4.0.0-rc.13`
and the Cordis-rs V8 actor. The checked oracle fixes:

- synchronous Error identity and prototype for `emit` and `bail`;
- asynchronous rejection identity for `serial`;
- concurrent settlement order plus ordered original objects in
  `AggregateError.errors` for `parallel`;
- nested synchronous error identity through `waterfall` `next()`;
- asynchronous AggregateError identity and causes through `waterfall`;
- an unhandled aggregate rejection failing the actor `activate` phase.

## Authority boundary

Rust core remains the only owner of listener occurrences, eligible snapshots,
once claims, routing, short-circuit and Around progress. JavaScript retains the
actual Error objects because public identity and prototypes are V8 semantics.
It reports only a failed invocation diagnostic to the opaque core dispatch
session, then rethrows the original object or creates the official ordered
AggregateError after core reaches its terminal outcome. There is no JavaScript
listener ledger, cursor or alternative error-settlement policy.

The synchronous nested waterfall consumes one core-owned `Next`; its
non-authoritative opaque receipt remains live only until that actor instance
closes. Restart closes the prior instance before producing one replacement
receipt. Final dispose/shutdown reaches zero domains, instances, Context and
generation handles, dispatch sessions, callbacks, registrations, receipts,
isolate handles and actor threads.

## TDD evidence

The first focused build failed because the actor exposed no T045 workload.
After wiring the unchanged fixture, the first GREEN attempt matched the
official trace and revealed one expected live consumed-`Next` receipt while
the healthy instance remained active. The acceptance now distinguishes a
quiescent core dispatch (zero sessions/callbacks/registrations) from terminal
resource zero, and proves the receipt is replaced and finally removed.

```bash
R5_ROOT=/path/to/r5 \
  bash crates/cordis-js-exact-prototype/verify.sh oracle
nix shell github:oxalica/rust-overlay#rust_1_98_1 -c \
  cargo test --locked -p cordis-js-exact-prototype \
    --test event_errors_differential -- --test-threads=1
```

T045 adds no new Event identity or core semantic path: it reuses the T040/T041
Events and the T043/T044 dispatch machinery. T052 owns the general public
Error/rejection surface.
