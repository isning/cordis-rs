# T034 — child update, restart, and Registry replacement

Issue: `isning/mygo-int#145`

## Authority boundary

Child `Fiber.update()`, `Fiber.restart()`, and `Registry.replace()` use the
existing Cordis-rs lifecycle slot, generation replacement, Registry residency,
and failure retention. A successful operation preserves the public Fiber,
Context, uid, and Registry runtime objects while core replaces the Context
generation. Every capability captured from the old generation is stale after
the commit.

Foreign Registry aliases live in the Rust Runtime's Registry, not in the V8
facade. Consequently replacement forwarding is isolated between two public
`new Context()` roots, chained replacements resolve through one core-owned
graph, and moving a Fiber preserves the target group's authoritative insertion
order. V8 retains only callback/value projections keyed by opaque core
identities. The retained last callback diagnostic is presentation data used to
reproduce official JavaScript's exact repeated-restart rejection; core state
still decides whether the Fiber is Failed and whether a generation advances.

`Registry.replace(source, target)` commits forwarding even if `source` has no
Fiber. The target callback projection is established at that same boundary, so
the first later `use(source)` executes `target`. Replacement failures remain
real Failed Fibers in the target Registry group and a later replacement or
update recovers them without changing identity.

## Differential evidence

`fixtures/scenarios/child-update-replace.mjs` runs unchanged against pinned
official Cordis and the compatibility domain. Its SHA-256 is
`ba046856aac6dad973c336a8ab14f3f153acba07a4b21a553fafb69e840d64a9`.
The checked oracle covers:

- successful restart and update with stable Fiber, uid, Context, and runtime;
- restart and update apply failures, recovery, and the official rule that a
  second restart of a Failed Fiber rejects with the parked error without
  reapplying;
- same-turn updates, where only the latest config is applied;
- replacement return identity, target insertion order, generation advance,
  failed replacement retention, and later recovery;
- future `use(source)` forwarding, empty-source forwarding, chained aliases,
  cycle-free switch-back, forwarding after every prior Fiber is disposed, and
  isolation between two Runtime roots;
- stale post-disposal operations, parent cleanup, and zero terminal resources.

`tests/generation_handles.rs` independently proves that update and foreign
Registry replacement keep one core Fiber identity while invalidating old
Context, Service, callback, and resource handles. The pre-implementation RED
had no update/restart/replace facade or Runtime-local alias authority. A review
RED also found that empty-source replacement did not establish the target V8
projection; the checked oracle now guards that exact case.

## Scope

This stage intentionally does not implement self-disposal, apply-return
cleanup, Promise cleanup algebra, or non-empty dependency injection. Those
remain later compatibility tickets. The callback execution proven here is the
same synchronous child-apply subset established by T033.

## Reproduce

```bash
R5_ROOT=../../r5 bash crates/cordis-js-exact-prototype/verify.sh child-update-replace
cargo test --locked -p cordis-js-exact-prototype --test child_update_replace
cargo test --locked -p cordis-executor --features experimental-foreign \
  --test generation_handles
```
