# Portable capabilities are generation-owned Core occurrences

Status: accepted as an experimental sibling seam

This decision records an experimental sibling seam, not a released Rust
interface. Native, V8, and Wasm generated adapters now prove the full
interoperability matrix. Its vocabulary remains behind `internal-api` and
`experimental-foreign` until the combined Rust-owned DSH campaign acceptance
promotes it.

A portable capability is an exact versioned `PortableContract` plus one
Runtime-local occurrence issued by an exact provider Fiber generation. Core is
the sole authority for occurrence identity, the current move-only owner claim,
generation-scoped borrows, operation admission, stream credit, cancellation,
and terminal accounting. Executors retain only typed or opaque local
representations; they never own a resource registry or availability table.

Cloneable `ValuePacket` graphs never contain capability identity. A generated
capability-bearing contract uses a non-cloneable envelope containing the
validated value graph and explicit owned claims. Moving a claim rotates its
Core owner identity and consumes the source representation. Borrowing creates
no owner copy. Contract mismatch, a missing or duplicated owned claim, a
foreign Runtime claim, and a malformed value graph fail before provider work.
Envelope composition and consumption failures return typed move-only recovery
values. They do not rotate a refused claim or make the original envelope
unreachable, so callers can correct the shape or release every claim.
Pre-commit call recovery can be consumed into the original packet and ordered
staged transfers/borrows. This is the only executor-facing decomposition:
transfers remain move-only and must use their existing rollback operation to
restore a source representation; dropping the recovery releases them.
Initial conversion follows the same rule: rotation refusal returns the exact
unrotated owner. Generated adapters that remove a local representation before
conversion must restore that same representation on every refusal.

An owned claim is bound to one exact owner Fiber generation as well as its
original provider generation. Core commits an owner-generation cleanup
obligation beside the provider resource obligation. Staging a move consumes
only the adapter representation: the source generation and its journal remain
the authoritative pending owner until commit. Dropping an abandoned stage
claims that same owner obligation and releases the occurrence; rollback returns
the unchanged source-bound owner.

Transfer commit acquires source-owner, destination-owner and provider
generation gates in one deterministic Fiber order, then moves the exact owner
cleanup obligation between generation journals and rotates the claim once.
Contract, Runtime, occurrence and all three generations are revalidated at
that commit boundary. A source, destination or provider terminal winner has a
distinct refusal and cannot steal, leak or rebind the claim. Destination
restart therefore makes the committed owner stale and its journal cleanup
joins the original provider resource barrier; it never attaches to the
replacement generation.

Every future operation and stream is admitted under the exact consumer and
provider generation gates, then commits its cancellation and join obligation
to the original provider generation journal. Provider teardown cancels and
joins admitted futures and closes streams before crossing its terminal barrier.
Admission and resource close also share the occurrence's one lifecycle state:
admission inserts one exact live child while the resource is open, or close
marks it closed and atomically takes the complete child map. No child can be
registered after that drain begins. Child terminal cleanup removes its exact
map entry and provider-journal token; there is no append-only weak history.
A dropped caller and provider teardown race to remove the same journal
occurrence, so exactly one path aborts and joins the callback task. Each stream
send, receive, and credit grant re-enters the bilateral generation gate at its
commit point rather than relying on an earlier liveness observation. The gate
reports whether the consumer or provider failed, so consumer replacement is
always `StaleGeneration` and provider replacement is always `StaleOccurrence`.
Each stream half also owns an obligation in its holder's exact generation.
Call admission moves the obligations and rotates the half claims under the
same gates. Holder retirement joins the stream's terminal cleanup. Dropping
the receiving half cancels the stream and wakes blocked producers. Dropping
the sending half lets the receiver drain committed items and then observe EOF.

A stream producer must consume explicit Core-owned credit before committing an
item; adapters may not hide unbounded queues behind delayed polling. Explicit
release and provider teardown race through the same exact cleanup occurrence.

Stream sender and receiver halves are move-only exact-generation claims.
`PortableCallEnvelope` may stage either half beside resource transfers and
borrows. The portable-call commit locks every source, provider and destination
generation, validates the one authoritative stream occurrence, rotates only
the selected half claim, and installs the destination generation as its new
owner. A precommit refusal returns the original half through
`PortableCallRecovery`; no claim is rotated and the source adapter can restore
the same opaque Store representation. The move never duplicates pair identity,
credit, queued items or terminal state: those remain in the original Core
stream occurrence. Store-local representations never become Core identity.

