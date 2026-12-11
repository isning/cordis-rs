# T015 core-owned synchronous dispatch session

Baseline: T014 commit `709ede8bd7d32a02f123260949a3334a8d94e255`.

The default-off `experimental-foreign` seam exposes
`SyncDispatchSession<F>`. A session owns one ordinary Cordis Event dispatch
future and polls it in an explicitly synchronous guest turn. The existing
EventStore and dispatch future retain listener selection, semantic order,
once claims, query first-answer bail and the waterfall cursor. No executor
listener table or copied cursor is introduced.

`drive()` has three exact outcomes:

- ready: returns the ordinary dispatch output and seals the one-shot session;
- `Pending`: refuses implicit async adaptation while retaining the same future
  for an explicit later drive;
- `Completed`: refuses reuse after the output has been consumed.

Focused verification:

```bash
cargo test -p cordis-core --features experimental-foreign --test sync_dispatch
```

The public contracts prove ordered first-answer query and exact once claims,
an owned waterfall cursor with the expected composed value, synchronous
callback reentry into listener registration/removal (guest execution holds no
EventStore lock), and the `Pending -> ready -> Completed` terminal sequence.
