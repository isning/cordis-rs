# T031 — Context statics and Runtime root projection

Issue: `isning/mygo-int#142`

## Resolution boundary

The byte-identical `context-proxy.mjs` fixture now records the complete public
`symbols` object, the five Context static Symbols, `Context.is` coercion and
property descriptors, Context marker spoofing/error behavior, and
`Context.root` identity/prototype behavior. The pinned official runtime and the
target run the same fixture bytes across function, constructor and object
Plugins, restart, disposal and a controlled activation failure.

This ticket does not implement public `new Context()` ownership (T032), child
Plugin/Registry identity (T033), or root Service/Registry/Event operations.

## Single authority

Core already owns one permanent root Fiber per Runtime. Its internal foreign
Context projection now includes that root Fiber's existing correlation-only
`FiberId`. The Compatibility Domain assigns a local numeric projection handle
to each distinct root Fiber and uses the handle only to preserve JavaScript
`===` for the root object. It cannot look up, mutate, restart or dispose the
root Fiber through that handle.

The JavaScript cache therefore contains no root graph or lifecycle decision:
core chooses which contexts share a root; the cache only retains the matching
object identity until the V8 domain closes. Plugin Contexts remain
generation-bound, and Service names, occurrences and cleanup remain in the
core `ServiceStore` established by T030.

## Differential evidence

The RED fixture changed the official digest and exposed the old frozen,
partial `symbols` export and per-generation root projection. The GREEN path
matches official Cordis for:

- all 20 exported Symbol keys, key order, descriptors and global identities;
- `Context.is` function coercion, prototype marker descriptors, accepted and
  rejected values, and getter failure propagation;
- one root object shared by every Plugin shape and replacement generation in
  the same Runtime;
- root cycles, own/inherited placement, prototype identity and derived Context
  root identity;
- original Proxy values, errors, order and terminal cleanup from T030.

The Rust acceptance still proves stale generation guards after restart and
zero Service occurrences, V8 values, callbacks, foreign Contexts, guest
instances, domain leases, isolate handles and actor threads after terminal
shutdown.

## Reproduce

```bash
bash crates/cordis-js-exact-prototype/verify.sh context-proxy
cargo test -p cordis-core --features internal-api --test dynamic_service_occurrence
cargo test -p cordis-executor --features experimental-foreign
```
