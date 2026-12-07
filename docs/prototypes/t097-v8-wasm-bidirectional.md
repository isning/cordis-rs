# T097 generated V8 and Wasm bidirectional interoperability

T097 proves generated V8 and real Wasm Component Service/Event adapters in
both directions. Protocol providers and consumers enter through immutable
catalog targets and ordinary `LoadPlan` occurrences. They share the canonical
versioned portable contracts and Core is the only Service/Event authority.

The forward direction exercises a V8 Service provider from a Component,
including record/bytes success, provider failure, retained-occurrence staleness
and replacement. Generated V8 Event callbacks return both a typed answer and a
structured domain failure to Component consumers. The reverse direction uses a
Component Service provider from generated V8, preserving its structured error
and stale occurrence, and dispatches generated V8 Event consumers to Component
success and failure listeners. No V8 handle, Wasmtime Store, or Core occurrence
crosses the portable packet boundary. There is no JSON/name-only bridge, raw
handle, shadow registry/dispatcher, host surrogate, policy, budget, or patch.

V8 keeps actor-local opaque projections and Wasmtime keeps Store-local resource
representations. Neither representation is Core authority, neither crosses a
portable packet, and neither can be used by the other runtime. Core alone owns
contract, occurrence, generation, listener, and terminal truth.

The structured receipt is derived from actual protocol outputs and thirteen
Loader shutdown receipts. It also records exact artifact hashes, V8
actor/callback/registration/foreign-context/isolate/thread terminal state,
Wasmtime Store/instance/resource ledgers, and root-only Core residency. Detached
Runtime-observer delivery is deliberately absent from acceptance because ADR
0035 defines it as best-effort; the read-only terminal runtime snapshot remains
evidence for Core residency. After the final probe provider is shut down, a
real generated typed `Lookup::query` returns `QueryOutcome::Miss`; that
authoritative dispatch result and the provider shutdown receipts prove the
terminal EventStore has no responder without relying on observation delivery,
ordering, or topology.

Artifact provenance records these exact paths:

- `crates/cordis-js-exact-prototype/fixtures/portable/generated-echo.mjs`
- `crates/cordis-js-exact-prototype/fixtures/portable/generated-lookup.mjs`
- `crates/cordis-wasm-prototype/wit/world.wit`
- `crates/cordis-wasm-prototype/tests/fixtures/rust-guest.component.wasm`

The canonical `contracts.schema.mjs` AST generates the Service/Event modules
and WIT projection; the pinned Component fixture is built from that WIT and the
checked guest source. Generator checks and exact SHA-256 hashes cover every
artifact. The receipt additionally records `cordis.test/generated/echo@1.0.0`
with digest `3857e235…bc52`, and Event argument/output contracts
`cordis.test/events/lookup-{args,output}@1.0.0` with digests
`68856515…c973` and `82f0ef16…afbc`.

This prototype adds no supported public API and freezes no new compatibility
surface. Its code-quality classification is runtime integration evidence, not
a test double: real V8 and Wasmtime executors execute generated artifacts
through production Loader/Core paths. It introduces no parallel registry,
dispatcher, lifecycle authority, or language switch in Core. The default
verifier checks hashes; optional rebuild mode also rebuilds the Component with
the pinned fixture toolchain.

```bash
bash scripts/verify-t097.sh
CORDIS_T097_REBUILD_FIXTURE=1 bash scripts/verify-t097.sh
```

Removing a direction, protocol assertion, stale/replacement path, Loader
receipt, generated artifact, authoritative terminal query, or terminal-zero
assertion makes verification fail.

The #107 cancellation cases abort real guest activations after the opposite
executor has entered the admitted Service callback. ADR 0043 assigns that
callback to the original provider generation. The Wasm caller retires its
Store while the V8 provider still owns its pending Promise. In the reverse
direction, the V8 activation releases its instance and Host context while
the original Wasm Store still has one running guest call. Ordinary V8 provider
disposal and Wasm provider hard interruption then retire their respective
callbacks. Both cases check terminal Core and executor ledgers. The existing
T097 reverse drift checkpoint occurs after the first invocations return and
tests a retained reference across provider replacement.
