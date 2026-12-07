# T106 Wasm capability adapter status

Status: this document records the Wasm vertical slice that preceded the
complete cross-language matrix. T128 now closes that generated Rust/V8/Wasm
matrix and its combined lifecycle verifier.

## Implemented architecture

The canonical Component world declares generated capability owner, reference,
operation, stream-sender and stream-receiver resources. Each Wasmtime Store
maps opaque local representations to Core move-only claims. A representation
is never a Core occurrence identity, and there is no adapter availability,
transfer or dispatch registry.

`portable-service.invoke-call` removes an owned source representation, stages
the exact Core transfer and borrow claims, and carries them in
`PortableCallEnvelope`. Core atomically validates the consumer, provider,
destination, contracts and occurrences. On precommit refusal,
`PortableCallRecovery` returns the original ordered transfers; the source
adapter rolls each transfer back into the same Store representation. On
commit, the destination actor installs fresh Store representations only from
`PortableAdmittedCall`.

Operation await/cancel and stream send/receive/grant/close call the Core
capability handles directly. Explicit release and generated resource drop use
the same Core terminal operations. Store teardown removes passive references
and senders, then awaits operation cancel, receiver close and owner release
before retiring their generated-resource ledger entries. Cleanup completion,
not Rust or JavaScript garbage collection, defines retirement.

The WIT error vocabulary preserves Core semantic identities, including stale
owner and destination generations, foreign Runtime, provider failure or panic,
stream closed, credit overflow and cleanup failure. `adapter-error` is reserved
for adapter-local representation or conversion failures.

## Real Component evidence

Tracked Rust Components running in distinct Wasmtime Stores prove an owner
move plus an admitted borrow through the Core-owned portable Service
occurrence. The destination retains the exact claims. A later independent
Event callback starts and awaits operations through both claims and explicitly
releases the owner. This two-phase sequence is required because a synchronous
A→B→A callback would re-enter A's serialized actor while A is suspended.

A same-Store call is refused with
`ExecutionDomainReentryUnsupported` before guest callback work. Two successive
refusals prove that consuming WIT ownership was restored from the move-only
recovery rather than cloned or discarded. Component disposal returns the
Wasm Store ledger to zero. The C, Rust and official-WASIp2 fixtures are rebuilt
from pinned tools, with their exact hashes recorded by the stage verifier.

A real generated operation is held pending in one Store while provider teardown
and consumer disposal race. Core publishes one operation terminal
retirement; a read-only Core receipt confirms that exact terminal barrier, and
the guest observes the stable `StaleOccurrence` identity. An unrelated native portable Service
remains callable before exact Store/Core zero. Separate restart evidence keeps
old owner, reference, operation, sender and receiver representations in their
consumer Stores: every later use is rejected as stale and none binds to the
replacement provider occurrence. The restarted provider then issues new
same-contract owner and borrow claims; the same Component starts and completes
a new operation through that replacement occurrence while the old claims stay
stale.

Generated cleanup is now exercised through two real Rust-Component providers.
One returns a contract-defined `capability/cleanup-refused` error; Core retains
it as `EffectFailureKind::ReturnedError` with the original code and message.
The other traps in Wasmtime; the adapter maps that engine failure into the
same Core containment boundary as `EffectFailureKind::Panic` while preserving
the Wasmtime trap diagnostic. Before activation, the focused test arms bounded
handoffs on the source's exact generation-control port for callback 9
issuances zero and one. Only that generation, callback and issuance can consume
each handoff; unrelated issuance cannot steal it, and the executor observer
retains no receipt history or issuance-order topology. The test arms issuance
one before issuance zero, then proves each receipt still carries its own
distinct terminal diagnostic rather than generation-local FIFO order. It first
binds the same callback/ordinal hook to an older no-op generation: teardown
closes that unconsumed receiver, and the replacement generation consumes only
its newly armed hook. A cleanup trap synchronously claims the poisoned provider
Fiber through the existing Core lifecycle authority. The test does not call
`dispose` afterward: it waits for Core to publish `Disposed`. The exact
callback-9 issuance-one owner receipt then proves attempt-all reached the
remaining cleanup and preserves its `Panic` classification and poisoned-actor
diagnostic before the Store and Core ledgers return to exact zero.

