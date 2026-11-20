# T029 — official function, constructor and object components

Issue: `isning/mygo-int#140`

## Resolution boundary

One byte-identical ES-module fixture exports the three public Cordis component
forms: a non-constructable function, a class, and an object with `apply`. The
pinned official runtime and the T029 target execute those same bytes. Target
execution uses the T028 `ForeignPlugin` and `Context::spawn` path, so every
apply is one real Cordis-rs Fiber generation.

This ticket implements component resolution and invocation only. It does not
add general Context proxy operations, Services, Events, a guest Registry, or a
guest lifecycle. The constructor fixture uses the official well-known
`Symbol.for('cordis.init')` hook directly; it does not project the later Service
surface.

## Official classification and invocation

The pinned official runtime resolves and invokes components in two stages:

- a function component supplies itself as the callback;
- an object component supplies its extracted `apply` method, so an ordinary
  method receives `undefined` rather than the component as its receiver;
- after either resolution path, a callback with a prototype is constructed,
  except generator and async-generator functions; all other callbacks are
  called with `(ctx, config)`.

Consequently, the function fixture deliberately uses an extracted method with
no prototype, the constructor fixture uses a class, and the object fixture uses
an ordinary method. The class returns a replacement object. The runtime calls
that exact result's zero-argument `Symbol.for('cordis.init')` method with the
result as receiver, and only the init return participates in Promise/Effect
handling. This preserves constructor `this`, `new.target`, replacement-result
identity, apply receiver, argument count and config identity.

## Authority and lifecycle

The actor keeps only V8-local component values and cleanup callbacks. Its
projected Context contains the existing opaque exact-generation guard and a
read-only Fiber projection. Component classification cannot admit, restart or
dispose a Fiber.

Cordis-rs remains the sole owner of admission, generation changes, rollback and
terminal cleanup. `ForeignPlugin` registers the close Effect before activation.
Restart closes generation 1 before generation 2; old Context probes become
stale. Ordinary disposal closes generation 2. A generation-3 Promise rejection
rolls back through the same core Effect, leaving the shared domain running.

## Differential evidence

`artifacts/official-component-shapes.json` records the official values,
identities, order, error and terminal classification. For every shape it fixes:

- exact two-argument Context/config calls and config-token identity;
- Context/root/Fiber-to-Context identity, component name and Loading state;
- function/object undefined receivers and undefined `new.target`;
- constructor allocated receiver, exact `new.target`, replacement return and
  init receiver identity;
- generation-1 synchronous and generation-2 Promise Effect return;
- undefined-receiver, zero-argument async cleanup and exact restart order;
- the original controlled `TypeError` name/message and `activate` phase.

The Rust acceptance test compares every target checkpoint with that artifact,
checks the stale generation guard, and observes real core Fiber residency after
both disposal and rollback. Each shape returns instances, domain generation
leases, diagnostic handles, cleanup callbacks and foreign Context guards to
zero. Final owner-lease release additionally returns domains, Context handles,
isolate handles and actor threads to zero.

## Reproduce

```bash
bash crates/cordis-js-exact-prototype/verify.sh component
cargo test -p cordis-js-exact-prototype --test component_shapes
```
