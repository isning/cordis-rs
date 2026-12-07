# `cordis-js-4rc13-exact` disposable prototype

This crate is executable evidence for the pinned minimal ECMAScript exact
profile. The historical deviation matrix remains as the earlier prototype
baseline; the T054 conformance matrix below is the current fail-closed claim.

## T054 exact gate

`artifacts/exact-conformance-matrix.json` is the machine-readable T054 stage
report. It inventories all 293 R5 `mandatory-exact` rows: 193 belong to the
minimal profile (167 runtime and 26 type rows), while 100 Node/Node-types rows
remain visible but are explicitly out of profile. Every row is tied to its
pinned unchanged official-fixture digest and a passed entry in
`artifacts/exact-evidence-manifest.json`. Runtime rows require both the
unchanged full-public differential/zero ledger and the complete T036–T053
specialty suite. Loader utility, Realm and error rows additionally require the
discriminating loader behavior oracle; type rows require the real
official/target declaration compile. This closes all 193 minimal rows.
The 100 Node/Node-types rows remain inventoried as out of profile, and the
minimal-profile exact claim is true.

`verify.sh exact` first runs the complete crate suite and type differential,
then—and only after both commands succeed—writes a control-flow execution
receipt naming the completed stage IDs. The receipt is not a cryptographic
proof of execution: it records observed specialty test paths, unchanged R5
fixture hashes, loader probe/oracle hashes, and type inputs so the validator can
reject missing targets or drift. It regenerates and validates the
report, including pinned coordinates, bytes, classifications, per-row target
mappings and terminal-ledger status. Missing, failed or command-altered receipt
entries are tested to fail closed. The stop condition is any open minimal row,
byte/source/wrapper/ledger gate, or missing executed specialty evidence; Node
remains explicitly out of profile.

It now also contains the T025 V8 actor lifecycle proof, T026 shared-domain
lease proof, T027 virtual-module proof, T028 unchanged function-Plugin proof,
the T029 three-component-shape proof, the T032 explicit Context-construction
proof, and the T049 Config/Standard Schema proof. They advance engine
ownership, terminal cleanup, selected same-domain identity, the public
bare-module boundary and the public function, constructor and object component
shapes; they do not change the exact-profile matrix or claim later Context,
Service, or Event tickets early.

T040 through T043 add fixed-fixture Event compatibility evidence. Core owns every
registration, dispatch session and cursor. JavaScript retains only opaque V8
callbacks and the values those callbacks exchange; it has no shadow listener
table, registration claims or routing authority.

T050 adds an ESM identity conformance fixture over the same Compatibility
Domain. It advances same-domain module identity without changing the
exact-profile matrix or claiming another environment profile.

The experimental T106 generated portable consumer is a separate lane from
ordinary exact-JavaScript Service values. It sends an explicit binary contract
identity and non-JSON `ValuePacket` through one async host op; Core alone
resolves and invokes the exact occurrence. Current evidence covers only a Rust
provider consumed by V8. JavaScript providers, Wasm adapters, Events and
resource/future/stream capabilities remain unimplemented.

## Fixed baselines

- Cordis-rs: `cd540033487f62c1b574bffd39befb717afb8a35`
- P1 foreign-executor prototype parent: `5693c79b1c22b6a521028910cf45c548ebe8ed85`
- Cordis JS: `911b19dc13d7c48475ac015682be4d6677d31491`
  (`cordis@4.0.0-rc.13`)
- R5 fixture digest:
  `2d9b4d69cb6f6ddb253252a417449c9cd5e094c37249f37298271ccdef482824`
- V8 adapter: `deno_core@0.413.0`

## What actually runs

`fixtures/scenarios/context.mjs` and `fixtures/scenarios/modules.mjs`, plus the
four imported ESM modules, are byte-identical to R5. The source still contains
the bare `import { Context, symbols } from 'cordis'`. The official runner loads
those bytes through pinned Cordis JS; the compatibility runner maps only that
bare identity to `src/host.js` and loads every relative module as an ordinary
ES module.

