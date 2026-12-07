# T111 retained Cordis handles

T111 exercises existing Cordis generation and occurrence ownership. A retained
Cordis capability cannot follow a Fiber into its replacement generation. The
dependency plan's three assertion IDs remain the receipt keys. The live
[production issue](https://github.com/isning/mygo-int/issues/222) names the
retained handle types and a trusted same-process Host/OS positive control.
Its [T102 prerequisite](https://github.com/isning/mygo-int/issues/213) is open.

The dynamic Service and native capability tests use paired oneshot channels:
acknowledge retained authority, finish restart or disposal, then resume the
attempt. Dynamic publication must return StaleGeneration; native resource
issuance must return Core(StaleGeneration), without invoking the supplied
callback. Replacement lookup and invocation are positive controls against an
implementation that rejects all authority. Explicit release reaches an empty
capability snapshot; disposal leaves only the root Fiber.

Two Core unit owners additionally pause after occurrence construction and
immediately before `push_gated_generation_pair`, the authoritative
exact-generation gate/journal admission. Restart or disposal closes the captured
generation while the operation is paused; releasing it must return
`StaleGeneration`, publish no occurrence, leave the capability ledger at exact
zero, and finish with only the root Fiber resident.

An isolated `cfg(test)` source mutant disables the stale-generation recheck for
one Fiber. Its control proves that the same interleaving would publish a resource
into the replacement journal; the normal owners reject that behavior. The
switch is Fiber-local and absent from production builds.

The retained Event Context refuses both query and suspension admission on restart
and disposal. A live listener provides a positive dispatch control and stays at
one invocation across both stale attempts. The native future reaches provider
teardown with one terminal winner, returns `StaleOccurrence` on late await, and
leaves the terminal count unchanged. The native stream halves return
`StaleGeneration` across both boundaries and leave the live provider ledger
unchanged until explicit release reaches zero. The existing Wasm stream test
covers both generated halves after provider restart.

Retained Wasm Store control returns false across both retirement boundaries
and leaves the phase trace unchanged. The shared Engine ledger records one drop
per Store and the peer stays active. The same-process native Host opens and reads
its local crate manifest after each Cordis Context retirement.

Run `node scripts/verify-t111.mjs` to execute the exact owners offline under
process-group supervision.
The receipt is target/production/T111/receipt.json and includes revision,
per-owner retained logs and digests, exact input identities, assertion mapping,
failure phase, and terminal facts. Validate using
`node scripts/verify-t111.mjs --validate target/production/T111/receipt.json`.
The generic ticket validator also invokes the dedicated validator for T111.
Run `node scripts/test-t111-failure-receipt.mjs` to inject a startup failure
and prove failure receipts cannot validate as passes. Receipts are local build
artifacts and are not committed.
