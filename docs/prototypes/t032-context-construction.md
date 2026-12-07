# T032 — explicit JavaScript Context construction

T032 makes the public `new Context()` constructor allocate real Cordis-rs
authority. It does not add a JavaScript Registry, Service table, Event table,
Fiber graph, or Effect ledger, and it does not implement T033 child Registry
behavior.

## Authority and lifetime

Every explicit construction calls `cordis_core::Context::new()`. That creates a
distinct Rust-owned Runtime and its permanent root Fiber. Derived JavaScript
Contexts bridge back to the same Rust Runtime; JavaScript retains only opaque
handles and the official object projection.

Official Cordis treats the permanent root Fiber's `dispose()` as an
idempotent asynchronous no-op. The target therefore preserves the root, its
Fiber identity, and post-disposal derivation after repeated calls. Runtime
retention is not delegated to that JavaScript method: the V8 actor records the
constructing guest instance and releases all of its explicit Runtimes when the
instance closes. The same close path covers ordinary disposal, restart,
activation rollback, and terminal shutdown.

## Differential evidence

`fixtures/scenarios/context-construction.mjs` is byte-identical in the official
and target runs. Its SHA-256 is
`ff17ca57089ef43a9d51e13c159c6967a8f8a10a1292c946f54a9b2cf3a1b14a`.
The pinned official oracle records:

- three independent Runtime roots and root Fibers;
- root cycles, Fiber `ctx`, uid/name/state, and own property descriptors;
- `extend`, `isolate`, and `intercept` root/Fiber/prototype identity;
- two distinct disposal Promises, undefined results, unchanged root state, and
  valid derivation after both settle;
- exact synchronous and Promise-settlement order;
- the original controlled `RangeError` and a healthy subsequent activation.

The actor acceptance additionally checks instance-scoped retention, stale
core generation handles across restart, activation-failure reclamation, and
zero Runtime/Context-handle counts after close. The official fixture artifact
is `artifacts/official-context-construction.json`.

## Reproduce

```bash
bash crates/cordis-js-exact-prototype/verify.sh context-construction
cargo test -p cordis-js-exact-prototype --test context_construction
```

The focused implementation remains a compatibility prototype. T033 builds
child Registry creation and plugin loading on these real explicit Runtimes;
the broader public surface remains later tickets.