The bridge keeps only wrapper-to-handle identity in JavaScript. Every
`new Context()` calls `cordis_core::Context::new()`, creating a distinct Rust
Runtime and root Fiber. Isolate derivation calls the public Rust isolate
operation. There is no JavaScript Registry, Service table, Event listener
table, Fiber graph, or Effect ledger.

The selected differential trace proves:

- independent roots, `Context.is`, public symbols, prototype derivation and
  the tested isolate metadata;
- cyclic ESM, top-level await, allowed dynamic import, and one module-cache
  identity;
- 20 repeated test domains and 30 release measurement domains all return
  Runtime, Context-handle, callback and resource counters to zero.

It does **not** prove arbitrary intercept semantics. The JS view matches the
fixture's metadata observation while Rust retains the source Context; the
matrix marks the row non-exact.

## T025 dedicated actor

`V8ActorExecutor` owns one `deno_core` `JsRuntime` on a named dedicated OS
thread. Core sees only the existing `PluginExecutor` / `ForeignPlugin` adapter:
one actor allocation becomes one ordinary Cordis-rs Fiber generation, and the
existing core Effect registration is the sole terminal-close owner.

The actor mailbox carries allocation, activation, close and shutdown commands.
V8 values, module records and the isolate never leave the actor. Its instance
map is an engine-allocation table, not a Registry, Service availability map,
listener table or Effect stack; no actor decision can activate, restart or
dispose a Fiber. The core-owned generation capability is checked before every
activation and old probes become stale across restart.

The focused lifecycle suite proves:

- unchanged P2 Context/ESM fixtures retain the checked official trace when the
  task runs on the actor;
- one prepared catalog binding enters the existing LoadPlan outcome and real
  Fiber lifecycle;
- restart creates a fresh actor allocation and generation capability;
- cancellation before delivery rolls back an allocated instance, while
  cancellation after delivery still reaches the core-owned close Effect;
- guest `TypeError`, actor-fatal failure and hard V8 interruption retain
  distinct phase/terminal diagnostics;
- a hard-interrupted isolate is retired, while a fresh actor still executes;
- normal shutdown joins the actor after isolate drop and reports zero domains,
  instances, Context handles, diagnostic generation handles, thread-safe
  isolate control handles and unjoined actor threads.

The guest-error module is the same source under Node V8 and target V8. A fresh
official error artifact is generated by `scripts/run-official-actor.mjs`;
`verify.sh actor` compares it byte-for-byte with
`artifacts/official-actor-trace.json`.

The `selected_fixture` workload is an acceptance probe over the already fixed
P2 sources. It is not the general JavaScript package contract.

## T041 bail and waterfall

`fixtures/scenarios/bail-waterfall.mjs` is copied byte-for-byte into the pinned
official Cordis oracle and loaded unchanged by the V8 actor. Synchronous
`bail` is a real core `query`: false, null and undefined miss, while zero,
objects and Promises answer without leaving V8. `waterfall` is a real core
Around chain driven by the same `SyncDispatchSession` abstraction. Each core
`Next` continuation advances to the next opaque guest callback or tail; the
guest values and Promise identities remain on the V8 stack.

The differential covers empty streams, order, fixed argument object identity,
false/null/undefined/zero, veto, synchronous throw, Promise rejection,
Promise identity, nesting, Fiber restart/stale generation handling and an
unhandled rejection at the actor activation boundary. Final shutdown asserts
zero domains, instances, Context/generation handles, dispatch sessions,
callbacks, registrations, isolate handles and actor threads.

The fixed T041 bridge itself registers only its two fixture event identities;
it does not establish T042 registration/routing compatibility, T043 listener
mutation, T044's general `next()` contract, or a general dynamic Event API.

## T042 listener registration and routing

`fixtures/scenarios/listener-routing.mjs` runs byte-identically against the
pinned official runtime and the V8 actor. `on` and `once` pass prepend, global
and once options into ordinary core listener occurrences. Core orders prepend
registrations and atomically consumes a once occurrence before yielding its
opaque callback handle to V8; nested dispatch, two concurrently live parallel
dispatches, synchronous throw and Promise rejection cannot restore or claim it
twice.

