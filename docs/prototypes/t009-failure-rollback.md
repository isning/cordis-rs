# T009 foreign failure rollback

Baseline: T008 commit `16b141deab3d160bc3952f13262fb93c1b36ff1b`, which
contains T007 commit `48b64a6e7504500f9597b25e2787af6cd7e5be47` and only
adds the dependency-convergence test over it.

## Contract seam

The test remains on public lifecycle surfaces:

```text
FakeExecutor fault control
  -> ForeignPlugin
  -> Context::spawn
  -> SpawnError::InitialApply
  -> RuntimeSnapshot / FiberHandle state
  -> immutable FakeSnapshot
```

It does not inspect Registry, Fiber rows, Effect storage, or another cleanup
ledger. `ForeignPlugin` still gives terminal ownership to the ordinary Cordis
Effect drain before activation. The fake ledger only records executor events and
live allocations for external evidence.

## Deterministic failure traces

Instantiation fails before an instance is delivered:

```text
prepare
instantiate -> Err
spawn -> InitialApply(ReturnedError, foreign instance allocation failed ...)
Runtime -> root only; Services -> empty
Fake -> live 0; closed 0
healthy retry -> instantiate(1) -> activate(1) -> Active -> close(1) -> Disposed
```

Activation fails after generation 1 is delivered:

```text
prepare
instantiate(1) -> activate(1) -> Err
rollback Effect -> close(1) exactly once
spawn -> InitialApply(ReturnedError, foreign instance activation failed ...)
Runtime -> root only; Services -> empty
Fake -> live 0; closed 1
healthy retry -> instantiate(2) -> activate(2) -> Active -> close(2) -> Disposed
```

The operation-free T006 `ForeignContext` lets this fixture allocate only a guest
instance. It cannot create executor-owned Services, listeners, tasks, or generic
resources. Public Runtime snapshots nevertheless assert that no ordinary Fiber or
Service occurrence remains. Listener, task, and cross-language resource creation
stay outside this seam rather than being simulated with a second fake authority.

No production correction was necessary: the T006 adapter already registers
`ForeignInstance::close` before calling `activate`, and core publishes
`SpawnError::InitialApply` only after rollback, terminal disposal, and unlink.

## Verification

Focused contract and T007/T008 regressions:

```bash
cargo test -p cordis-executor --features experimental-foreign --test failure_rollback
cargo test -p cordis-executor --features experimental-foreign --test foreign_plugin
cargo test -p cordis-executor --features experimental-foreign --test pending_convergence
```

The repository pins Rust `1.98.1`. This run used the available Rust/Cargo
`1.99.1`; its baseline-only `AtomicU64::fetch_update` deprecation and dead-code
warnings are compiler drift, not T009 changes.

Results on that available compiler:

- focused T009 plus T007/T008 tests: passed;
- default and `experimental-foreign` checks: passed;
- workspace all-target check: passed;
- focused and workspace Clippy: passed after allowing only the two known
  1.99.1 baseline categories (`deprecated` and `dead_code`);
- focused and workspace rustdoc with `-D warnings`: passed;
- toolchain, README-version, and harness-vocabulary contracts: passed;
- the unmodified `cargo test --locked --workspace` gate reached the existing
  trybuild suites and stopped on 1.99.1 diagnostic-text drift. For example,
  1.98.1 expected `effect::sealed::OutcomeToken` while 1.99.1 rendered
  `OutcomeToken`; another note gained the fully qualified
  `cordis_core::effect::EffectRegistration::disarm` path. No T009 or runtime
  assertion failed, and no golden file was rewritten.
