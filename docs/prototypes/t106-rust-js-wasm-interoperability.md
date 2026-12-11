# T106: Rust, exact JavaScript and Wasm interoperability

Issue: `isning/mygo-int#106`

Status: the Core portable Service endpoint and generated native Rust, V8 and
Wasm consumer/provider adapters prove the complete 3x3 Service graph. The
portable Event slice proves generated native query and Around behavior with a
single-use `Next`, plus real V8-to-native, native-to-V8, Wasm-to-native,
native-to-Wasm and the complete query provider/consumer 3x3 matrix through
Core's EventStore. Generated native, V8 and Wasm capability vertical slices
now use the same Core occurrences. A real generated Rust Component also
registers Around and calls Core's single-use `Next` through an invocation-owned
WIT resource. The complete cross-executor Around matrix and the generated
capability 3x3 matrix are now proven. Final DSH-wide combined acceptance remains
separate from these portable protocol matrices.

## Portable Event and Next slice

Core now binds runtime-named portable Events in the existing `EventStore` with
exact binary argument and output `PortableContract` identities. The same store
owns listener ordering, `ListenerOptions`, routing, role preflight, exact
occurrence claims, observation, and generation cleanup. Dispatch uses the
existing query and waterfall implementations over validated `ValuePacket`
graphs; there is no parallel dispatcher or adapter availability state.

The canonical `contracts.schema.mjs` AST supplies the Event runtime name,
versioned argument/output schemas, stable codec/domain error identities, and
native binding names. The generator emits
`fixtures/portable/lookup.event.json` as a compatibility and
reproducible-hash artifact rather than a declaration source.
`scripts/generate-portable-event.mjs` deterministically emits checked-in native
Rust, JavaScript and Wasm bindings with the same binary SHA-256 contract
identities and explicit non-JSON codecs; `--check` rejects any stale output. An
independent Rust test hashes the generated semantic contracts and compares both
the Rust contracts and JavaScript descriptor arrays. Generator discrimination
strips Rust and JavaScript digest syntax independently and still requires
schema, Event-name, contract-interface, and error-identity
changes to alter executable binding output. JavaScript codec failures carry the
IR-declared stable code and message rather than a host-invented `TypeError`.

The generated native binding supplies the Event name, both contracts, and
explicit codecs. Focused evidence proves sequential responder order,
first-answer short circuit, same-name contract mismatch before callback work,
exact listener removal, stale caller-generation refusal, Around onion behavior,
and at most one successful call shared by every clone of one opaque `Next`.
Generated codecs apply every declared schema constraint on both encode and
decode; a focused external-provider path returns a graph-valid but
schema-invalid output and the native consumer rejects it with the IR-declared
identity. A panicking downstream Around listener proves that the original Core
invocation classification and diagnostic pass through `PortableNextError` and
`PortableAroundFailure` without becoming a domain or codec error. Native codec
failures retain their stable IR-declared code and message when an Around handler
or output encoder fails. Native `Context` captures one exact `ForeignContext`
capability and then uses the same query, Around, and waterfall implementations
as foreign callers; there is no parallel adapter dispatcher.

The V8 host projection is a lossless classification boundary rather than a
string wrapper: `staleGeneration`, `contractMismatch`, `invalidPacket`,
`listenerDomain`, and `listenerPanic` retain the
available stable code, message, and diagnostic. A missing actor-side Context
projects as `staleGeneration`. JavaScript codec rejection happens before
dispatch and retains the IR-declared `PortableEventCodecError` name, code, and
message. Invocation failures carry an actor-local opaque receipt mapped to the
original Core listener occurrence. Receipt resolution consumes that mapping
exactly once; closing its owning instance drops any unconsumed mapping, and
the terminal resource ledger includes pending receipt mappings.
The V8 surface now also registers generated query and Around listeners. Each
callback stays actor-owned while Core owns the listener occurrence and dispatch
ordering. Around receives an opaque invocation-owned `Next`; the actor retains
the capability only for that callback, Core enforces one successful use, and a
downstream `InvocationFailure` is returned by an opaque receipt rather than
reconstructed from JavaScript strings.