The fixture's Context extension chain is projected onto core Scope. A routed
Context is passed to core as `Routing::Scoped`; `EventStore` selects ancestors
and global registrations. The JavaScript `Context.filter` functions remain
opaque fixture values and never select listeners in the host module. Unscoped
dispatch remains `Routing::Unscoped`, and V8 retains the exact callback
receiver and argument identity.

Restart retires the old foreign generation and reruns the official trace with
a fresh generation. An unhandled throwing once listener records activation
`TaskFailed`, closes its instance without poisoning the actor, and a subsequent
healthy workload succeeds. Normal and failed paths reach zero Context,
callback, registration, dispatch-session, isolate and actor-thread resources.

T044 owns the general reusable Around/`next()` contract.

## T043 nested dispatch and listener mutation

`fixtures/scenarios/nested-mutation.mjs` is byte-identical between the pinned
official runtime and V8 actor. Its four fixed Event identities exercise
`emit`, `parallel`, core-query-backed `serial`, and `waterfall`. Callbacks add
append/prepend listeners, remove themselves and not-yet-reached occurrences,
dispose a once occurrence after its winning claim, and synchronously or
asynchronously re-enter the same Event.

Every dispatch is still one ordinary core operation inside one
`SyncDispatchSession`. `EventStore` owns its eligible snapshot, order, exact
occurrence claims, once consumption and cursor; nested dispatch creates a
separate core session. JavaScript retains only opaque callback functions,
guest values, disposer capabilities and the current session token. It has no
listener array, cursor or active flag. A plain object receiver remains a V8
`thisArg`; only a registered Context projects a scoped routing handle.

The differential compares exact traces, object/Promise identity predicates,
receivers, throws and terminal state. Restart reruns the trace under a fresh
generation and rejects the stale handle. An unhandled post-mutation throw
closes its failed instance, after which the same domain runs a healthy
generation. Both paths finish with every implemented resource counter at zero.

This slice does not add general dynamic Event contracts, reusable/double
`next()` behavior, or new error aggregation. Those remain T044 and T045.

## T044 Around and single-use `next()`

`fixtures/scenarios/around-next.mjs` runs byte-identically against the pinned
official runtime and the V8 actor. It consumes one Around continuation and
then calls the same guest `next` function again (1) in the same synchronous
callback, (2) after the waterfall returned and its guest root was disposed,
and (3) after an asynchronous Around Promise settled. Every repeated call is
the same ordinary `Error("next() called multiple times")`; the tail runs once,
and the original input, tail result and Promise identities remain in V8.

Core's move-only `Next` remains the sole continuation/cursor authority. The
host stores only a Rust-side receipt keyed by the opaque session/invocation
token after core consumes it, so it can preserve the official diagnostic when
the session is already terminal. JavaScript has no `called` flag, listener
ledger or cursor. Receipts are owned by the actor instance and are removed
when that exact instance closes; restart replaces them, stale generation
handles fail, and dispose/shutdown reach zero tokens and all prior resources.

This slice still uses one fixed fixture Event identity. T045 owns Event throw,
rejection and aggregation behavior; a general dynamic Event surface remains
outside this compatibility slice.

## T045 Event error identity and aggregation

`fixtures/scenarios/event-errors.mjs` runs byte-identically against official
Cordis and the V8 actor. It fixes synchronous throws for `emit` and `bail`, an
asynchronous rejection for `serial`, mixed synchronous/asynchronous failures
for `parallel`, and both synchronous nested and asynchronous `waterfall`
failures. Original Error identity and prototype remain V8-local; `parallel`
creates the official ordered `AggregateError.errors` array after core has
settled every claimed listener.

No error object enters core. `EventStore` and `SyncDispatchSession` continue to
own snapshot, claim, ordering, short-circuit and Around progress. The bridge
sends only success/failure outcomes with diagnostics to settle core work, then
rethrows or aggregates the original V8 objects according to the official
public API. Restart replaces the generation; unhandled aggregate rejection
rolls back activation; dispose/shutdown clear every dispatch resource.

This is fixed-fixture differential evidence, not the general public Error
projection owned by T052.

