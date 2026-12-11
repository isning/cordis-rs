# T033 — child Plugins and Registry identity

Issue: `isning/mygo-int#144`

## Authority boundary

`Context.use`, empty-dependency `Context.inject`, and `Context.plugin` create
ordinary child Fibers in the existing Cordis-rs Runtime. The Registry grouping
key is an opaque identity allocated by core for one JavaScript callback and
Runtime root. Core remains the sole owner of admission, Registry residency,
Fiber state, uid, parent-generation cleanup, failure retention, and terminal
unlink.

The JavaScript Host facade necessarily retains the original callback and
public projection objects so official `===`, prototypes, and repeated
`registry.get()` identity remain exact. Those projections carry only opaque
core handles. They contain no authoritative Fiber list or lifecycle state:
`registry.size`, runtime membership, Fiber state/uid, and disposal always read
or mutate the real Rust Registry/Fiber.

After core confirms exact terminal disposal, the bridge drops that child's
correlation record and JS Fiber projection. When the real Registry group has
no remaining Fibers it also releases the opaque Rust identity projection and
JS runtime lookup entry. Existing external references remain valid public
objects: old runtimes report no Fibers and old Fibers retain their name while
reporting Disposed/null from core.

Foreign-parent children register their real `FiberHandle` in the parent's
core-owned Effect journal. Explicit public `new Context()` uses the same
admission path in its separate real Rust Runtime. Non-empty dependency
declarations remain T038; update/restart/replace and self-disposal remain
T034/T035. Guest apply-return cleanup and Promise algebra remain the later
Effect-bridge work; this stage intentionally proves synchronous child apply.

## Exact initial failure

Native Rust `Context::spawn` deliberately rolls back and unlinks a failed
initial creation. Official JavaScript Cordis instead leaves that Fiber in
`Failed` until its public disposer runs. The internal foreign-executor seam
therefore has one explicit retained-failure outcome: it preserves the same
real Registry-resident Failed Fiber and its normalized failure without
changing native spawn semantics. Public disposal then runs the ordinary core
terminal barrier and unlink.

## Differential evidence

`fixtures/scenarios/child-registry.mjs` runs unchanged against pinned official
Cordis and the Cordis-rs Compatibility Domain. Its SHA-256 is
`8e02cc3571f17ae8284ae16dd4136f8a908ddf09a547675b470c5b622722da92`.
The checked oracle records:

- synchronous admission of three distinct Loading Fibers before callbacks;
- two same-callback Fibers in stable insertion order and one injected child;
- Registry runtime, Fiber, Context root, config, wrapper prototype, and awaited
  result identity;
- exact apply/await/dispose order and the official invalid-component error;
- Active to Disposed transitions, uid retirement, and Registry group removal;
- a thrown initial apply retained as a real Failed Fiber with stable uid and
  Registry identity until its explicit disposal.

The Rust acceptance runs those callbacks on a real foreign parent Context and
restarts the top-level plugin sixteen times, proving 51 fresh child admissions
without retaining any Rust child/Registry projection or JavaScript
runtime/Fiber projection after each cycle. Success and failure both finish
with zero live child Fibers, Context handles, generation handles, instances,
domains, isolate handles, and unjoined actor threads.

The pre-implementation RED was a compile failure because the actor exposed no
child Registry workload or child-Fiber resource counters. The GREEN evidence
is `tests/child_registry.rs` plus the freshly regenerated official oracle.
The boundedness review added a second RED: one successful cycle retained three
child correlation records and one failing cycle retained one. Sixteen restart
cycles now assert all four Rust/JavaScript projection counts return to zero
after every official-equivalent trace.

## Reproduce

```bash
R5_ROOT=../../r5 bash crates/cordis-js-exact-prototype/verify.sh child-registry
cargo test --locked -p cordis-js-exact-prototype --test child_registry
```