The first cross-language Event cell uses a real generated JavaScript module in
the existing V8 actor. Its generated descriptor carries the Event name and both
binary contract identities, and its packet codec calls one generic Host op.
That op invokes `ForeignContext::query_portable`; listener order and
first-answer short circuit therefore remain Core EventStore behavior. Focused
evidence loads two generated native responders, dispatches from V8, observes
both callbacks in Core order and the second answer, then disposes both Fibers
and closes the actor with zero instance, Context, isolate-handle and thread
accounting. There is no JavaScript Event registry, name-only lookup or JSON
transport.

Focused native-to-V8 evidence registers a V8 query listener, disposes it and
observes a Core query miss, then registers a V8 Around listener and observes a
native waterfall's onion result. A second Around callback calls the same opaque
`Next` twice and receives Core's single-use refusal. Disposal removes each Core
registration and the actor reaches zero callback/Next/instance accounting.
Another focused case enters a V8 callback whose Promise remains pending,
cancels the native query, and proves that the actor abandons that invocation,
disposes the listener generation, and serves a later generated listener in the
same compatibility domain. The cancellation signal is carried by the
executor-owned invocation future; it is not a JavaScript authority or Event
registry.

The current single-thread compatibility domain cannot recursively enter V8
while an earlier V8 Event callback awaits `Next`. A second listener owned by
the same domain is therefore refused before it is queued. The adapter reports
that refusal as structured `ExecutorLifecycle`; Core contains it as the
original listener receipt plus `InvocationFailureKind::Panic` and the executor
diagnostic. It is an explicit lifecycle boundary, not a returned domain error,
timeout, or second dispatcher: Core still selects the listener and preserves
the exact occurrence that failed through the original invocation path.
Focused two-listener evidence proves the refusal completes instead of
deadlocking. Supporting recursive cross-V8 `Next` requires an actor scheduler
that can suspend and resume isolate work without creating another Event
authority.

Generated V8 and Wasm waterfall consumers now use an executor-owned,
generation-scoped suspension. Core retains the original EventStore waterfall
future until it requests the mandatory guest tail. The executor returns that
transformed packet to the existing isolate or Store turn, then consumes one
opaque suspension to resume the same Core future with the generated tail
result. Focused RED/GREEN evidence distinguishes this from precomputation:
`v8:tail:native-after` was wrong, while the retained invocation produces
`v8-tail:native-before:v8:native-after`; the real Component proves the same
ordering with `wasm-tail:native-before:wasm:native-after`. The suspension is an
exact-generation Effect occurrence, so disposal or restart stales it and Core
remains the only Event registry, dispatcher, listener-ordering authority, and
owner of `PortableNext`.

When downstream work belongs to native Rust, V8 Around does execute `Next`.
The adapter keeps Core's downstream `InvocationFailure` behind an opaque
receipt, so a native panic returns with the original `Panic` kind and exact
listener-occurrence identity and diagnostic after crossing V8; JavaScript
never reconstructs that failure from its message.

A real Rust Component now imports the generated Wasm query binding, sends its
typed text packet through the WIT `portable-event` interface, and reaches a
generated native responder through `ForeignContext::query_portable` and Core's
authoritative EventStore. The answer returns through the same binary contract
and packet codecs and is observed through the existing Core Service. A second
Component command uses the generated incompatible descriptor and observes the
original Core contract-mismatch classification before listener work. Component
disposal retires the Store and generation resources through the existing Wasm
lifecycle path.

