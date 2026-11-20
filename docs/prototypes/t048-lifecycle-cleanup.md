# T048 — core-owned child lifecycle cleanup

## Decision

Every guest `ctx.effect()` created by an ordinary child plugin is registered
as a child of that generation's real `cordis_core::effect_group::EffectGroup`.
The group uses `ReverseStartConcurrentJoin`, the strategy already fixed by the
T046 official oracle. Update, restart, Registry replacement, ordinary disposal,
self-disposal and failed activation all cross that same core boundary.

Core is the only lifecycle authority:

- the active child generation owns the `EffectGroup`;
- lifecycle admission asks core to close or terminally dispose the generation;
- core claims each child once, fixes reverse-start ordering, joins all cleanup,
  and stores the normalized failure report;
- concurrent and repeated close calls receive that same report without running
  another callback;
- the V8 bridge holds only the callback for an opaque core claim token and
  sends the success or diagnostic back to the waiting core child.

There is no JavaScript cleanup ledger, generation counter, fallback drain or
terminal-state decision. Rust's per-child correlation table includes the owning
child identity so disposal of one child cannot discard another child's reply.

## Official differential fixture

`crates/cordis-js-exact-prototype/fixtures/scenarios/lifecycle-cleanup.mjs` is
executed unchanged against official Cordis `4.0.0-rc.13` at commit
`911b19dc13d7c48475ac015682be4d6677d31491` and the target V8 Compatibility
Domain. Its checked artifact covers the Cartesian product of:

- direct function, Promise, synchronous iterator and asynchronous iterator
  Effect results;
- child update, restart, Registry replacement and disposal.

For each result shape the same fixture also disposes a parent Fiber while its
child is still active. Core recursively claims the descendant generation; the
guest bridge merely executes the opaque claims selected by that transaction.
This prevents the embedding from requiring an explicit JavaScript walk of the
child tree and proves that cascading disposal cannot deadlock.

The trace fixes apply/cleanup order, asynchronous settlement, reverse order of
iterator children, Fiber identity/state and empty terminal Registries. Replace
intentionally throws during cleanup: official contains that error inside the
cleanup phase, omits the post-success trace marker, still starts the replacement
generation and resolves the public replace operation. The target must match
that exact behavior rather than promoting the cleanup diagnostic into a
different lifecycle result.

T046 and T047 retain the detailed wrapper value/identity, manual-disposal,
iterator-return and acquisition-failure assertions. T048 composes those fixed
Effect algebras with all four child lifecycle transitions.

## Resource and concurrency evidence

The differential test requires zero callback tokens, yielded disposer
callbacks, child Fibers, child records, Registry identities and JavaScript
projections after direct and cascading parent disposal and actor shutdown. The focused core test
`concurrent_and_repeated_close_share_one_terminal_drain` uses channels rather
than sleeps: two concurrent callers enter the same close transaction, one
cleanup is observed, both reports are equal, and a later close returns the same
report without a second run.

## Verification

From the repository root:

```bash
bash crates/cordis-js-exact-prototype/verify.sh lifecycle-cleanup
```

This regenerates the official artifact without modifying the official source,
compares it byte-for-byte, runs the focused core EffectGroup tests and runs the
target differential test.
