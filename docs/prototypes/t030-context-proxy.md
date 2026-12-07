# T030 — official Context Proxy projection

Issue: `isning/mygo-int#141`

## Resolution boundary

The byte-identical `context-proxy.mjs` fixture runs through pinned official
Cordis `911b19dc13d7c48475ac015682be4d6677d31491` and through the tracked Host
facade. It exercises function, constructor and object plugins without changing
their source bytes.

The admitted surface is Context Proxy `get`, `set` and `has`, the bound
`get`/`set`/`provide` accessors, receiver forwarding, own versus prototype
lookup, falsy and `undefined` values, `cordis.shadow`, ordinary Symbol keys,
object/function/Symbol identity, special property names, and native Error and
TypeError prototypes/messages. It does not add T031 static/root behavior,
T032 independent Context construction, T033 child Registry behavior, or later
general Service semantics.

## Single authority

T030 starts from exact T029 commit
`f461a71255f2d79947c0f31b8ac56ba9be8c86f7` and includes the two accepted
T030A dynamic-Service commits because issue #141 is natively blocked by #232.
Without that seam, synchronous Proxy access could only use a second JavaScript
name/provider table. Instead:

- `ServiceName`, exact contract binding, realm placement, occurrence identity,
  provider ownership, visibility, mutation and withdrawal remain in the one
  core `ServiceStore`;
- provider self-lookup while Loading follows official Cordis without making
  the occurrence visible to another Fiber;
- `set` replaces the opaque value of the same occurrence through a new
  generation-checked core operation; it does not withdraw/reprovide or change
  occurrence identity;
- V8 retains only a generation-scoped map from opaque `ExecutorLocalValue`
  identity to the original `Global<Value>`. That object storage preserves JS
  `===`; it contains no Service name, realm, availability, provider,
  dependency or lifecycle decision;
- core generation cleanup withdraws every occurrence. Actor instance close
  then releases only the corresponding V8 value handles.

The additional core value-update operation and Loading provider self-read are
the minimal T030 seam. No portable contract, serialization, V8 type, product
format or JavaScript lifecycle table enters core.

## TDD and differential evidence

The RED test first fixed the official artifact and failed to compile because
the target had neither a Context Proxy workload nor a Service-value leak
counter. The minimal implementation then matched the official artifact for
all three component shapes across two successful generations, restart,
ordinary disposal and a controlled activation failure.

The checked trace compares values, falsy/undefined distinctions, object,
function and Symbol identity, bound accessor receiver behavior, property
receiver behavior, order, Error/TypeError prototypes and messages. The Rust
test additionally proves stale old-generation guards, exact Active Fiber
state, eight real core occurrences while active, and zero occurrences, V8
values, callbacks, Contexts, instances, leases, isolates and threads after
terminal teardown.

## Deliberate limits

- Calling the disposer returned by `ctx.provide()` is rejected explicitly.
  Manual disposer/Promise Effect behavior belongs to T046; automatic
  generation cleanup is already core-owned and covered here.
- General Service classes, reflection metadata, mixins, cross-plugin portable
  contracts and arbitrary accessor registration remain later Service tickets.
- Foreign `isolate()` and `intercept()` Service behavior is not claimed by this
  fixture. This ticket covers only the official Proxy surface named above.

## Reproduce

```bash
bash crates/cordis-js-exact-prototype/verify.sh context-proxy
cargo test -p cordis-core --features internal-api --test dynamic_service_occurrence
cargo test -p cordis-executor --features experimental-foreign
```
