# T101 interoperability stage gate

T101 is the aggregate gate for the portable Rust, V8 and Wasm interoperability
stage. It does not infer success from issue state or copy prose claims. One run
executes every T093–T100 verifier and then parses their real structured
receipts. T093 regenerates and byte-checks the versioned schema, Rust/V8/WIT
bindings and Component. T094–T097 execute all six cross-language Service/Event
directions through ordinary Loader occurrences and the Core stores. T098–T099
execute the nine capability cells, ownership, resources, futures, streams,
backpressure, cancellation and terminal races. T100 reruns the shared 3×3
provider/consumer assertion for mismatch, stale generation, replacement and
terminal zero.

The aggregate receipt is accepted only when all eight child verifiers exit
successfully and their protocol-derived receipts retain the exact authority,
inventory and terminal facts. Coverage is not a ticket-name or item-count
claim:

- T094–T097 contribute six exact direction records. Each record contains the
  Service result, Event result, structured provider/Event error, stale
  occurrence and, where exercised, replacement result produced by that run.
- T098 contributes independently validated owner transfer, borrow, resource,
  future, stream backpressure/order, callback-entry ledger and Core-owned
  single-use `Next` facts. The `Next` fact comes from a focused test executed
  by the T098 verifier rather than from the matrix manifest's item count.
- T099 contributes five named lifecycle records: provider disposal, provider
  hard interrupt, caller cancellation, Harness consumer cancellation and the
  provider-disposal/caller-cancellation terminal race. Their structured
  errors, stages, terminal outcomes, winner/loser facts and zero ledgers are
  compared exactly.
- T100 cells must remain in the complete Rust/V8/Wasm Cartesian order;
  contract mismatch must stop at lookup, stale references must not rebind,
  and every cell must end with zero adapter/Fiber state.

The receipt verifier includes deletion and equal-cardinality decoy checks for
the direction, capability and lifecycle records. Removing a required field or
replacing an item with an arbitrary item of the same count therefore fails the
stage. The stage does not use JSON or name-only routing, bare cross-engine
handles, a shadow registry/dispatcher, Cordis permission or budget policy, or
a compatibility patch.

The verifier owns a unique workspace-local temporary directory. Because the
older ticket verifiers retain ticket-local evidence files, T101 uses a
workspace-local file lock to serialize only the aggregate transaction; a
concurrent T101 invocation joins by waiting for that lock rather than sharing
or corrupting receipts. Its temporary logs are removed exactly on exit.

## Deviations

- These adapters remain prototype evidence behind unsupported experimental
  seams; T101 does not freeze a supported portable public API.
- Official WASIp2 exposes no subprocess host interface. T101 neither invents a
  private subprocess protocol nor claims that interface.

## Stop conditions

Stop promotion if any T093–T100 verifier fails or disappears; if canonical
schema, generated binding, WIT or Component provenance drifts; if any of the
nine cells leaves the shared assertion harness; if mismatch reaches value or
callback work; if a stale reference rebinds; if any resource, future, stream,
actor, Store, Service, Event, Fiber or capability ledger remains live; or if
completion requires JSON, name-only routing, a bare cross-engine handle,
parallel authority, policy, budget, or a compatibility patch.

```bash
bash scripts/verify-t101.sh
```

This is the focused stage gate. It is not the repository canonical gate.