The same Component also registers a generated query responder. The host
projects that callback directly into `ForeignContext::on_portable_query`; Core
owns its listener occurrence, ordering, exact contract identity and generation
cleanup. Native Rust and a real generated V8 query consumer both reach this
Component responder through the authoritative EventStore. The Component
decodes arguments and encodes output with the generated non-JSON packet codec,
and its returned domain error retains the exact generated code, message,
failure kind and Core listener occurrence. Disposing the Component removes the
listener and retires its Store and generation resources through the existing
Wasm terminal barrier. The initial registration binding returned only success
or a structured error. [T127](t127-portable-event-listener-capability.md) added
a Store-local resource that carries the original Core removal control. A
generation-keyed observer projection contains only currently live Core
listener registrations: restart removes the retired generation before adding
its replacement, and Store teardown removes the final entry. Focused evidence
compares failures before and after restart with those exact, distinct
registration identities and observes an empty projection after disposal. A
focused in-flight callback spins inside the real
Component; the generation-scoped hard interrupt enters Core disposal, settles
the query, withdraws the listener and returns the complete Wasm resource ledger
to zero. A real Component trap remains Core `InvocationFailureKind::Panic`
with its Wasmtime diagnostic; only a structured guest `GuestError` becomes a
portable domain `ReturnedError`. Registration also retains Core's structured
refusal: either side of the dispose race maps to stale generation, while an
actual Event contract conflict remains contract mismatch. There is no
Wasm-side Event registry or name-only dispatcher.

The generated Wasm decoder applies the IR's output-shape and
`forbiddenExact` constraints and returns the IR-declared stable code/message.
A raw foreign responder deliberately returns the graph-valid forbidden value;
the real Component rejects it in generated code. Invocation failures carry a
Store-local opaque WIT receipt whose host entry retains Core's original
`ListenerRegistrationId`; the focused test compares it with the responder's
correlation-only occurrence identity. The receipt grants no invocation or
removal authority and drops with the guest error value. Contract-mismatch
evidence also asserts that responder callback work remains at zero.

The canonical Component WIT now exposes an opaque, Store-local continuation
resource. A real generated Rust Component registers Around in Core's EventStore,
calls the remaining native tail, and observes Core's deterministic second-call
refusal. The host resource contains the original `PortableNext`; its numeric
representation is Store-local only. Restart replaces the registration without
retaining a continuation, and hard interruption cancels a pending native tail,
drops the Component Store, and returns Core and Wasm ledgers to zero. Downstream
domain diagnostics, panic classification, and generated codec identity survive
the round trip. Generated V8 and Wasm consumers also resume an invocation-owned
native waterfall tail, including structured domain/codec failure and contained
runtime throw/trap settlement. The combined Loader matrix now proves all nine
cross-executor Around cells through distinct V8 domains and distinct Wasm
Stores. Recursive same-domain V8 execution remains deliberately unsupported.
Each Around cell directly proves onion order, typed same-handle `AlreadyUsed`,
the original downstream domain/codec/panic classification and exact selected
listener receipt, stale old registration control after restart, a distinct
usable replacement registration, healthy-peer isolation, and terminal-zero
accounting. Plain V8 runtime throws cross generated Query and Around adapters as
a structured runtime-panic outcome; Core alone normalizes that outcome to
`InvocationFailureKind::Panic`, preserving the selected occurrence and the
original diagnostic without message parsing.
Actor termination, cancellation, unavailable channels, and stale actor-local
instances use a distinct structured lifecycle outcome which Core contains as a
listener panic with the exact occurrence, rather than a generated domain error.
Focused V8 Query and Around evidence distinguishes an unavailable command port
from a completion channel that closes after admission and retains each original
executor diagnostic without rewriting it.

## Implemented Core slice

Core now owns a versioned `PortableContract`, validated non-recursive
`ValuePacket`, `PortableServiceEndpoint`, and exact-occurrence
`PortableServiceRef`. Portable publications use the existing `ServiceStore`,
realm selection, generation gate and Effect cleanup. Request and response
packets are validated outside store locks, contract mismatch is rejected before
callback work, and the complete packet node table is checked iteratively.
Every admitted invocation is an exact provider-generation journal occurrence:
teardown cancels and joins it through the existing drain barrier, while refused
or stale admission starts no callback work. A retained reference becomes stale
after provider teardown.

