# T049 — Config and Standard Schema

Issue: `isning/mygo-int#160`

## Resolution boundary

One unchanged ES-module fixture attaches a Standard Schema V1 `Config` to the
official function, constructor, and object component shapes. The pinned
official runtime and the V8 Compatibility Domain execute those same fixture
bytes. The oracle fixes synchronous validation, defaults, transformed values,
identity, order, official error objects, recovery, disposal, and terminal
resource state.

This ticket adds config preparation to the existing `ForeignPlugin` seam. It
does not add `ctx.use`, update/replacement policy, a guest Registry, a Loader,
or any other T052 lifecycle surface.

## Preparation and identity

`PluginExecutor::prepare` sends the source config to the owning V8 actor. The
actor invokes the component's exact `Config['~standard'].validate` function
synchronously. A successful result is retained as one opaque V8 value token;
the resulting `V8PreparedDefinition` is the ordinary typed Plugin input sealed
by `PreparedPlugin`. The first apply receives that exact V8 value, including
the same transformed object and nested token identities produced by the schema.

Restart retains the same core Plugin input but the official runtime validates
again for each apply. The actor therefore revalidates before a later instance
allocation and replaces only the token's V8 value. It does not admit, restart,
or dispose a Fiber. Cordis-rs remains the sole lifecycle authority, and the
token is released when the final core-held prepared definition is dropped.

There is no JavaScript config table or lifecycle graph. The actor retains only
the validated V8 value needed to preserve guest `===`; whether a prepared
target is admitted and when a generation exists remain core decisions.

## Official errors

The Host facade exports the pinned runtime's public `ValidationError` and
stateless `resolveConfig` behavior:

- an `issues` result throws `ValidationError`, preserving its `TypeError`
  prototype, name, message, issue paths, recognition symbol, and property
  enumerability;
- a thenable result throws `TypeError('Async config validation is not
  supported')`;
- rejection happens before component apply;
- the actor records the untouched guest error before the Rust adapter adds its
  phase diagnostic.

At the Cordis-rs boundary, a validation failure is a synchronous preparation
failure and creates no Fiber. The official oracle's already-created failed
Fiber is explicitly disposed before terminal comparison. Both terminal paths
have no resident ordinary Fiber or guest resource. T052 owns later
JavaScript-visible lifecycle/update behavior and is intentionally absent here.

## Differential evidence

`artifacts/official-config-standard-schema.json` records the official trace for
all three component shapes. The focused Rust test compares:

- raw input identity, Standard Schema receiver and argument count;
- default insertion, numeric transformation, nested token identity, and the
  exact schema result passed to apply;
- validation-before-apply order for initial activation and restart;
- official `ValidationError` and async-validator `TypeError` metadata;
- successful activation after refusal, cleanup order, and actor continuity;
- zero instances, prepared config values, generation handles, Effects,
  projected Contexts, Fibers, domain leases, isolate handles, and actor threads
  at terminal shutdown.

The actor enters its own Tokio runtime context before constructing `JsRuntime`,
so a validator-created Promise can post V8 delayed work without a process
abort even though async validation is then rejected as required.

## Reproduce

```bash
bash crates/cordis-js-exact-prototype/verify.sh config
cargo test -p cordis-js-exact-prototype --test config_standard_schema
```
