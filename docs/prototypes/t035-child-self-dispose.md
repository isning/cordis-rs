# T035 — child self-disposal

Issue: `isning/mygo-int#146`

## Authority boundary

`Fiber.dispose()` asks Cordis-rs to synchronously claim the real Fiber's
terminal generation. That core claim is the only first/concurrent/repeated
decision: the JavaScript facade keeps only the first returned Promise so the
official wrapper settlement can follow it. It never uses that projection to
decide whether another call is admitted.

The winning core claim closes generation handles immediately, then a
framework-owned task waits for the in-progress apply slot and performs the one
terminal transaction. The foreign apply bridge detects that core claim before
waiting for initial-spawn handoff, commits the callback outcome, and returns;
therefore a callback cannot wait on its own completion. The real Fiber owns
Effect cleanup, the one `ForeignInstance::close`, `Disposed` publication, and
Registry unlink.

The public Context projection permits reading its Fiber after the generation
closes, as official Cordis does, but every other stale Context operation keeps
the existing generation validation. Fiber uid allocation follows child
creation order and excludes the embedding parent, which is not part of the
JavaScript Registry.

## Differential evidence

`fixtures/scenarios/child-self-dispose.mjs` runs unchanged against pinned
official Cordis and the compatibility domain. Its SHA-256 is
`2c11cce9f9a620d32aea89438f8b6c1f3d0b2b0790a9041f47b35ec2baece6b0`.
The deterministic Promise barrier proves:

- the callback's first synchronous dispose returns a native Promise, preserves
  `Loading`, and makes uid immediately `null`;
- the callback's second call, a concurrent external call, and a terminal call
  all return `undefined` because core already owns the terminal claim;
- the first Promise resolves to `undefined`, while the `use()` wrapper resolves
  to the exact disposed Fiber;
- callback, disposal, and wrapper event order matches official Cordis;
- `ForeignInstance::close` runs exactly once and Registry, child records, core
  Fibers, and JavaScript projections reach zero after parent/domain teardown.

`tests/generation_handles.rs` separately proves the first core claim wins,
generation-bound handles become stale synchronously, later claims lose, the
terminal barrier closes one instance, and only the permanent root remains.

## Scope

This stage covers direct self-disposal from the synchronous apply callback. It
does not implement apply-return cleanup or the T048 cleanup/Promise algebra.

## Reproduce

```bash
R5_ROOT=../../r5 bash crates/cordis-js-exact-prototype/verify.sh child-self-dispose
cargo test --locked -p cordis-js-exact-prototype --test child_self_dispose
cargo test --locked -p cordis-executor --features experimental-foreign \
  --test generation_handles
```