`cordis-executor` exposes only adapters onto that Core capability. The
`portable_service` integration test uses two real foreign Fibers and a callback
whose response cannot be produced by packet copying; it also proves mismatch
and malformed-packet callback counters remain unchanged and teardown stales the
resolved occurrence.

The experimental native adapter gives generated Rust bindings one explicit
target. `NativePortableService` supplies the exact Service name, binary contract
identity and non-JSON request/response codecs. `NativePortableContextExt`
captures an ordinary native Plugin Context's exact generation, then publishes
or resolves the existing Core occurrence. The `portable_native` test proves
only the Rust-to-Rust cell: typed request/response behavior, mismatch and
semantic decode refusal before handler work, and staleness after provider
disposal.

The generated V8 consumer binding and Rust provider codec are derived
reproducibly from the request and response records in the canonical
`contracts.schema.mjs` AST. The generator emits
`fixtures/portable/echo.contract.json` as a compatibility and
reproducible-hash artifact rather than a declaration source.
`scripts/generate-portable-echo.mjs --check` rejects stale derived artifacts
and verifies that changing a schema field changes both codecs. The binding
carries the generated semantic identity and an explicit non-JSON
packet codec. It resolves once through the consumer Fiber's
`ForeignContext`, retains the Core-issued exact occurrence handle, and never
re-runs availability lookup during invocation. Withdrawal or replacement
therefore makes the retained binding stale rather than rebinding it.

The V8 boundary projects every Core portable failure as a structured
`PortableServiceError`: classification and Service identity remain distinct,
provider failures retain their stable code and message, and provider panics
retain their diagnostic. It owns no registry, dispatcher or availability map.
`portable_v8` proves the Rust-provider to JavaScript-consumer cell with a real
V8 module, real Core callback work, byte and record packet values, structured
domain failure, ordinary Fiber disposal and actor shutdown. The `serde_v8`
operation boundary is structured transport, not a JSON bridge. The existing
executor-local JavaScript object-identity lane remains unchanged.

The generated V8 provider uses the same contract source and codec. Its apply
generation publishes one actor-owned callback through the ordinary Core
portable occurrence. Core admission still owns every in-flight callback; the
adapter's cancellation-safe completion claim prevents provider disposal from
crossing its terminal barrier while V8 work remains actor-resident. Callback
records are removed with the exact instance and included in the actor resource
ledger. One dispatcher function is installed with the Host facade; invocation
records are inserted and removed explicitly, so calls do not add modules or
retain request literals and callbacks in the isolate module map. An
actor-client crash registry owns every queued or in-flight portable completion;
normal retirement and caught actor panics drain it exactly once before the
terminal actor snapshot is published. Its pending map and published live count
change under one lock, so completion and crash draining cannot underflow or
leave a residual count. `portable_v8_provider` proves repeated
JavaScript-provider to Rust-consumer calls, structured domain failure,
retained-reference staleness across provider replacement, and terminal cleanup.
The focused actor crash test issues a real native-consumer call through the
Core portable occurrence, waits until its provider callback is actor-resident,
then triggers a caught actor panic. The call completes with
`portable/js-actor-crash`; provider disposal crosses the Core terminal barrier,
withdraws the Service and joins the actor with zero portable invocation,
isolate-handle and thread accounting. JavaScript provider and consumer use
separate compatibility-domain actors in one Core Runtime. This avoids a
reentrant shadow dispatcher while exercising both real generated V8 adapters
and the same authoritative Core occurrence. Same-actor self-invocation remains
unsupported and is not needed to establish the JavaScript-to-JavaScript pair.

