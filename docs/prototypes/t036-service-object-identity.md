# T036 ordinary JavaScript Service object identity

Ticket: `isning/mygo-int#147`

## Boundary

The fixture creates two independent Plugins in the same Compatibility Domain:

- the provider publishes one frozen JavaScript object as
  `fixture.shared-object`;
- the consumer declares the same required Service and reads it through direct
  Context access, `ctx.get()`, repeated access, and a method call.

Both the official Cordis runtime and the Cordis-rs target execute the unchanged
fixture. The checked oracle fixes strict equality, callback order, cleanup
order, the controlled `TypeError`, restart, recovery, and terminal state.

## Authority

The provider's real Cordis-rs Fiber generation publishes one exact occurrence
to the core `ServiceStore`. Its payload is an `ExecutorLocalValue`, an opaque
identity bound to the provider generation and the V8 contract. The
Compatibility Domain retains the corresponding `v8::Global<Value>` only as an
engine-local representation. A consumer lookup first resolves the exact core
occurrence and only then projects that opaque identity back to V8.

There is no JavaScript service table and no executor-owned visibility or
lifecycle decision. Core controls visibility, dependency admission,
generation invalidation, occurrence cleanup, restart, and Fiber state. The V8
map cannot publish, locate, or keep an occurrence alive by itself.

The `ctx.get(name, strict)` projection now distinguishes self-access during a
provider's Loading generation from a consumer reading an Active provider. The
decision is made from the core-resolved occurrence owner, not the consumer's
own state.

## TDD evidence

RED: the target lacked provider/consumer workloads and component inject
materialization. The first GREEN run then exposed a real differential:
cross-Fiber `ctx.get()` returned `undefined` because the facade incorrectly
tested the consumer's Loading state. Moving that distinction to the
core-resolved provider occurrence made the full official trace exact.

Reproduce:

```bash
bash crates/cordis-js-exact-prototype/verify.sh service-identity
cargo test --locked -p cordis-js-exact-prototype \
  --test service_object_identity --test context_proxy -- --test-threads=1
cargo test --locked -p cordis-core --features internal-api \
  --test dynamic_service_occurrence -- --test-threads=1
```

T037 remains separate: this ticket does not add cross-generation rebinding or
dynamic replacement policy. It proves only ordinary provider-to-consumer
object identity over one exact visible occurrence.
