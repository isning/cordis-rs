# T047 official sync and async iterator Effects

Baseline: reviewed T046 commit
`c562557beed03ec7cd97ac4a3d3b9eede5c613df`.

The exact `iterator-effects.mjs` bytes run against official Cordis
`4.0.0-rc.13` and the Cordis-rs V8 actor. The checked oracle fixes:

- complete sync and async iterator advancement, including the final `done`
  value;
- cancellation while an async `next()` is in flight and the subsequent
  `return()` close;
- yielded-disposer reverse sequential order and Promise argument propagation;
- sync `next()` throw and async `next()` rejection rollback;
- restart, terminal disposal, wrapper metadata, and resource cleanup.

## Authority boundary

The T046 core-owned `ReverseStartConcurrentJoin` EffectGroup continues to own
lifecycle-triggered wrapper admission, claim order, rollback and terminal
completion. Every public `ctx.effect()` wrapper has one opaque core claim
token.

JavaScript retains only the public callable/thenable wrapper state, the live
iterator/task, and that opaque token. Each yielded disposer is moved into the
Rust-side V8 representation record immediately. The bridge consumes those
handles in reverse sequential order only after core has claimed the wrapper,
or after a manual caller successfully disarms that exact claim. There is no
JavaScript disposer array, automatic fallback drain, or second Fiber lifecycle.

The Rust child-handle vector represents the internals of one already-admitted
Effect; it cannot decide when cleanup starts or whether the wrapper remains
owned. Cross-Effect ordering and the complete terminal barrier remain in the
core EffectGroup.

Official Cordis also drains children already yielded by a rejected async
iterator task. The compatibility task-rejection handler performs that internal
Effect acquisition cleanup against the Rust-retained children; it cannot claim
or order sibling wrappers. The failed wrapper itself remains in the core group
until rollback reaches its terminal claim.

## TDD evidence

The initial focused test failed at compile time because there was no iterator
workload or child resource accounting. The first executable RED then exposed
that cleanup trace capture was hard-coded to the T046 fixture. The final actor
selects the unchanged fixture belonging to the real core-owned instance and
records activation-failure traces before rollback, without creating a second
lifecycle owner.

Reproduce:

```bash
cargo test --locked -p cordis-js-exact-prototype \
  --test iterator_effects_differential -- --test-threads=1
cargo test --locked -p cordis-js-exact-prototype \
  --test promise_effects_differential -- --test-threads=1
R5_ROOT=/path/to/r5 \
  bash crates/cordis-js-exact-prototype/verify.sh oracle
```

## Boundary

T047 does not add update, replacement or self-dispose policy. The integrated
lifecycle convergence matrix remains T048.