The generated Wasm consumer is derived from the same canonical echo contract
as the native and V8 adapters. The Component imports an official project-owned
`portable-service` WIT interface whose contract carries the exact binary
SHA-256 and whose packet graph maps every currently portable Core value node
without JSON or name-only lookup. `resolve` captures one Core-issued
`PortableServiceRef`; the Store owns the resulting Component resource and its
generation resource ledger. The active snapshot distinguishes the guest
resource from the retained portable reference; Store/Fiber teardown returns
both to zero. Invocation delegates to that retained occurrence, so provider
withdrawal and replacement return the structured `stale-occurrence` error
rather than rebinding. Consumer-generation refusal is separately projected as
`stale-generation`, never as an adapter failure. The adapter owns no registry,
availability cache, dispatcher, permission layer, budget or filesystem policy.

`portable_wasm` proves the native-Rust-provider to Wasm-consumer cell with a
real compiled Component. It observes non-synthetic text and byte results from
the native callback, withdraws the provider, installs a replacement, and then
proves that the retained Component resource reports staleness without invoking
the replacement. Component disposal drops the imported resource through the
ordinary Store and Fiber terminal barrier; the exact Wasm Store, instance,
future, stream, handle and resource ledger returns to zero.

The canonical fixture build runs the Wasm binding generator stale check before
compiling the Rust Component. The stage verifier includes `portable_wasm`,
independently hashes the canonical contract bytes, and compares that digest to
the generated Wasm binding. Its schema-change check removes the digest before
comparison, proving that request shape changes alter the executable codec
rather than only its identity token.

The portable WIT also exposes generated provider publication. During guest
activation the Component supplies its callback id, exact Service name and
contract. The host adapts only that callback to a `PortableServiceEndpoint`;
the existing Core provider-generation journal owns the occurrence and every
admitted invocation. The endpoint holds a weak actor reference, so it cannot
extend the Store or generation lifetime. The actor executes the real guest
callback, preserves guest domain `code` and `message`, and projects a guest
trap through Core's structured provider-panic boundary.
`portable_wasm_provider` proves the Wasm-provider to native-Rust-consumer cell,
exact retained-reference staleness across provider replacement, structured
domain failure, ordinary disposal and zero Store, instance, future, stream,
handle and resource accounting. A second test runs a real guest provider
callback until it is actor-resident, then uses the caller-owned exact-generation
control to hard-interrupt it; the invocation settles, the provider Fiber reaches
`Disposed`, the Service withdraws and every Wasm resource counter returns to
zero.

## Complete Service matrix

`portable_matrix_t106` constructs one real `PreparedTargetCatalog`, one D7
`LoadPlan`, and one authoritative outcome set containing the actual generated
provider, consumer, and mismatch target for every cell: 27 catalog bindings in
total. The plan applies one shared realm label per cell, so all nine provider
and consumer pairs coexist as Active Fibers in one Core Runtime without a
parallel registry. Catalog identities, plan entry identities, and outcome
Fibers are the identities used by the assertions; the test does not spawn a
second set of matrix plugins from the root Context.

Every one of those 27 real targets requires its exact generated occurrence
configuration through `PluginRequest::config`: schema, cell, role, language,
resolve key, and adapter behavior are validated before a `PreparedPlugin` is
returned. Provider behavior and Wasm activation commands are derived from that
validated value. Focused corrupt-config loads use the actual Rust, V8, and Wasm
provider bindings and fail at `OccurrenceConfig` before any target Fiber or
callback exists; there is no decorative corruption-only target.

One parameterized semantic assertion set is then applied to every real
provider/consumer permutation. Each cell uses the generated native, V8, or
Wasm adapter for its selected language and proves the same record/text/bytes
success, structured provider domain error, contract mismatch before callback
work, Service withdrawal, retained-reference staleness without rebinding,
healthy replacement isolation, and cleanup. Providers and consumers are real
Fibers; language labels select adapters only and do not simulate an endpoint.
The shared evidence records the initial and replacement Core
`ServicePublicationId` for all nine cells, requires them to differ, observes
the retained old reference fail as stale, and only then accepts a successful
call made by a restarted consumer through the replacement occurrence. This
distinguishes replacement from replaying the old provider and proves the stale
call did not invoke either handler.
After the simultaneous-activity checkpoint, each cell restarts and drains its
catalog-loaded outcome Fibers. V8 actor and Wasm resource observations supply
the cleanup result consumed by the same assertion set; no Service remains
visible and the Runtime contains only its permanent root Fiber.

