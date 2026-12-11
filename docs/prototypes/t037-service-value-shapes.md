# T037 callable, class and Symbol Service identity

Ticket: `isning/mygo-int#148`

## Boundary

The unchanged fixture publishes three ordinary Services from one provider:

- a callable function with a symbol-valued own property;
- a class with a stable prototype, constructor and static symbol marker;
- a non-global Symbol value.

Independent consumers exercise direct Context access, `ctx.get()`, repeated
reads, explicit-call receivers, `Reflect.construct`, prototype equality,
`instanceof`, constructor identity, instance method receivers and Symbol
strict equality. The official Cordis runtime and Cordis-rs execute the same
fixture bytes and compare the full ordered checkpoint trace.

## Authority

T037 needs no value-shape-specific runtime mechanism. The T036 bridge first
resolves each exact provider publication through the core `ServiceStore`, then
uses its generation-bound `ExecutorLocalValue` only to recover the corresponding
`v8::Global<Value>` in the Compatibility Domain. A V8 global preserves the
original callable, class/prototype and Symbol identities without cloning or
wrapping them.

The V8 map is a representation table, not a Service registry: it cannot decide
visibility, admit a dependency, publish an occurrence or extend its lifetime.
Provider withdrawal removes all three core occurrences and their three V8
representations. Consumer restart, controlled failure/recovery and terminal
shutdown retain no instance, foreign Context, occurrence or V8 value.

## TDD evidence

RED: the target exposed no callable/class/Symbol workload, and the new public
seam test failed to compile because `service_shapes_provider` and
`service_shapes_consumer` did not exist.

GREEN: the smallest workload projection reused the existing generic T036
Service bridge unchanged. The complete official trace passed immediately,
demonstrating that no special proxy or shadow identity layer was required.

Reproduce:

```bash
bash crates/cordis-js-exact-prototype/verify.sh service-shapes
cargo test --locked -p cordis-js-exact-prototype \
  --test service_value_shapes --test service_object_identity -- --test-threads=1
cargo test --locked -p cordis-core --features internal-api \
  --test dynamic_service_occurrence -- --test-threads=1
```

T038 isolate/intercept behavior and T039 provider replacement remain outside
this ticket.