Separate real-Component interruption proofs keep an exact transferred owner,
borrow and started operation in one Store, block the operation future, and
hard-interrupt that generation through Core. Before interruption the
authoritative Core capability snapshot reports two resources and one operation.
After the operation receipt and Core Fiber barrier, it reports no operation and
only the native borrow provider's owner; releasing that owner reaches exact zero
before provider disposal. The caller retains the original Wasmtime interrupt
diagnostic. A second generated call is explicitly observed in the actor queue
behind the blocked host future. Hard interruption closes admission, cancels the
active call and drains that queue before claiming the Core terminal barrier:
both callers retain the same Wasmtime interrupt and the queued callback has no
start-side effect. The observation is one pre-armed, generation-scoped bounded
watch that is cleared with the generation; it does not append executor-wide
queue history. A full actor queue then leaves one additional sender at the
watch's `Sending` state. Cancelling that task drops its RAII admission lease,
after which hard interruption still reaches the barrier and drains every
admitted call. Receipt and owner-release waits are bounded so a lifecycle
regression fails diagnostically instead of hanging the stage.
The first hard-interrupt caller only commits interruption and then observes a
shared terminal outcome. The relay is a Core-owned shared `CallerDriven` owner:
the committing caller polls its synchronous prefix through the first `Pending`,
then Core transfers that same pinned future using ADR 0029 semantics. No second
scheduler seam or task handle is exposed. The canonical committing waiter, when
still present, receives the original panic payload. Because arbitrary non-string
payloads cannot be cloned honestly, coalesced observers receive a structured
failure containing the canonical diagnostic instead of a fabricated payload.
Core atomically accounts those observers with orphan ownership: delivery to an
observer and reporting after the last observer cancels cannot race. A real-Wasm
test cancels both canonical and coalesced callers and observes the Runtime panic
report after the Fiber still reaches its barrier. Under the
explicit `test-support` feature, a separate lifecycle
harness holds one real actor admission and observes the actor-drain count; it is
not part of the ordinary generation-control port. The deterministic test cancels
the committing caller while the drain still reports pending active, queued and
blocked-sender work. Dropping the unwind-safe admission lets a second observer
receive the same terminal outcome, the Fiber still reaches `Disposed`, and the
authoritative capability and runtime ledgers reach their normal terminal state.
Caller cancellation therefore cannot cancel the Core terminal claim or barrier.
Another deterministic test injects a Core-owner panic only through that test
harness. The relay records the panic as its shared outcome, so every bounded
waiter is awakened and re-receives the same diagnostic after the Fiber barrier;
the failure cannot strand a waiter or create a second lifecycle claimant.
The coalescing type and its foreign-generation reporting entry point exist only
behind Core's unsupported `internal-api` sibling seam. Default, explicit
`--no-default-features`, and `internal-api` Core checks all compile separately.
When no reporter exists and every observer leaves, Core resumes the original
orphan payload on the framework continuation instead of silently consuming it.

The stream proof directly observes the authoritative Core stream state before
interruption: one resource, two stream halves, zero committed items, zero credit
and one waiting sender. Hard interruption cancels the active async host call as
well as advancing the Wasmtime epoch, so the waiter guard retires through the
same Core Fiber barrier. Before any other generation is disposed, Core reports
zero waiting senders and zero items/credit while the two surviving stream halves
remain truthfully owned by their source/origin generations. The caller retains
the original interrupt diagnostic, an unrelated portable Service remains
callable, and normal disposal then reaches exact root-only Store/Core accounting.
No test-side release, shadow stream table or representation-local terminal
claimant implements either closure.

## Matrix closure

The remaining cross-language acceptance was completed by T128. See
`t128-portable-capability-matrix.md` for the one-catalog/one-LoadPlan 3x3 proof,
generated adapter lifecycle coverage, exact terminal-zero evidence, and focused
verifier.

## Stream-half carrier prerequisite

Core now admits sender and receiver halves as move-only claims in the same
atomic `PortableCallEnvelope` transaction used for owners and borrows. Refusal
returns the exact source half for lossless rollback. Commit rotates the half's
claim to the destination generation while retaining the single Core stream
pair, queue, credit ledger and terminal occurrence. Focused Core evidence moves
a zero-credit sender to another generation and proves that a grant through the
receiver left in the source generation releases exactly that blocked send; the
inverse receiver move is also exercised.

The generated WIT carrier now accepts owned sender and receiver attachments and
returns the exact halves on refusal. Receiver refusal is consumed into typed
recovery, rolled back, used successfully in its source generation, and then
retried without cloning authority. Real Components in four distinct Stores
bootstrap one capability owner and two zero-credit stream pairs, keep both
receivers in the source Store, and move the senders into independently
scheduled Flow and Query destination Stores. Both sends are observed blocked
at once. The first grant releases and receives only `first`, while `second`
remains pending until the second grant; exact values and order prove no loss or
duplication across the two independent stream occurrences. This does not claim
that one Component Store issued two concurrent sends on the same stream: the
synchronous guest actor cannot begin a second host import while its first send
is suspended. Core separately proves the authoritative same-stream behavior
with two ordered waiters: one credit releases only `first`, and a second credit
releases `second`. Cancelling the FIFO head promotes the exact tail item, and
private waiter slots are reused after cancellation rather than imposing a
stream-lifetime allocation budget. Allocation refusal consumes its by-value
packet but leaves queue, credit, waiter order and ledger unchanged; a later
independent send can reuse the released slot. A second acceptance race disposes the receiver owner and
capability provider concurrently; one Core terminal occurrence wakes the
blocked sender with the stable `StaleOccurrence` identity and all Store ledgers
reach zero. Focused Core evidence attaches one cleanup counter and receipt to a
stream: close and provider release join the same barrier and publish exactly
one cleanup outcome. No process-global stream table, numeric authority ticket
or cloned half implements this path.

Same-Store serialized reentry remains a deliberate structured refusal. It is
not a missing transfer table: supporting recursive continuation would require
an explicit guest continuation contract or an official Wasmtime facility that
can safely resume the suspended call while preserving single Store ownership.
No numeric token, process-global table, second Store owner, JSON bridge,
permission layer or budget layer may substitute for that seam.
