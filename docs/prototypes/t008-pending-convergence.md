# T008 foreign guest dependency convergence

Baseline: T007 commit `48b64a6e7504500f9597b25e2787af6cd7e5be47`.

The deterministic FakeExecutor now has a public-boundary contract proving that
its foreign adapter uses the ordinary Cordis dependency lifecycle. The test
declares one required Service through `ForeignPlugin::with_inject` and observes:

```text
prepare
missing Service -> Fiber Pending; no guest instance
publish Service -> instantiate(1) -> activate(1) -> Fiber Active
withdraw Service -> close(1) -> Fiber Pending
publish Service -> instantiate(2) -> activate(2) -> Fiber Active
dispose Fiber -> close(2) -> Fiber Disposed
```

Every transition is driven through public Service publication controls,
`FiberHandle::ready`, state observation and ordinary disposal. The executor has
no Service availability table and receives no ServiceStore authority. Both
guest generations close exactly once and the final live-instance count is zero.

Run the focused contract with:

```bash
cargo test -p cordis-executor --features experimental-foreign --test pending_convergence
```

Failure injection, lifecycle cancellation and stale-generation capabilities
remain T009–T012 scope.