## T026 shared domain leases

`start_compatibility_domain()` creates one identified actor plus an
infrastructure owner lease. Each real `ForeignPlugin` instance adds one
generation lease. Releasing the owner stops later admission without disturbing
active Fibers; a non-final generation close leaves the isolate and module cache
alive, while the final close drops and joins the domain.

The unchanged `domain-lease.mjs` fixture runs through official Cordis
`Context.use()` and through two real target Fibers. Its checked trace compares
values, ESM state, JavaScript object/Symbol `===`, activation/disposal order,
and the controlled activation error. Restart, both cancellation windows,
failed activation, domain mismatch, and stale owner release are independent
acceptance rows. Every terminal path reports zero leases, domains, instances,
Context/generation/isolate handles, and unjoined threads.

This is still a selected fixture, not the general JavaScript package contract.
T028 and T029 own unchanged public plugin component shapes; T050 owns general
ESM/package-cache behavior.

## T027 virtual `cordis`

The compatibility loader resolves the exact bare specifier `cordis` to
`cordis:host`. That module evaluates `src/host.js`, whose `Context` operations
call the existing Rust bridge. It does not import or execute the official
JavaScript kernel. A private diagnostic marker proves one facade evaluation
per domain; repeated dynamic imports and restart retain the same namespace,
`Context`, `symbols` and module identity.

The official oracle maps the same bare specifier to the pinned official entry
and executes the exact same fixture bytes. The checked artifact records both
implementation digests, their intentional difference, the shared public
trace, and the controlled failure. See
`docs/prototypes/t027-virtual-cordis-module.md`.

## T028 unchanged function Plugin

The byte-identical `function-plugin.mjs` fixture runs through official
`Context.use()` and through the existing target `ForeignPlugin` plus
`Context::spawn` path. Both runs agree on apply receiver and arguments, Context
and config identity, applying Fiber state, a synchronous Effect return followed
by Promise settlement after restart, returned async cleanup, restart order, and
the original controlled failure.

Cordis-rs owns the only Fiber and lifecycle. The Host facade exposes a frozen
read-only Fiber projection bound to the exact core generation capability; V8
retains only an opaque cleanup callback until the core-owned close Effect asks
the actor to invoke it. See `docs/prototypes/t028-function-plugin.md`.

## T029 official component shapes

The byte-identical `component-shapes.mjs` fixture fixes the official runtime's
two-stage classification. A function component supplies its callback directly;
an object component first supplies its extracted `apply` method. The resulting
callback is called with an undefined receiver when it has no constructable
prototype, while a class or other constructable callback is invoked with
`new callback(ctx, config)`. A constructor's raw return is its instance; only
that value's `Symbol.for('cordis.init')` return enters the Effect algebra.

All three fixture shapes receive the same Context and config identities, cover
sync and Promise Effect returns, and use the same async cleanup callback. Each
shape runs through two successful core generations, restart, stale-generation
rejection, ordinary disposal, a controlled `TypeError`, rollback, and a
terminal domain close with every named resource at zero. The actor retains only
the opaque callback/constructor result and cleanup callback required for guest
execution; the real `ForeignPlugin`, Fiber generation and close Effect remain
core-owned. See `docs/prototypes/t029-component-shapes.md`.

## T030 Context Proxy

The byte-identical `context-proxy.mjs` fixture covers the official Proxy
`get`/`set`/`has` traps in function, constructor and object plugins. Dynamic
names and exact occurrences use the accepted T030A seam in the one core
`ServiceStore`; the Compatibility Domain keeps only generation-scoped opaque
V8 values needed for JavaScript identity. Restart, disposal and activation
rollback return both core occurrences and V8 handles to zero. See
`docs/prototypes/t030-context-proxy.md`.

## T031 Context statics and Runtime root projection

The same byte-identical fixture now also fixes `Context.is`, its public static
Symbols, every exported `symbols` entry and the identity of `Context.root`.
Core projects its permanent root Fiber's correlation identity into the
Compatibility Domain, which uses it only to reuse one JavaScript root object
for every generation in that Runtime. The projection grants no Runtime,
Service, Event or lifecycle authority and distinct root Fibers never alias.

