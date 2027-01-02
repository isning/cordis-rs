# T107 manual disposal and typed group drain

Base: 27a6d7d1a296b598d3fb365b49f4fd1f97897e4d.

`t107_manual_dispose` extends the EF-02 exactly-once contract across
`FiberHandle::dispose` and `Context::remove_plugins`. Each ordering polls its
owner first, then waits for cleanup entry before polling the competing drain
or manual caller. A third caller must remain Pending while cleanup is blocked.
This is a discriminating early-completion negative control. Notify permits
provide the ordering; timeouts only bound hangs. No framework locks are held
by test waits. All three futures must complete after release, cleanup runs once,
and the runtime snapshot contains zero ordinary fibers. Repeated typed removal
checks the detached allocation is absent.

Run `node scripts/verify-fault-conformance.mjs` for focused and adjacent effects, Registry,
EffectGroup and held-caller suites. The prior broader prototype matrix runner
is retained as `scripts/verify-fault-legacy.mjs`.
`node scripts/test-fault-failure-receipt.mjs` checks that injected failure replaces
stale success and records the exact log digest. Receipts live under target and
are generated on every run, including failures.

Production evidence is written to `target/production/T107/receipt.json` with
fixed assertion IDs, source revision, input and log SHA-256 digests, observed
owner tests and terminal facts. `scripts/fault-owner-tests.json` pins the required
inventory independently of discovered test counts. Missing source owners or
successful test results fail closed. Run `node scripts/verify-fault-receipt.mjs`
to revalidate the receipt, including deletion-sensitive input digests.

The runner uses the process-group supervisor with a 180-second outer guard,
persisted child output, TERM/KILL escalation, descendant drain on success and
SIGINT/SIGTERM cleanup. It invalidates stale success before startup validation.
Failures record the active phase and exact supervisor terminal classification.
The failure self-test covers startup, spawn, timeout, evidence validation,
interruption during child execution, deleted owners and equal-count decoys.
