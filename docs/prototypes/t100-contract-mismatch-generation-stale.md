# T100 contract mismatch and generation staleness

T100 reuses the real generated Rust, V8 and Wasm adapters from the combined
portable matrix. One ordinary `PreparedTargetCatalog`, `LoadPlan` and Cordis
Runtime execute all nine provider/consumer cells through the Core-owned Service
store. There is no JSON or name-only bridge, cross-engine handle, shadow
registry, permission layer, budget, or compatibility branch.

Each mismatch occurrence asks Core to resolve the generated Echo Service with
an incompatible explicit versioned binary contract. The Rust adapter performs
only typed lookup, the V8 mismatch workload calls `resolvePortable`, and the
Component calls `portable-service.resolve`; none constructs or decodes a
request packet or enters a provider callback. Core returns the typed
`contractMismatch` at `contract-lookup`. The Component directly pattern-matches
the generated WIT `portable-service.Error::ContractMismatch` variant and
publishes a structured `{ kind, service }` packet; it does not recover semantics
from `Debug` text. Rust ends the mismatch Fiber in failed apply. V8 and Wasm
record their structured typed diagnostics and remain active until normal Loader
shutdown. The mismatch Component uses the same Echo realm as its provider and a
separate output realm, so its diagnostic publication cannot replace or collide
with the valid consumer output.

Each valid consumer retains its exact provider publication reference across a
provider restart. For the V8 path, the harness captures that publication before
the first and only semantic provider restart, captures the replacement after
the restart barrier, and passes that exact pair to the evidence collector. The
V8 consumer checkpoint is released only after
`wait_foreign_generation_closing` observes Core's retained exact-generation
terminal-claim commit. There is no scheduler `yield`, polling, sleep, or timing
assumption. The collector does not restart the provider again. Invoking the old
reference returns `staleOccurrence`; it is never rebound to the replacement. A
fresh consumer generation resolves the distinct replacement occurrence and
receives its real generated record/bytes response. The same shared assertion
runs for all nine cells, after which every adapter ledger is zero, the Service
store is empty, and only the root Fiber remains.

`T100_RECEIPT` is emitted from those protocol results rather than a language
success vector. The independent verifier requires the exact 3×3 inventory,
contract coordinate/digest, mismatch stage/error/terminal state, stale invoke,
distinct replacement result, and terminal zero facts. It also checks the
canonical schema, generated Rust/V8/WIT artifacts, Component bytes, and all
three generators. Removing a cell, error assertion, replacement call, terminal
cleanup, generated artifact, or receipt field fails verification.
The source verifier additionally requires the Component's generated typed
variant match and structured packet, and proves the V8 retained occurrence is
captured before exactly one provider restart with the replacement captured
afterward. Every verifier run writes its receipt and rebuilt Component into a
unique workspace-local `mktemp` directory and removes only those exact files on
exit. The fixed Component hash is not sufficient by itself: the verifier runs
the pinned `build-component-fixtures.sh rust --verify` path and byte-compares
the rebuilt Component with the fixture used by the matrix.

```bash
bash scripts/verify-t100.sh
```

The concurrency check runs two rounds of two complete verifier processes. All
four runs must emit exactly one valid receipt and independently pass the pinned
Component rebuild; no shared `target/t100/receipt.log` exists.

```bash
bash scripts/verify-t100-concurrent.sh
```
