# T106 portable resource, future and stream stop report

Status: historical architectural stop, resolved by the completed T128
native/V8/Wasm capability matrix

This report records the boundary that existed before the Core capability
occurrence and generated adapters were implemented. Present-tense statements
below describe that historical checkpoint. The current contract and complete
cross-language evidence are recorded in
[`t128-portable-capability-matrix.md`](t128-portable-capability-matrix.md).

T106 cannot add a truthful resource/future/stream matrix on the current
portable packet seam. This is not an adapter test gap. The missing contract is
Core ownership and admission for one non-copyable capability that crosses an
executor boundary.

## Current boundary

`cordis-core::service::ValuePacket` contains only a root index and a value-node
table and is intentionally cloneable. It has no attachment table, transfer
claim, resource contract, future, stream, credit or cancellation identity.
Putting an integer handle in that graph would make cloning a packet clone an
authority identity without a Core transfer operation.

The Component ABI has an `attachment` value node and an attachment table, but
those handles are explicitly Store-local. `portable_packet_request` rejects a
non-empty attachment table and rejects every attachment node before constructing
a Core packet. The existing Wasm Store/future/stream/resource counters account
for executor lifecycle; they do not represent portable capabilities.

The exact-profile V8 adapter has generated portable value, Service and Event
operations, but no portable attachment table or post-activation capability
operation. Its guest-resource ledger cannot be used as a resource registry:
doing so would make the executor, rather than Core and the original provider
generation, authoritative for availability and cancellation.

Consequently, a test-local numeric handle, channel, semaphore, counter or
language label would repeat the removed synthetic `GeneratedEndpoint` proof.
It could not distinguish a stale provider generation, copied ownership,
unjoined work, a shadow resource table, or false backpressure.

## Required Core slice

The next implementation must start in Core and remain behind
`internal-api` plus `experimental-foreign` until all adapters prove it.

1. Introduce a non-cloneable portable envelope that contains a validated
   `ValuePacket` and explicit capability-transfer claims. Existing value-only
   Service/Event contracts may keep `ValuePacket`; capability-bearing generated
   contracts opt into the envelope. A resource identity never appears as a
   numeric value node.
2. Define an exact versioned resource contract. One issued resource occurrence
   records its original provider `ForeignContext`, provider generation and
   contract. Core owns occurrence identity and transfer state; executors retain
   only opaque local representations.
3. Admit every operation under exact consumer-generation and
   provider-generation gates, then commit its cancellation/join obligation to
   the original provider generation journal. Callback execution remains outside
   Core locks. Withdrawal or restart makes every retained reference stale and
   never rebinds it by name.
4. Model a future as one operation occurrence, not a detached executor promise.
   Caller cancellation and provider teardown have one winner, and the provider
   terminal barrier joins destruction before completing.
5. Model a stream as one resource occurrence with explicit credits. A producer
   cannot publish an item without consuming Core-owned credit. Credit grant,
   item delivery, close and cancellation are generation-gated operations; no
   unbounded adapter queue is permitted. A zero-capacity/one-credit test must
   distinguish genuine backpressure from delayed polling.
6. Make transfer one-shot. Moving an owned claim invalidates the source claim;
   borrowing creates a generation-scoped operation claim but no ownership copy.
   Packet validation must reject duplicate owned claims, foreign Runtime
   claims, contract mismatch and a value graph that references a missing claim
   before guest callback work.

This is a new Core capability occurrence, not another ServiceStore, EventStore,
registry or policy layer. It carries no permission, grant, allowlist, budget or
filesystem semantics.

## Adapter order

Each step is a vertical slice and must remain independently reviewable.

1. A generated native adapter proves move/borrow, stale generation, one-credit
   backpressure, caller cancellation, provider teardown and exact zero
   occurrence accounting through public Core operations.
2. V8 adds actor-local opaque representations and explicit guest operations.
   Correctness cannot depend on garbage collection; explicit close/cancel and
   actor terminal cleanup must release every local representation. The same
   JavaScript-local object lane remains separate and unchanged.
