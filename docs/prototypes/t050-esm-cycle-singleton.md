# T050 — ESM cycle and singleton identity

Issue: `isning/mygo-int#161`

## Contract

One compatibility domain owns one V8 isolate, one `JsRuntime` and therefore
one ordinary engine module map. Different plugin entry modules in that domain
resolve shared imports through that map. Cordis core remains the only owner of
plugin lifecycle, Fiber generations and Effects; the JavaScript global used by
the fixture is only an identity observation point.

The official Node V8 runner and the target actor import the exact tracked bytes
of `fixtures/scenarios/module-identity.mjs`. The checked artifact contains the
source digest, two distinct-entry results and the controlled failure result.
Target tests reject the artifact if the source digest drifts.

## Success trace

For each of two distinct entries, in order:

1. statically import the shared singleton;
2. dynamically import it twice;
3. compare all three values by JavaScript identity;
4. compare the singleton retained by the first entry with the second entry;
5. evaluate the existing `cycle-a.mjs` / `cycle-b.mjs` graph.

Both runtimes produce:

```json
{
  "staticDynamicIdentity": true,
  "crossEntryIdentity": true,
  "cycle": "a:b:a"
}
```

After both target entries activate there are two live Cordis-owned instances.
Disposing both Fibers and shutting down the actor leaves zero live domains,
instances, Context handles, generation handles, isolate handles and unjoined
actor threads.

## Failure trace

The exact same module graph deliberately throws
`TypeError("controlled module identity failure")` during evaluation. The
official artifact and target adapter agree on:

- adapter phase: `activate`;
- engine error name and message;
- instance terminal: closed;
- domain terminal at that point: still running.

The actor reports `TaskFailed` followed by `InstanceClosed`; a later explicit
shutdown reports `DomainClosed` and all resource counters return to zero. A
module error therefore does not poison the shared domain or leave an orphaned
instance.

## Non-goals

- No second resolver, package registry, lifecycle graph or service/event
  authority is introduced in JavaScript.
- This ticket does not define domain admission or leases (T026), the virtual
  `cordis` module (T027), or unchanged plugin component loading (T028/T029).
- Cross-domain identity is intentionally not promised.

## Reproduce

```bash
bash crates/cordis-js-exact-prototype/verify.sh module
cargo test -p cordis-js-exact-prototype --test v8_actor_lifecycle
```