The Wasm activation-cancellation evidence now waits on a lossless `watch`
state carrying a monotonic revision and the current Store count. Creation uses
an at-least condition and destruction an at-most condition, so a state
published before subscription or a count that crosses the requested threshold
cannot lose the wakeup. Focused evidence covers both cases without a timeout,
polling sleep, or scheduler-speed assumption.

## Complete Event query matrix

`portable_event_matrix_t106` constructs one real `PreparedTargetCatalog`, one
`LoadPlan`, one `LoadOutcome`, and one Core Runtime for all nine query
provider/consumer permutations. Its nine catalog targets are cell
orchestrators. Each orchestrator is an ordinary Loader outcome Fiber whose
`apply` starts one real generated provider Fiber and one real generated
consumer Fiber for the selected native Rust, exact V8, or real Wasm Component
adapter. The nested Fibers are deliberately not presented as top-level
`EntryOutcome`s.

The orchestrator adds one real native responder that returns `Miss` before the
selected provider. The selected consumer must therefore observe Core's
listener ordering and query short-circuit: the probe runs once before the
successful answer and once before a structured provider failure, while no
later responder runs. Each selected language's real consumer adapter performs
a second structured domain-failure query. Native Rust retains the original
listener registration, V8 receives an actor-local opaque receipt mapped to
that registration, and the Component receives its Store-local WIT receipt
mapped to the same Core occurrence. Classification, generated code, message,
and receipt cross the actual adapter; the orchestrator does not replace
foreign consumers with a native lookup. The Component explicitly consumes its
owned WIT receipt and publishes the resulting Store-local token with its
failure output; the test resolves that token back to Core identity rather than
reading an unrelated observer receipt. Every adapter's resolved failure
identity equals the selected provider's captured registration, and all nine
provider registrations are distinct.

After those two dispatches, the orchestrator disposes both adapter Fibers and
the ordering probe, closes any V8 compatibility domains, and requires every
Wasm Store/instance/future/stream/handle/resource counter to reach zero. A
shared cell-admission mutex serializes the nine ordinary Loader outcomes while
their nested adapter Fibers exist. This is necessary because a query Event is
one intentionally ordered listener stream; unlike a Service slot it has no
provider realm. Concurrent providers would change the Event semantics by
allowing the first answer to intercept another matrix cell. The mutex controls
test lifetime only; it does not dispatch or select Events. No event-name fork,
input router, shadow dispatcher, or synthetic endpoint is used.

A separate test in the same suite builds a nine-cell matrix for generated
Around providers and generated waterfall consumers. Each cell uses the real
Rust adapter, an exact V8 plugin, or the real Wasm Component; V8-to-V8 uses
different compatibility domains and Wasm-to-Wasm uses different Stores. The
expected onion proves the provider's before/after transformation surrounds the
consumer language's real tail. Every cell directly reuses the same generated
provider and consumer paths to prove typed second-use `AlreadyUsed`, returned
domain and generated codec failures, contained provider panic, original
diagnostic and exact listener receipt. Restart exercises the old registration
control as stale, installs a distinct occurrence and repeats a healthy
waterfall before disposal. V8 actor and Wasm resource ledgers then reach zero.
Focused tests cover the executor lifecycle barriers without duplicating those
scheduler races in all nine semantic cells: native suspended-generation
cancellation and disposal; V8 cancellation, restart, disposal, shutdown, and
hard interruption; and Wasm cancellation, restart, disposal, shutdown, and
hard interruption. Each executor-specific path joins generation-owned work,
keeps its healthy peer usable where applicable, and reaches its terminal-zero
ledger before the verifier accepts the matrix.