Resource cleanup first closes its admission state, then cancels and joins every
admitted child operation before retiring its resource count; explicit release
therefore has the same completion barrier as provider teardown.

Capability endpoints also retain the provider generation's opaque execution
domain in Core. A borrow retains the consumer generation's domain, and an
atomic call transfer installs the destination generation's domain beside each
admitted borrow. Before `start`, stream creation, or explicit owner release can
run adapter work, Core compares those opaque domains. A serialized domain
refuses self-reentry with `ExecutionDomainReentryUnsupported`; a missing
binding fails closed. Reentrant domains and distinct serialized domains remain
admitted. Executors cannot inspect or compare domain identity themselves, and
the domain is neither occurrence identity nor lifecycle authority. Provider
generation teardown remains allowed to run its Core-owned cleanup after guest
execution has returned to the executor scheduler.

Resources, operations, and streams use one Core terminal-occurrence protocol:
admission publishes the journal token and optional callback task readiness,
one winner executes cleanup, and every other terminal claimant waits for the
same cleaned-state barrier. Readiness and completion are retained watch state,
not edge-triggered notifications, so publication immediately before a waiter
subscribes cannot lose a wakeup. A resource remains counted and keeps its exact
child registrations until every child has joined and its cleanup barrier is
about to publish. Explicit release must also join this barrier when provider
teardown already removed the resource token.

Callers may retain a read-only terminal receipt before dropping a staged
transfer or started operation. The receipt contains only completion state: no
occurrence identity, Fiber, owner claim, callback, cancellation operation, or
other control authority. It makes implicit Drop cleanup deterministic without
keeping the authority alive.
The receipt observes one retained combined barrier state, published only after
both the cleanup outcome and provider-journal replacement removal are complete;
observing successful cleanup alone is not terminal completion.
Terminal ownership has two distinct completion paths. If explicit cleanup
replaces the journal entry, completion is published only after that replacement
is removed. If provider drain already claimed the original cleanup, the
capability waits for the original Effect entry's generic cleanup-return
receipt. The Effect framework publishes that retained acknowledgement only
after `execute_cleanup` has returned (including contained error or panic), or
after an unexecuted claimed entry is retired. Capability cleanup itself cannot
publish this outer fact. A failed replacement attempt therefore waits for the
provider-owned Effect acknowledgement, avoiding both early receipt completion
and a circular wait on the provider barrier.

After a terminal claimant replaces the provider-journal token with the shared
completion barrier, Core transfers the claimed cleanup to its framework-owned
completion runtime. The caller awaits only retained completion state. Dropping
an explicit-release, successful-operation-finalization, or stream-close future
therefore cannot abandon cleanup, joining, accounting, or completion
publication. The replacement obligation keeps provider generation teardown
behind that same barrier until detached cleanup removes it.

The retained terminal state is a definitive `Result`, not a success-only
flag. Cleanup return failures and contained panics retain Core's original
`EffectFailure` category and diagnostic, wake every caller and generation
waiter, and surface to explicit callers as the source of
`PortableCapabilityError::Cleanup`. The cleanup owner publishes and reports
that failure exactly once through Core's canonical cleanup reporter before the
replacement obligation is removed. A parent resource may propagate a child
failure without reporting it again. Failure therefore cannot strand a journal
replacement, a provider terminal barrier, or terminal accounting.

Each cleanup has two ordered phases. Core first runs the fallible or
guest-controlled phase through the existing `execute_cleanup` containment
boundary. It then runs one Core-owned infallible finalizer regardless of that
outcome. The finalizer removes exact child registrations, drains stream items
and credits, retires ledger occurrences, and publishes the retained result.
An atomic finalizer claim makes a second execution wait for the first rather
than repeating bookkeeping. Retained failures share the same `Arc` source
identity across all waiters; `EffectFailure` itself remains non-cloneable and
has no new equality contract.

The fallible phase is supplied through the move-only
`PortableCapabilityCleanup` sibling seam. Resource issuance, operation
invocation, and stream opening each consume one cleanup and attach it to that
exact occurrence before admission. The generated native, V8 and Wasm adapter
vertical slices use the same move-only construction rather than inventing
executor-local teardown. This type is reachable only with both
`internal-api` and `experimental-foreign`, is absent from the supported facade,
and does not make `PortableCapabilityError` cloneable. Retained cleanup results
share only the internal `Arc<EffectFailure>` source.