Function, constructor and object plugins agree with official Cordis across
restart, disposal and activation failure. See
`docs/prototypes/t031-context-statics-root.md`.

## T032 explicit public Context construction

Each public JavaScript `new Context()` now allocates a distinct
`cordis_core::Context::new()` Runtime and permanent root Fiber. JavaScript owns
only the official object identity and property projection; the actor associates
the Rust Runtime with the exact guest instance that constructed it. Official
root `fiber.dispose()` remains an idempotent asynchronous no-op, so repeated
calls preserve the root and derived Contexts. The actor releases every owned
Runtime only when that guest instance closes, including activation rollback,
restart, and terminal shutdown.

The byte-identical official/target fixture fixes three independent roots,
derived root/Fiber identity, own-property descriptors, repeated disposal,
post-disposal derivation, ordering, controlled `RangeError`, recovery, stale
generation rejection, and zero terminal Runtime/Context-handle counts. See
`docs/prototypes/t032-context-construction.md`.

## T033 child Plugins and Registry identity

Public `use`, empty-dependency `inject`, and `plugin` now admit ordinary child
Fibers into the existing Rust Registry. Core issues the callback grouping
identity, owns Registry residency and Fiber state, and binds foreign children
to their parent generation's Effect journal. The JavaScript facade retains
only callback/object projections required for official `===` and prototype
identity; Registry size, membership, ordering, state, uid and disposal are
queried from the real core Fibers.
Core-confirmed terminal disposal also releases the exact Rust and JavaScript
projection entries; externally retained runtime/Fiber objects remain usable
and report their terminal public state without keeping Registry authority.

The byte-identical fixture covers two same-callback children, one injected
child, Loading/Active/Failed/Disposed states, Registry runtime and Fiber
identity, exact config identity, callback/settlement order, invalid component
errors, a failed initial apply retained until public disposal, top-level
restart, bounded projection tables across repeated cycles, and zero terminal
actor/Fiber resources. See
`docs/prototypes/t033-child-registry.md`.

## T034 child lifecycle replacement

Child `update`, `restart`, and Registry `replace` now use the real Rust Fiber
generation and Runtime-local Registry alias graph. The official differential
fixture covers identity, ordering, failures, recovery, stale handles, chained
forwarding, and empty-source replacement. See
`docs/prototypes/t034-child-update-replace.md`.

## T035 child self-disposal

A child may call `ctx.fiber.dispose()` from its own synchronous apply callback
without waiting on itself. Core synchronously owns the unique terminal claim;
the JavaScript facade only correlates the winning Promise. Official immediate
uid/state, repeat-call, wrapper-settlement, close-once, and zero-resource
behavior are fixed by `docs/prototypes/t035-child-self-dispose.md`.

## T046 disposer and Promise Effect cleanup

`fixtures/scenarios/promise-effects.mjs` runs byte-identically against
official Cordis and the V8 actor. It covers a direct apply disposer, a Promise
resolving to an apply disposer, synchronous throw, asynchronous rejection,
manual disposer invocation, Promise-producing effects, cleanup failure and the
public disposer returned by `ctx.provide()`.

The core Fiber journal owns one `ReverseStartConcurrentJoin` EffectGroup per
foreign activation. Every automatic guest cleanup is one child in that group;
restart, disposal and activation rollback therefore use core's reverse-start,
attempt-all terminal barrier. JavaScript retains only the V8 callback identity,
official callable/thenable wrapper state and a generation-bound opaque claim
token. A manual call can disarm its exact unclaimed child, but there is no
JavaScript cleanup ledger or lifecycle fallback.

The fixed fixture validates wrapper shape and labels, one-shot manual behavior,
official concurrent trace order, contained cleanup failure, phase-preserving
activation errors, cancellation after disposal commit, terminal actor state and
zero retained instances/callbacks/tokens. `ctx.provide()` composes its existing
core-owned Service occurrence with the official disposer surface; the wrapper
does not become a second Service-lifecycle authority.

## T047 sync and async iterator Effects

