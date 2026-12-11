# T052 — public Error shape and identity

T052 fixes the caller-visible JavaScript Error contract against unchanged
Cordis `4.0.0-rc.13` at commit
`911b19dc13d7c48475ac015682be4d6677d31491`.

## Authority boundary

- V8 owns the original Error objects, their prototypes, descriptors, causes,
  aggregate children, issue arrays, and public identity.
- Cordis-rs owns Event selection and ordering, Fiber generations, EffectGroup
  cleanup, terminal state, and resource release.
- The bridge sends only internal success/failure outcomes and stable diagnostic
  strings to core. It never JSON-serializes, clones, or reconstructs an Error
  that is returned or thrown to JavaScript.

## Differential fixture

`crates/cordis-js-exact-prototype/fixtures/scenarios/error-shapes.mjs` runs
byte-identically in official Cordis and the Compatibility Domain. It covers:

- ordinary `Error` with `cause`;
- synchronous Event throw and asynchronous Event rejection;
- ordered `AggregateError.errors` identity from parallel listeners;
- synchronous Standard Schema `ValidationError` and async-schema `TypeError`;
- a rejected async cleanup that the lifecycle contains while executing the
  original callback once.

For each public error the oracle records `name`, `message`, constructor and
prototype identity, `instanceof` results, own keys, enumerable keys, and the
own/inherited descriptor flags for `name`, `message`, `stack`, `cause`,
`errors`, and `issues`. The fixture also records exact cause/child identity and
whether the API threw synchronously or returned a rejecting Promise.

The target repeats the same trace after a real Fiber restart, rejects the stale
generation handle, disposes the Fiber, releases the domain owner, and asserts
that Event, Effect, child, registry, prepared-config, Context, isolate, and
actor-thread resources all reach zero.

## Verification

```bash
bash crates/cordis-js-exact-prototype/verify.sh error-shapes
cargo test -p cordis-js-exact-prototype --test event_errors_differential
cargo test -p cordis-js-exact-prototype --test config_standard_schema
cargo test -p cordis-js-exact-prototype --test lifecycle_cleanup_differential
```

This is fixed-fixture evidence for the accepted public boundary. It does not
introduce a general Rust representation of arbitrary guest Error objects.