The capability ledger is observation only. One lock publishes a coherent
snapshot of live resource, operation, stream, queued-item, and available-credit
occurrences; it cannot
create, discover, rebind, or control them. There is no permission, grant,
allowlist, policy budget, filesystem restriction, implicit conversion, or JSON
bridge in this model.

The first admitted evidence was a generated native Rust adapter covering
move/borrow, explicit release, caller/provider future cancellation,
one-credit backpressure, stale replacement behavior, and exact terminal zero
accounting including queued items and credits. Repeated operation completion
and stream open/close return both child maps and the provider journal to their
resource-only baseline. V8 and Wasm preserve those same occurrences. T128
completed the generated cross-language permutations, transfer/refusal races,
stream ordering and backpressure, cancellation, restart, Harness shutdown,
and terminal-zero evidence. The seam remains experimental until the combined
Rust-owned DSH campaign acceptance promotes it.

The first V8 evidence mapped actor-local opaque representations onto these same
Core occurrences. It proves one-shot owner movement, generation-scoped borrow,
explicit owner/reference/stream cleanup, and one-credit stream backpressure in
a real plugin. The actor stores no availability or cancellation truth and
never exposes Core occurrence numbers to JavaScript. The later generated
provider adapter and scheduler prove V8 callbacks without recursive inline
dispatch or an actor-local resource registry.

Each V8 owner representation also owns the exact actor callback registration
used by its Core endpoint. Explicit release first joins Core's occurrence
barrier and then removes only that callback; instance teardown is merely the
fallback. Stream sender and receiver representations carry one common
actor-local pair identity. Close validates that both handles name the same
instance and pair before atomically removing either representation, so a
missing or crossed handle cannot damage a live stream. Core's existing
experimental ledger counts sends currently waiting on zero credit, and the V8
actor snapshot projects only actor-local owner, reference, sender, receiver and
provider counts. The guest API remains only send/grant.

The focused backpressure test owns one exact Runtime root and reads that
Runtime's immutable Core ledger through the existing internal captured-context
authority. No Runtime observer value, collection, equality, aggregation or
topology operation is exposed to the adapter. Removing the test observation
changes no protocol result or scheduling behavior.

The earlier Wasm architectural stop is resolved for the implemented vertical
slice. Core's move-only call carrier atomically admits transfers and borrows,
the generated WIT adapter represents owner/reference/operation/stream values
as Store-local opaque handles, and distinct Stores make progress through the
same Core occurrences. Those handles are representations only: Core claims,
generation journals and terminal barriers remain authoritative. Pre-commit
refusal returns consuming recovery values so the source Store can roll back the
same owner occurrence without cloning authority. Same-Store serialized
reentry is refused structurally instead of deadlocking.

After a generated terminal import extracts an owner, operation or receiver,
the Wasm Store—not the cancellable import future—owns the Core cleanup task and
its retirement lease. Completed tasks remove themselves from a Store-local
pending set whose opaque identities are reused. Store teardown joins the same
set before dropping the Store. Identity exhaustion is checked before active
representation extraction, so refusal leaves authority and accounting intact.

The initial Wasm slice did not complete every T106 capability permutation.
Real Wasm evidence runs two independently scheduled cross-Store stream occurrences
and proves their credits/items remain isolated. Core separately proves two
ordered send waiters on one stream are released one per credit. A synchronous
Component Store cannot issue its second send while the first host import is
suspended, so no real-Component same-stream concurrency is claimed. Competing
receiver/provider termination joins one Core receipt and cleanup. T128 covers
cleanup error/trap mapping, interrupted teardown, and every generated
cross-language provider/consumer path. Real generated Wasm evidence races
one pending operation against provider teardown and consumer interruption,
observes one terminal retirement, awaits its read-only Core receipt, preserves
the stable stale-occurrence result, and
proves retained owner/reference/operation/stream representations do not rebind
after provider restart. Fresh same-contract claims from the restarted provider
still start and complete through its replacement occurrence. The focused Wasm
history is recorded in
[the Wasm capability report](../prototypes/t106-wasm-capability-stop.md), and
the current complete matrix is recorded in
[the T128 report](../prototypes/t128-portable-capability-matrix.md).

The stream's FIFO waiter identities are private reusable slots, not capability
identity or a lifetime budget. Commit and cancellation return a slot before
waking successors. If the finite representation space is wholly occupied,
admission consumes its by-value call argument but does not enqueue it, consume
credit, create a waiter, or mutate ledger state. Freeing one waiter makes that
exact slot available for a subsequent independent send.
