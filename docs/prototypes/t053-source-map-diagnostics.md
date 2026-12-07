# T053 — host source-map diagnostics

T053 adds an immutable host-only exception channel while preserving the public
Error contract fixed by T052. The oracle remains unchanged Cordis
`4.0.0-rc.13` at commit
`911b19dc13d7c48475ac015682be4d6677d31491`.

## Authority boundary

- V8 remains the only authority for the caller-visible Error object. The host
  never replaces or rethrows a mapped Error and never writes its stack, cause,
  prototype, properties or descriptors.
- Cordis-rs remains the only Fiber and generation lifecycle authority. A host
  diagnostic copies the real `FiberId` plus an actor-local opaque correlation
  allocated when core delivers that exact activation. The correlation is never
  read by lifecycle code.
- Source maps affect only an immutable `V8ActorSnapshot` projection. Mapping
  results do not select, restart, dispose or settle a Fiber.

## Exception and mapping seams

`op_host_exception_observe` receives the original V8 value. It uses
`deno_core::error::JsError::from_v8_exception` for structured generated frames;
there is no general-purpose stack-string parser. A separate
`deno_core::SourceMapper` obtains map bytes through a diagnostic
`ModuleLoader`. The fixed prototype loader reads an adjacent `.map`; a package
loader can provide the same standard seam without changing the diagnostic or
lifecycle types. The source-map token supplies the original name that
`SourceMapper` intentionally does not expose.

The snapshot records:

- Compatibility Domain, actor allocation, exact Fiber correlation and opaque
  activation-generation correlation;
- Error name and message for presentation;
- generated source URL, one-based line and column, and V8 function name;
- mapped original source URL, one-based line and column, and source-map name;
- `Mapped`, `Missing`, `Malformed`, `NoMapping` or `NoFrame` status.

## Differential evidence

The byte-identical fixture covers an asynchronous rejection with a deterministic
map and two fail-closed cases. Before host observation it captures the original
object, prototype, cause, descriptors and materialized stack; every value is
identical afterward. The target maps `mapped-valid.mjs:3:9` to
`mapped-original.ts:7:5` with name `originalAsyncFailure`. Missing and malformed
maps produce no original location and do not alter guest behavior.

The target restarts the real Fiber, proves the old generation handle stale,
keeps the same Fiber identity with a distinct generation correlation, disposes
the Fiber, releases the domain owner and verifies all active bridge, Context,
Event, Effect, child, Registry, prepared-config, isolate and actor-thread
resources reach zero. Retained diagnostic records are immutable history, like
actor events, rather than live engine resources.

## Verification

```bash
bash crates/cordis-js-exact-prototype/verify.sh source-map-diagnostics
cargo test -p cordis-js-exact-prototype --test error_shapes_differential
cargo test -p cordis-js-exact-prototype --test source_map_diagnostics
```