`fixtures/scenarios/iterator-effects.mjs` runs byte-identically against
official Cordis and the V8 actor. It covers complete synchronous and
asynchronous iterators, final `done` values, in-flight manual cancellation,
`return()` closure, reverse sequential yielded-disposer cleanup, and sync/async
advancement failures.

The T046 generation-owned `EffectGroup` remains the only lifecycle-triggered
claim, cross-Effect reverse-start ordering and terminal barrier. One
`ctx.effect()` wrapper is one core child. Yielded V8 disposers live only in the
Rust representation record for that opaque wrapper token; JavaScript retains
the iterator/task and token, not a disposer list or fallback lifecycle drain.
When core claims a wrapper, the actor executes its Rust-retained children in
official reverse sequential order. A manual wrapper call must first disarm the
exact unclaimed core child, so automatic and manual cleanup cannot both run.
The official task-rejection branch may drain already-yielded children as
internal Effect acquisition cleanup; it cannot claim, reorder or dispose a
sibling wrapper, and core still terminally removes the failed wrapper.

The fixed fixture validates wrapper metadata, sync final-value collection,
async progression, cancellation of an in-flight `next()`, `return()` settlement,
the official argument propagation between Promise disposers, failure rollback,
restart/dispose, and zero top-level/child callback resources at terminal state.
T048 remains responsible for the combined update/restart/replace/dispose
lifecycle matrix.

## T048 child lifecycle cleanup

The byte-identical `lifecycle-cleanup.mjs` fixture combines every T046/T047
Effect result shape with child `update`, `restart`, Registry replacement and
disposal. Each child generation creates one real core-owned
`ReverseStartConcurrentJoin` `EffectGroup`. Lifecycle admission closes that
group through core; core chooses and orders the opaque callback claims, waits
for every result, normalizes cleanup failures, and makes repeated or concurrent
close calls observe the same terminal report. The V8 bridge only correlates a
claimed token with its callback and returns the callback outcome.

The fixed official trace covers function, Promise, synchronous iterator and
asynchronous iterator cleanup order; reverse yielded-disposer order; contained
cleanup failures during replacement; stable Fiber identity across replacement
generations; cascading parent disposal while a child remains active; terminal
public state; and empty Registries. The target test also
requires zero retained child Fibers, callback tokens, yielded callbacks,
Registry identities and JavaScript projections after the parent closes. A
deterministic core test proves two concurrent closes plus a later repeat execute
the cleanup exactly once and return one identical report. See
`docs/prototypes/t048-lifecycle-cleanup.md`.

## T036 ordinary JavaScript Service object identity

The byte-identical `service-object-identity.mjs` fixture runs a provider and an
injected consumer as separate real Cordis-rs Fibers in one Compatibility
Domain. The core Service occurrence stores only an opaque generation-bound
value identity; the V8 domain maps that identity back to the provider's exact
object, so direct access, `ctx.get()`, repeated reads, and method receivers are
strictly identical in both the official runtime and Cordis-rs. Consumer
restart, activation failure, recovery, disposal, and terminal shutdown retain
no instances, foreign Contexts, Service occurrences, or V8 values. See
`docs/prototypes/t036-service-object-identity.md`.

## T037 callable, class and Symbol Service identity

The byte-identical `service-value-shapes.mjs` fixture publishes a callable, a
class and a non-global Symbol from one real provider Fiber, then consumes all
three from independent real consumer Fibers. Calls preserve their explicit
receiver and return the original function; construction preserves the class,
prototype, `instanceof`, constructor and method receiver identities; repeated
Symbol reads remain strictly equal. The existing T036 representation bridge is
generic over V8 values, so this proof adds no type-specific wrapper or shadow
Service table. Restart, controlled activation failure, recovery, withdrawal
and terminal shutdown all return core occurrences and V8 representations to
zero. See `docs/prototypes/t037-service-value-shapes.md`.

## T038 mixin and configured inject

