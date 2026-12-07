# T028 — unchanged JavaScript function Plugin

Issue: `isning/mygo-int#139`

## Resolution boundary

One unchanged ES-module function Plugin imports bare `cordis`, receives the
official `(ctx, config)` argument shape, awaits during apply, and returns an
async cleanup function. The target executes those bytes in the real T026 V8
Compatibility Domain through `ForeignPlugin` and `Context::spawn`. The result
is one ordinary Cordis-rs Fiber, not a JavaScript-side plugin registry.

This ticket implements only the public function component shape. Constructor,
object and explicit `apply` component shapes remain T029 work. The projected
Context surface is deliberately limited to the observations needed by this
fixture; later Context tickets own general Context proxy behavior.

## Authority and identity

The Host facade creates a V8 projection of the exact generation capability
issued by `ForeignContext`. Every projected Context read revalidates that
opaque guard. Its `fiber` value is a frozen read-only projection of the real
core-owned Fiber state used by the oracle; it has no lifecycle methods and
does not own a graph.

Cordis-rs remains the sole owner of Fiber admission, apply state, restart,
rollback and disposal. `ForeignPlugin` registers its existing core Effect
before activation. V8 retains only the returned JavaScript cleanup callback;
the callback is invoked solely when that core-owned Effect calls
`ForeignInstance::close`. There is no guest Registry, Fiber graph, Effect
journal, restart loop or disposal authority.

## Differential oracle

`fixtures/scenarios/function-plugin.mjs` is byte-identical in both runs. The
Node oracle maps bare `cordis` to pinned official Cordis
`911b19dc13d7c48475ac015682be4d6677d31491`; the target maps it to the T027
Host facade. The checked artifact compares:

- undefined apply receiver and exact two-argument call shape;
- Context, root and Fiber-to-Context identity;
- plugin name and official applying state;
- config object and nested token identity;
- synchronous generation-1 Effect return and generation-2 Promise settlement;
- undefined cleanup receiver, zero-argument call shape, async settlement and
  exact apply/cleanup order;
- the original controlled `TypeError` name and message.

Restart closes generation 1 before applying generation 2, and the retained
generation probe becomes stale. Ordinary disposal runs generation 2 cleanup.
Controlled generation 3 failure is rolled back through the same core Effect;
the domain remains running until its final owner lease closes.

## Resource proof

The acceptance test independently observes actor instances, domain leases,
public Context handles, diagnostic generation handles, projected foreign
Contexts, JavaScript cleanup callbacks, isolate control handles and actor
threads. Function cleanup and failure rollback return their two new counters
to zero. Final lease close returns every named counter to zero.

## Reproduce

```bash
bash crates/cordis-js-exact-prototype/verify.sh function
cargo test -p cordis-js-exact-prototype --test function_plugin
```
