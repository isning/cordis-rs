# T026: Compatibility Domain leases

## Fixed inputs

- T025 V8 actor: `071009036b3a5c540ebaa602ab94f21ec3da09c6`.
- Cordis JS: `911b19dc13d7c48475ac015682be4d6677d31491`
  (`cordis@4.0.0-rc.13`).
- Domain policy: one infrastructure lease admits generations; every real
  `ForeignPlugin` generation owns one actor allocation and therefore one domain
  lease; only the final lease closes the isolate.

## Ownership

```text
Cordis-rs Runtime (lifecycle authority)
  ├─ Fiber generation A ─ ForeignPlugin Effect ─ generation lease A
  └─ Fiber generation B ─ ForeignPlugin Effect ─ generation lease B
                                               │
executor infrastructure owner lease ──────────┤
                                               ▼
                                  V8 Compatibility Domain actor
                                  ├─ one isolate / JsRuntime
                                  ├─ native ESM module cache
                                  └─ V8 object identity
```

The actor derives its lease count from its infrastructure lease plus live
engine instances. It does not contain a Cordis Registry, Service map, Event
ledger, Fiber state machine, or Effect journal. Core remains the only authority
that admits, restarts, fails, and disposes a generation; its registered close
Effect releases the corresponding actor lease.

Releasing the infrastructure lease prevents new allocations. Existing Fibers
continue to use the domain. A non-final close removes only that instance. The
final close drops `JsRuntime`, publishes the terminal reply, joins the actor,
and clears the thread-safe isolate handle. Releasing an already released owner
lease is a stable stale-lease error.

## Differential fixture

`fixtures/scenarios/domain-lease.mjs` is evaluated unchanged by official
Cordis JS on Node V8 and by the target V8 actor. Two independently admitted
plugins import the same fixed ESM graph. The fixture records:

- returned values;
- module state shared across activations;
- object and `Symbol.for` identity using JavaScript `===`;
- activation/disposal order;
- a controlled `TypeError` and its original message.

The checked `official-domain-lease-trace.json` is regenerated from actual
official `Context.use()` / Fiber disposal. Target tests compare activation,
failure, and terminal disposal traces to that artifact. This is a selected
acceptance fixture, not a generic ESM cache or package loader.

## TDD evidence

RED was captured first: the public test failed to compile because domain IDs,
explicit domain startup, identity workloads, lease snapshots, owner release,
stale/mismatch errors, and the official artifact did not exist.

GREEN covers four public-boundary slices:

1. Two real Fibers share exact module/object identity; releasing one generation
   leaves the domain live, and releasing the last closes every resource.
2. Restart stales the old core generation guard, acquires a fresh lease, and
   retains the same module identity while the infrastructure lease is live.
3. Failed activation plus deterministic pre- and post-delivery cancellation
   release only their own generation leases.
4. Domain mismatch allocates nothing; repeated owner release is stale; an
   owner-only domain closes immediately.

## Verification

```bash
cargo test --locked -p cordis-js-exact-prototype --test v8_domain_lease
cargo test --locked -p cordis-js-exact-prototype
cargo test --locked -p cordis-executor --features experimental-foreign
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
cargo rustdoc --locked -p cordis-js-exact-prototype --lib -- -D warnings
cargo fmt --all --check
R5_ROOT=/path/to/r5 bash crates/cordis-js-exact-prototype/verify.sh all
```

## Deliberate limits

T026 does not implement the virtual `cordis` module, arbitrary public plugin
components, callbacks, Services, Events, or a reusable ESM/package cache. It
does not move V8 values across domains or threads. Those remain owned by later
tickets, including T027 and T050.