The byte-identical `mixin-configured-inject.mjs` fixture covers absent, array
and configured-object inject declarations, required dependency parking,
undeclared optional lookup, mixin method/value/setter behavior, restart,
the official thenable Effect return shape, conflict atomicity, failure,
recovery and exact manual/automatic cleanup. Required dependency admission and
source Service resolution remain in core. Mixin projections are Runtime-local,
generation-owned core occurrences; V8 retains only opaque claims and immutable
source/key metadata. A two-root test prevents Compatibility Domain state from
becoming cross-Runtime visibility authority. See
`docs/prototypes/t038-mixin-configured-inject.md`.

## T039 Service withdrawal and replacement

The byte-identical `service-withdrawal-replacement.mjs` fixture proves that
withdrawing a provider publication parks its required consumer, removes the
generation-bound V8 value projection, and leaves the old JavaScript value
identity unchanged. A replacement provider publishes a new core occurrence and
the same consumer Fiber applies a fresh generation against a distinct value.
The oracle also restarts the same provider Fiber: dependent cleanup precedes
provider cleanup, the restarted provider publishes a third occurrence, and the
consumer applies a third generation against a fresh value. The bridge contains
no provider or availability shadow table. A core foreign-lifecycle regression
also proves that a Service published after guest activation still settles its
consumer before provider close. See
`docs/prototypes/t039-service-withdrawal-replacement.md`.

## T049 Config and Standard Schema

The byte-identical `config-standard-schema.mjs` fixture attaches a synchronous
Standard Schema V1 `Config` to every T029 component shape. The actor prepares
the schema result as the real `ForeignPlugin` input, keeps the resulting V8
value identity local to the Compatibility Domain, and revalidates before a
restart generation as the official runtime does. Validation errors never
create a Cordis-rs Fiber; successful values enter the existing
`PreparedPlugin` and Fiber path. There is no guest config or lifecycle
authority. See `docs/prototypes/t049-config-standard-schema.md`.

## T050 ESM identity

`fixtures/scenarios/module-identity.mjs` is the one source used by the official
Node V8 oracle and the target actor. Two distinct entry modules import that
source through the ordinary engine loader. The checked artifact pins its
SHA-256 digest and records the official values and error. The target tests
prove static/dynamic import identity, cross-entry singleton identity and the
existing cyclic graph's `a:b:a` result without adding a second module cache or
JavaScript lifecycle authority.

The controlled failure uses the same graph and records `activate` as the
adapter phase. Its instance closes while the domain remains usable; explicit
shutdown then closes the domain with every actor counter at zero. See
`docs/prototypes/t050-esm-cycle-singleton.md` for the exact trace and boundary.

## T051 top-level await and dynamic import

`fixtures/scenarios/tla-dynamic.mjs` is byte-identical between the Node V8
oracle and target actor. It proves top-level await settles before the exported
function starts, a literal package-relative dynamic import preserves the
shared singleton, and the observable order is unchanged.

The oracle installs the same `minimal` environment-profile resolver policy as
the target. A literal `node:fs` import is therefore refused with the same
`TypeError` instead of falling through to ambient host capabilities. The
failed instance closes during `activate`, the domain remains running, and
explicit shutdown returns every actor counter to zero. The resolver policy is
an environment adapter only; it owns no module cache or Cordis lifecycle
state. See `docs/prototypes/t051-tla-dynamic-import.md`.

## T052 public Error authority

The byte-identical `error-shapes.mjs` fixture fixes caller-visible `Error`,
`TypeError`, `ValidationError`, and `AggregateError` contracts across Event,
Config, and cleanup paths. It compares names, messages, prototype and
`instanceof` relations, own and inherited descriptors, enumerability, cause
and aggregate-child identity, ordered failures, and synchronous throw versus
Promise rejection behavior. Cleanup rejection remains contained by the real
core lifecycle while the original V8 object is observed exactly once.

Guest errors are never serialized or reconstructed by Rust. Core owns dispatch,
Fiber, and Effect terminal state and retains only structured diagnostics needed
for internal settlement; V8 remains the sole authority for every public error
object. See `docs/prototypes/t052-error-shapes.md`.

## T053 host source-map diagnostics