The provisional Rust vocabulary remains unsupported behind
`experimental-foreign` and sibling internal gates. Core now provides the
portable Event/`Next` and resource/future/stream model with explicit credit,
cancellation and generation cleanup, and T128 proves the generated matrix. The
combined Rust-owned DSH workflow is verified separately by
[T117](t117-dsh-differential.md).

Core now owns the portable capability occurrence described by ADR 0045. The
generated V8 vertical slice maps only actor-local opaque integers to that Core
authority. JavaScript can move an owner once, borrow it for the exact plugin
generation, explicitly release the owner or reference, and open a Core stream
with explicit credit, send, receive and close. A real V8 plugin proves the
moved source is unusable, a second send remains uncommitted until credit is
granted, ordered receipt, explicit cleanup, coherent Core zero accounting, and
terminal actor zero accounting. The existing exact-JavaScript object lane is
unchanged; capability values do not implicitly convert into it.

The actor ties each provider callback to its exact owner representation.
Explicit release joins the Core terminal barrier before removing that callback,
and 64 issue/release cycles return both Core and actor provider accounting to
their active-Fiber baseline without relying on instance disposal or GC. Stream
ends share an exact actor-local pair identity: missing and crossed pairs are
rejected before either map changes, after which both original streams remain
usable. The focused test reads one Core send waiting on zero credit, one
committed item and no remaining credit through the exact single Runtime root
that it created. The actor snapshot contains only actor-local
owner/reference/sender/receiver/provider counts. The guest
still calls only send/grant and the same send completes after guest code grants
one credit. No Runtime observer value, collection, equality, aggregation,
topology identity or control operation is exposed to the adapter. A separate
two-Runtime check proves the actor-local counts remain truthful without mixing
Core ledgers.

V8 provider callbacks now run between distinct Compatibility Domains through
the Core occurrence. Reentry into the same serialized domain is refused before
enqueue with structured executor-lifecycle containment, which Core exposes as
the exact listener receipt, a panic-class invocation failure, and the original
diagnostic; no JavaScript-local dispatcher or availability table exists. The
Wasm Service slice likewise runs callbacks between distinct Store actors and
refuses same-Store reentry. These scheduler results do not by themselves
complete future, resource, or stream cells.

## Invalid proof removed

The former `interoperability_t106` test admitted native Rust, exact-profile
JavaScript and a real Wasm Component through one catalog and plan, but every
portable provider/consumer permutation ran through a test-local Rust
`GeneratedEndpoint`. Its event trace, `Next`, resource/future/stream counters,
backpressure, staleness and diagnostics were constructed by the test. Closing
the endpoint assigned its counters to zero. None of those assertions exercised
Core's ServiceStore, EventStore or generation Effect cleanup, and neither V8
nor the Component executed a portable provider or consumer callback.

Keeping that test would misstate simulation as cross-executor evidence, so it
has been removed rather than weakened or renamed.

## Existing evidence

The repository currently proves narrower, independent facts:

- `component_lifecycle`, `component_loader` and the Wasm stage tests exercise a
  real Component through `PreparedTargetCatalog -> LoadPlan -> ForeignPlugin ->
  Fiber`, including Core-owned typed Service/Event operations and generation
  cleanup.
- `service_object_identity` proves unchanged exact-profile JavaScript object
  identity against its pinned fixture digest and official oracle.
- the exact-JavaScript differential tests prove synchronous/reentrant Event and
  single-use `Next` behavior against pinned official traces.
- `portable_event_v8` proves generated V8-query to generated-native-listener and
  generated native-query/Around to V8-listener cells through the authoritative
  Core EventStore and exact Fiber cleanup. It
  also proves first-answer short circuit with an uncalled third responder and
  preserves structured contract-mismatch, listener-domain, and listener-panic
  classifications through `ForeignContext`, the executor adapter, and the V8
  host operation. It also sends a graph-malformed packet past the JavaScript
  codec to prove Core `InvalidPortablePacket`, and distinguishes a missing
  actor Context. A pending V8 listener proves caller cancellation, generation
  cleanup, and subsequent reuse of the same actor. The V8-originated query runs
  during activation while Core holds that
  generation's lifecycle slot, so this slice does not claim pre-call or
  capture-before-Core-commit closure races. Those require a real post-activation
  V8 invocation capability; activation-only fault injection would not exercise
  a legal lifecycle interleaving. The same suite also proves deterministic
  same-domain reentry lifecycle containment as a panic-class failure with the
  exact listener receipt, and exact native downstream `InvocationFailure`
  preservation through the opaque Next receipt.
