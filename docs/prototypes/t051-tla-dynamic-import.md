# T051 — top-level await and dynamic import

Issue: `isning/mygo-int#162`

## Contract

The first JavaScript environment profile is `minimal`. It admits ordinary
ECMAScript modules from the prepared package graph and the virtual `cordis`
module. It does not implicitly inherit Node modules from the host process.
Later Node support remains an explicit environment-profile ticket.

`fixtures/scenarios/tla-dynamic.mjs` is the exact source used by both runners.
The checked oracle artifact pins its SHA-256 digest. Node V8 installs a resolver
hook expressing the same `minimal` policy; the target expresses that policy in
its `ModuleLoader`. Neither resolver owns a module cache, plugin lifecycle,
Registry, Service/Event table or Effect ledger.

## Admitted trace

The module performs top-level await, then its exported function performs a
literal package-relative dynamic import. Both runners return:

```json
{
  "value": "tla-settled",
  "singletonIdentity": true,
  "order": [
    "module-start",
    "tla-settled",
    "run-start",
    "dynamic-settled"
  ]
}
```

This compares settlement value, singleton identity and observable order. The
entry becomes a real Active Fiber; disposing it and shutting down the actor
returns all domain, instance, Context, generation, isolate and thread counters
to zero.

## Refused trace

The same source performs a literal dynamic import of `node:fs`. Under the
explicit `minimal` environment profile both runners report:

```text
TypeError: environment profile "minimal" does not provide module "node:fs"
```

The adapter reports `phase=activate`; the failed instance reaches
`InstanceClosed` while the actor domain remains `Running`. Explicit shutdown
then reaches `Closed` with every counter at zero. The missing capability is
classified as an environment-profile refusal, not a Cordis semantic mismatch
and not an ambient fallback to Node.

## Boundaries

- T051 does not add Node package resolution, filesystem authority or a Node
  compatibility claim.
- T052 owns exact public Error prototype and rejection-shape coverage beyond
  this fixed environment diagnostic.
- T053 owns source-map correlation without guest-error mutation.
- Only literal dynamic imports already represented by the prepared graph are
  admitted as package edges; T022 still rejects computed specifiers during
  graph preparation.

## Reproduce

The oracle runner requires Node 24 for synchronous module resolver hooks.

```bash
bash crates/cordis-js-exact-prototype/verify.sh tla
cargo test -p cordis-js-exact-prototype --test v8_actor_lifecycle
```