The byte-identical `source-map-diagnostics.mjs` fixture observes the same V8
Error object before and after an internal host diagnostic op. Identity,
prototype, cause, property descriptors and stack stay unchanged. The host uses
deno_core's structured `JsError` frames and `SourceMapper`, never a JavaScript
stack-string parser, to retain generated and original positions in an immutable
snapshot channel. Diagnostics include Compatibility Domain, Fiber and opaque
activation-generation correlations without acquiring lifecycle authority.

Valid adjacent maps retain original source, line, column and token name.
Missing and malformed maps fail closed with explicit statuses and leave guest
behavior unchanged. The prototype loader is deliberately limited to adjacent
`.map` files; a production package loader supplies the same `ModuleLoader`
source-map seam. See `docs/prototypes/t053-source-map-diagnostics.md`.

## Reproduce

From the repository root, with the R5 evidence package at sibling path
`../../r5`:

```bash
bash crates/cordis-js-exact-prototype/verify.sh all
```

Stages are `source`, `test`, `oracle`, `actor`, `domain`, `virtual`, `function`,
`module`, `tla`, `component`, `context-proxy`, `context-construction`, `child-registry`,
`child-update-replace`, `child-self-dispose`, `lifecycle-cleanup`, `config`,
`service-identity`, `service-shapes`, `mixin-inject`, `service-replacement`, `error-shapes`,
`source-map-diagnostics`, `probe`, and `matrix`. Override the evidence location
with `R5_ROOT=/path/to/r5`.
Fresh oracle, performance and matrix outputs are written under
`target/cordis-js-exact-prototype/verify/`.
Verification compares deterministic outputs with the checked evidence and
validates a fresh performance run's semantic invariants without rewriting its
inherently variable checked snapshot.

Primary outputs:

- `artifacts/official-selected-trace.json`
- `artifacts/official-actor-trace.json`
- `artifacts/official-module-identity.json`
- `artifacts/official-tla-dynamic.json`
- `artifacts/official-domain-lease-trace.json`
- `artifacts/official-virtual-cordis.json`
- `artifacts/official-child-registry.json`
- `artifacts/official-function-plugin.json`
- `artifacts/official-component-shapes.json`
- `artifacts/official-context-construction.json`
- `artifacts/official-promise-effects.json`
- `artifacts/official-iterator-effects.json`
- `artifacts/official-lifecycle-cleanup.json`
- `artifacts/official-config-standard-schema.json`
- `artifacts/official-service-object-identity.json`
- `artifacts/official-service-value-shapes.json`
- `artifacts/official-mixin-configured-inject.json`
- `artifacts/official-service-withdrawal-replacement.json`
- `artifacts/official-error-shapes.json`
- `artifacts/official-source-map-diagnostics.json`
- `artifacts/official-bail-waterfall.json`
- `artifacts/official-listener-routing.json`
- `artifacts/official-nested-mutation.json`
- `artifacts/official-event-errors.json`
- `artifacts/performance.json`
- `artifacts/deviation-matrix.json`
- The type-contract check uses TypeScript Bundler resolution in both configs.
  The recorded exact evidence manifest retains its historical wording and digest.
- `artifacts/module-environment-matrix.json` records the historical module
  probe. Current exact coverage is tracked in `artifacts/exact-conformance-matrix.json`.

Release measurements are observations, not pass criteria. The historical P2
performance artifact still leaves `firstApply`, async bridge latency and
interrupt latency `null`; T025 adds semantic lifecycle evidence, not a
rewritten performance snapshot.
Only Rust Runtime and Context-handle leak counters are implemented. Callback,
arbitrary-object and resource counters are named unavailable rather than used
as evidence for surfaces that do not yet exist.

## Historical T029 verification

At the T029 checkpoint, the focused crate and executor tests, all non-golden workspace behavior tests,
format check, Clippy, rustdoc, oracle runs, release probe and matrix assertions
passed. The canonical eight-gate run passed seven gates. Its workspace-test gate
reached the existing `fiber_state_has_no_numeric_conversion` compiler-help-text
drift; a diagnostic continuation also reached existing standard-library source
location drift in `no_construction_or_legacy_topology`. Both source and golden
fixtures matched the T028 baseline. See `artifacts/verification.json`.