- `portable_event_wasm` proves a real generated Wasm Component query reaches a
  generated native listener and that generated native and V8 queries reach a
  real Wasm Component responder through Core's EventStore. It preserves
  contract mismatch, exact listener-occurrence identity, listener-domain
  errors and generated codec failures, cancels pending Core listener work with
  its caller, hard-interrupts an in-flight Component listener through Core's
  terminal barrier, and returns to root-only Registry residency, an empty
  ServiceStore and a zero Wasm resource ledger after disposal or cancellation.

Those older facts alone do not establish a portable matrix cell. The generated
adapter tests plus `portable_matrix_t106` are the evidence for all nine Service
pairs.

## Combined D7 acceptance

Run the issue #106 acceptance with the following command.

```sh
cargo test --locked -p cordis-wasm-prototype --features test-support --test d7_load_plan_t106
```

The executable freezes one catalog and one plan. The plan loads the unchanged
JS identity and synchronous reentry fixtures alongside native Fibers and real
Wasm Components. The local JS traces are compared against the pinned official
checkpoints while portable targets share the same Runtime. A generated facade
invokes the JS-local provider through a versioned portable Service contract.

The combined run checks all nine provider/consumer pairs for Services,
Observer, Query, Mapper, Around, and capability transport. Each Event pair
uses catalog-backed provider and consumer Fibers. Its probe retires those exact
registrations before the next pair uses the same Event contract. A separate
injected consumer proves Pending-to-Active convergence, leaving the Service
matrix's retained-reference consumer live through provider restart.

The outcome joins cleanup for the full roster, including an admitted Wasm send
waiting for stream credit. The run verifies the empty ServiceStore, root-only
Registry, empty portable Event dispatch results, and drained capability and
executor ledgers. Full DSH acceptance is tracked in #193 and #228.

## Portable protocol coverage

Core now has a narrow language-neutral portable Event/`Next` seam. V8 uses it
for generated query dispatch, query listener registration, and Around/Next;
Wasm uses it for generated query dispatch, query listener registration, and a
real generated Around callback backed by an opaque continuation resource. The
query and Around 3x3 matrices are complete. Core has the portable
resource/future/stream occurrence,
credit, cancellation and generation-cleanup contract. Native Rust proves the
full lifecycle slice; V8 proves ownership and stream transport; the generated
Wasm vertical slice proves Store-local owner/reference/operation/stream
representations, distinct-Store transfer plus borrow, refusal rollback and
exact teardown. Core provides the transactional move primitive: staging
preserves the source claim, exact destination commit rotates it, and every
refusal returns consuming recovery for rollback.

The language-neutral Core transfer transaction is implemented and proven
through the generated adapters. The Store-owner scheduler prerequisite is
proven for Services across distinct Stores, with Core-private execution domain
admission documented in
[the scheduler receipt](t106-wasm-cross-store-scheduler.md). The generated
Wasm representation adapter does not make Store-local handles authoritative.
The exhaustive capability permutations, zero-credit blocking stream evidence,
cancellation winners, typed refusal and rollback, restart, Harness shutdown,
and terminal-zero paths are completed by the T128 matrix and its structured
manifest. The unchanged DSH plugin graph is covered separately by the
[T082 feature-stage report](t082-dsh-feature-stage-report.md) and
[T117 differential](t117-dsh-differential.md).

Tests must not represent language labels, host-side callbacks or test-local
counters as portable interoperability.
