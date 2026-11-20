# T102 deterministic race boundaries

Reproduce from repository root:

```
node scripts/verify-t102.mjs
node scripts/validate-ticket-evidence.mjs T102 target/production/T102/receipt.json
cargo fmt --all --check
git diff --check
```

The ignored target/production/T102 directory contains the receipt and hashed
focused log. Before every run the tracked runner removes the old receipt and
log. It executes each semantic boundary test separately, requires every exact
test name and terminal fact, then runs adjacent `lifecycle_barriers` and
`generation_ownership` suites. The already-reviewed P5 process-group supervisor
bounds each command and drains Cargo and test descendants on success, timeout,
or runner interruption before the log is hashed. Any command or evidence
failure writes a non-passing receipt with the exact active phase, supervised
process terminal, diagnostic, and retained log identity.
Before the real suites, an injected callback-phase failure proves that a stale
success receipt is removed and replaced by a failure receipt whose phase,
terminal classification, and log digest are exact.
The same self-test supplies a malformed plan and proves startup parsing occurs
only after stale evidence removal and failure-handler installation. It also
supplies an unknown start phase and proves this startup validation replaces a
read-only stale-success sentinel with an exact startup failure receipt. The
sentinel cannot be overwritten in place, so this check distinguishes unlinking
old evidence before validation from merely overwriting it afterward.
An independent signal test interrupts the verifier while a supervised callback
phase child is live; the supervisor drains that process group, invokes the
runner's shutdown observer, and proves the retained failure receipt records the
active phase and `interrupted-process-groups-drained` terminal before exit.
Both failure self-tests start directly at the callback phase, so their bounded
readiness does not depend on a cold Cargo build. The outer supervisor's cleanup
grace exceeds the nested verifier's grace, and the self-test installs its own
signal handler before spawning that verifier. A readiness failure or external
interrupt therefore signals and joins the nested verifier before the self-test
returns; no detached Cargo or test process is left behind.

The reusable test-only oneshot boundary retains release-before-arrival and
arrival-before-release. Each boundary has one worker and one controller; Rust
ownership prevents double release. No production API or lifecycle state is added.
The controller identifies abandoned boundaries by stage. Worker cancellation
before release is an explicit controller failure. Dropping a controller after
release is supported.

Four focused integration tests bind the harness to real Core semantics:

- synchronous `Plugin::prepare` is paused while the target Fiber is disposed;
  its completed candidate is then refused as `UpdateError::Closed` before a
  lifecycle apply;
- an update Mapper callback is paused before admission, disposal wins, and the
  resumed update reports `AdmissionLost`; its exact target-generation Context
  rejects a previously unregistered Service as `InactiveContext`;
- replacement apply is reached only after same-Fiber update has committed its
  input under the Core lifecycle slot; terminal disposal remains pending until
  that post-commit apply is released;
- a generation-owned cleanup is paused during disposal, which cannot finish
  until release; repeated disposal leaves the cleanup count exactly one.

Every terminal path records `Disposed`, zero Services, and zero ordinary
Fibers. Assertions identify the failing phase or terminal invariant. The
harness separately proves release-before-arrival and arrival-before-release.

P5 reconciliation: docs/prototypes/t107-p5.md remains truthful aggregate input
for broader executor/Core lifecycle families. This task adds discriminating
harness tests rather than relabeling that aggregate. This fixture does not claim
exhaustive dispatch schedules, executor shutdown, model checking, or resource
classes beyond its Core ledger. The prepare case reflects the synchronous Plugin
contract; the commit case uses the existing documented post-commit replacement
apply boundary and adds no Core hook or lifecycle authority.

No canonical ticket gates (including immutable T082 4/8) were run or altered.
Pinned DSH is unchanged. No production promotion or evidence-ledger status change
is claimed. The user restriction on canonical gates overrides AGENTS.md's generic
pre-commit gate requirement for this task.
