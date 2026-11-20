# T027 — virtual public `cordis` module

Issue: `isning/mygo-int#138`

## Resolution boundary

Inside one Compatibility Domain, the exact bare specifier `cordis` resolves to
the synthetic URL `cordis:host`. The bytes behind that URL are the tracked
`src/host.js` facade. Relative package modules continue through the ordinary
V8 module loader. No official Cordis JavaScript kernel source is linked into or
evaluated by the target.

The facade is a projection, not a kernel. Its `Context` constructor and
derivation methods call Rust ops backed by real `cordis_core::Context` values.
It contains no Registry, Service map, Event table, Fiber graph or Effect
ledger. Lifecycle admission, restart, disposal, generation staleness and final
domain close remain owned by Cordis-rs and the T026 lease path.

## Oracle and source integrity

`fixtures/scenarios/virtual-cordis.mjs` is byte-identical in both runs. The
Node V8 oracle maps bare `cordis` to the pinned official
`packages/core/lib/index.js`; the target maps the same specifier to the Host
facade. The checked artifact pins the fixture, official-kernel entry, and Host
facade SHA-256 values, including their intentional implementation difference.

The fixture compares the selected public surface currently owned by this
ticket:

- static and repeated dynamic imports share one module namespace;
- the namespace has the standard Module tag and null prototype;
- `Context` and `symbols` retain exact identity across imports;
- admitted public symbols retain their global identities;
- explicit `new Context()` projects to a real Rust Context; T032 fixes the
  official permanent-root dispose semantics and actor-owned terminal release;
- observable import order is identical.

A private `op_host_facade_loaded` diagnostic increments only when the target
facade evaluates. The acceptance test observes exactly one evaluation before
and after Fiber restart, proving that restart reuses the domain module map.
The op records no guest value and owns no lifecycle decision.

## Failure and terminal trace

After importing bare `cordis`, the exact fixture deliberately throws
`TypeError("controlled virtual cordis failure")`. Both runners agree on the
name and message. The target reports `phase=activate`, publishes `TaskFailed`,
closes only the failed instance, and leaves the owner lease/domain running.
Releasing the final lease closes the isolate and actor thread; domain, lease,
instance, Context, generation, isolate and thread counters all reach zero.

## Deliberate boundary

This ticket proves resolution, currently admitted public identities and the
Rust authority projection. It does not claim that every official export is
implemented. T028/T029 own unchanged plugin component shapes, and subsequent
Context, Service, Event, Effect and error tickets close their own public rows.
No placeholder shadow implementations are added for those surfaces.

## Reproduce

The oracle runner uses Node 24 synchronous resolver hooks.

```bash
bash crates/cordis-js-exact-prototype/verify.sh virtual
cargo test -p cordis-js-exact-prototype --test virtual_cordis_module
```
