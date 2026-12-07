# T039 Service withdrawal and replacement

Ticket: `isning/mygo-int#150`

## Boundary

The unchanged fixture is executed by official Cordis and Cordis-rs through the
same public Plugin/Fiber lifecycle. It records provider and consumer activation,
withdrawal cleanup, replacement activation, a controlled consumer failure,
value identity, exact ordering, a restart of the same replacement-provider
Fiber, and terminal cleanup.

A deterministic core foreign-lifecycle test covers the additional valid case
where an Active guest publishes through its retained generation Context after
`ForeignInstance::activate` has returned. Its consumer cleanup blocks on a
controlled gate, proving provider close cannot overtake it.

The Rust test additionally observes the public Runtime snapshot. It verifies
that withdrawal leaves no occupied Service occurrence, the required consumer is
stable Pending, replacement publishes a distinct occurrence identity, and the
consumer returns Active through a fresh generation. Restarting that same
provider Fiber then publishes a third occurrence and applies a third consumer
generation.

## Authority

Core `ServiceStore` remains the only authority for Service availability,
occurrence identity, service realm resolution, dependency drift, and lifecycle.
The existing `InjectSpec` edge parks and restarts the consumer. The V8 domain
stores only a generation-bound `ExecutorLocalValue` projection paired with one
V8 identity; closing that provider generation removes the projection instead of
rebinding it to replacement state.

When a foreign provider enters `Unloading`, core commits dependency drift before
effect drain. Each core-owned generation publication cleanup then waits for
dependents of its exact Service edge to converge before removing that occurrence.
This remains correct for a Service published after foreign activation because
the edge belongs to the publication cleanup itself rather than a later physical
slot scan. It makes the official order
`consumer cleanup -> provider cleanup` deterministic for both withdrawal and
same-Fiber restart; it does not introduce a second availability graph.

The fixture deliberately retains the old JavaScript value as ordinary fixture
data. It proves that the replacement is a distinct object and that the retained
old object keeps its original generation marker. That retained value is not a
Service lookup authority.

## TDD evidence

RED: the focused test failed to compile because T039 provider and consumer
workloads did not exist.

The first lifecycle implementation then produced a second RED: Rust closed the
provider before the consumer cleanup, while unchanged official Cordis closes
the consumer first. Core-owned publication convergence corrected this ordering.

Review exposed a third RED for late publication: a one-time physical-slot scan
could run after LIFO publication cleanup and miss the edge. The controlled
foreign-lifecycle test observed `provider.close` before
`consumer.cleanup:done`. Moving convergence to the exact core publication
cleanup removed that ordering dependency.

GREEN: the official oracle byte comparison and focused Rust test prove the
Pending transition, empty publication frontier, zero live V8 Service values,
fresh replacement occurrence, fresh consumer generation, exact error and
cleanup order, the same provider Fiber's fresh restart occurrence, and zero
terminal resource counters.

Reproduce:

```bash
bash crates/cordis-js-exact-prototype/verify.sh service-replacement
bash crates/cordis-js-exact-prototype/verify.sh service-identity
bash crates/cordis-js-exact-prototype/verify.sh service-shapes
bash crates/cordis-js-exact-prototype/verify.sh mixin-inject
cargo test --locked -p cordis-core --features internal-api \
  --test dynamic_service_occurrence -- --test-threads=1
cargo test --locked -p cordis-executor --features experimental-foreign
```

Provider priority, multiple simultaneous providers, and cross-language provider
replacement are outside T039.
