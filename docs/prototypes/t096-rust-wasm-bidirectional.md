# T096 generated Rust and Wasm bidirectional interoperability

T096 proves generated native and real Wasm Component Service/Event adapters in
both directions. Every provider and consumer enters as an ordinary immutable
catalog target and `LoadPlan` occurrence. All four directions use the same
versioned canonical portable contracts and Core remains the sole owner of
Service publications, Event registrations, dispatch, stale identity and
generation cleanup.

The forward half loads a native Service provider and Component consumer, then a
native Event provider and Component consumers. The Component observes the
generated record/bytes response, provider failure projection, stale retained
occurrence, typed Event response, and structured Event failure. The reverse half
loads Component Service/Event providers with native consumers. Native generated
bindings preserve the Component's structured Service/Event failures, stale
Service occurrence, and fresh replacement results.

The Component never receives a Core or engine handle. Its generated WIT adapter
uses Store-local resource representations; Core contract/occurrence identity is
retained by the executor. Values use the non-JSON `ValuePacket` codec. There is
no name-only bridge, shadow registry/dispatcher, host surrogate, permission
policy, budget, or compatibility patch.

The receipt is composed from actual protocol values: both Service responses,
both Event answers, failures, stale results, replacement invocations, fourteen
Loader shutdown member receipts, Core listener observations, and terminal Core
and Wasmtime ledgers. It also records the exact versioned Service and Event
contract coordinates and semantic digests returned by the generated bindings.
The Runtime observer itself belongs to a Loader-managed Fiber. Shutdown removes
its original `ObservationHub` registration through that Fiber's Effect journal
and destroys the callback capture. The test then loads and shuts down one real
Event provider, producing known Runtime observations, and proves the retired
callback/channel receives no further delivery. This uses existing observation
and lifecycle behavior rather than exposing internal hub topology. Occurrence
labels identify the fourteen concrete Loader members; every recorded claim,
final state, and cleanup result is derived from its real shutdown receipt. The
verifier independently states the expected outcomes.

Artifact provenance covers the exact checked-in Component bytes, WIT world,
generated native Service binding, and generated native Event binding. The
portable ABI and binding projections come from the canonical
`contracts.schema.mjs` AST and checked generators. The Component additionally
contains the checked-in guest/runtime glue; its provenance is the pinned source
and toolchain build, with its exact bytes fixed by the recorded hash.

Focused verification:

```bash
bash scripts/verify-t096.sh
CORDIS_T096_REBUILD_FIXTURE=1 bash scripts/verify-t096.sh
```

The default verifier inventories and runs the focused acceptance, compares the
complete structured receipt, checks the canonical AST projections for native
bindings and the generated WIT world, and verifies every checked-in artifact
hash. Hash verification proves the selected checked-in Component bytes; it does
not rebuild those bytes. The explicit reproducibility mode additionally rebuilds
the Component with the pinned fixture toolchain and compares its bytes. Removing one direction,
protocol assertion, Loader occurrence, cleanup fact, artifact, or generator
update makes verification fail.