3. Wasm adds canonical WIT resources for resource, future and stream. Store-local
   resource representations map to Core occurrences, but are not themselves
   Core identity. Dropping an owned Component resource performs the generated
   Core release operation; Store teardown drains remaining representations.
4. Only after those focused adapters pass may one catalog/plan/runtime matrix
   run the native/V8/Wasm provider-consumer permutations.

## Discriminating acceptance

The final matrix must prove all of the following through the selected consumer
and provider adapters, not through an orchestrator side channel:

- a moved resource cannot be used by its source and the destination reaches the
  exact original provider occurrence;
- a retained reference becomes stale after withdrawal/restart and does not
  reach the replacement;
- with one credit, a second producer send remains uncommitted until the consumer
  grants another credit;
- cancelling either side races through one Core terminal claim and cannot
  double-complete, leak, or poison a healthy peer;
- provider disposal waits for resource, future, stream and callback work owned
  by that generation;
- every native claim, V8 representation, Wasm resource, pending future, stream
  item and credit returns to zero, with root-only Registry residency; and
- contract mismatch and malformed transfer fail before adapter callback work.

The Core/native vertical slice now exists behind the unsupported sibling seam
and is governed by [ADR 0045](../adr/0045-portable-capabilities-are-generation-owned-occurrences.md).
It proves move/borrow, explicit release, provider-owned future cancellation,
caller cancellation through the same provider journal occurrence, atomic
generation-gated stream operations, one-credit backpressure, stale replacement
behavior, and terminal-zero Core accounting for resources, operations, streams,
queued items, and credits through a generated native binding. The occurrence
uses exact live child maps rather than weak history, release racing admission
has one atomic outcome, repeated child lifecycles restore the provider journal
baseline, and the ledger snapshot is coherent under one lock. One retained
terminal-occurrence helper owns journal-token readiness, callback-task
readiness, and cleaned completion for resources, operations, and streams.
Retained watch state prevents subscribe-after-publication lost wakeups; blocked
cleanup races prove caller cancellation, stream close, explicit release, and
provider teardown cannot cross the same terminal barrier early. Once a caller
claims a journal token, Core replaces it with the completion barrier and runs
the cleanup on the framework completion runtime; cancelling the winning caller
only abandons its wait. Deterministic tests cover cancelled release, cancelled
successful-operation finalization, and cancelled stream close while another
terminal claimant remains blocked until exact zero. Retained
receive operations report consumer restart as `StaleGeneration`, while every
provider-restart direction reports `StaleOccurrence`. Generated V8 and Wasm
vertical slices now attach real executor-local representations to these Core
occurrences. T128 later proved every generated provider/consumer permutation
and the remaining lifecycle paths through the shared assertion harness; no
cell is inferred from executor counters or representation-local attachments.

Terminal completion also retains the exact cleanup outcome. Deterministic
resource-error and child-panic cases reach terminal accounting, release every
journal replacement, wake competing teardown waiters, preserve the original
`EffectFailureKind` and diagnostic as the API error source, report once through
Core's cleanup reporter, and leave an unrelated healthy occurrence usable.
Those tests execute real normalized cleanups that return `Err` or panic inside
`execute_cleanup` before finalization. The subsequent infallible Core finalizer
still removes registrations, drains credits/items, retires the ledger, and
publishes one retained `Arc<EffectFailure>` shared by competing waiters; a
separate exact-once finalizer-claim test rejects duplicate finalization.
The cleanup is not a test hook: the hidden move-only
`PortableCapabilityCleanup` production seam is consumed by resource,
operation, and stream occurrences, and the generated native adapter exposes
the same construction. It exists only behind `internal-api` plus
`experimental-foreign`; neither the default Core API nor the supported facade
exports it. Generated V8 and Wasm vertical slices attach real cleanup through
this seam; T128 provides the completed exhaustive matrix and failure-path
acceptance.
