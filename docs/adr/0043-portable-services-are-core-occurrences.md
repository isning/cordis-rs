# Portable Services are Core-owned callback occurrences

Status: accepted

This decision fixes ownership and identity constraints, not a released Rust
vocabulary. The current names and packet graph remain behind the unsupported
`experimental-foreign` plus sibling-internal seam. They do not belong to the
normative public-interface inventory, enum counts or auto-trait promises until
combined Rust-owned DSH acceptance promotes them. Generated native, V8 and
Wasm adapters now supply the required contract conformance evidence.

Cross-language Services use an explicit `PortableContract` coordinate containing
namespace, package, interface, exact version and a binary SHA-256 schema digest.
Their values cross the executor boundary only as validated, non-recursive
`ValuePacket` graphs. They are neither JSON nor implicitly convertible to native
typed or executor-local opaque Services.

Portable Service calls have two lanes over the same occurrence. The original
value-only lane remains `ValuePacket` in/out. A capability-bearing lane carries
a move-only `PortableCallEnvelope`: the validated packet graph is separate
from staged owned-transfer and borrow claims, so authority is never represented
by a value node or adapter-local number. The destination endpoint first checks
its generated claim shape. Core then gates the exact consumer, provider,
source-owner and capability-provider generations, locks source/destination
journals in address order, revalidates the exact Service occurrence, rotates
all claims, moves each owned-transfer obligation to the destination, retains
each borrow owner's original obligation, and publishes the callback obligation
as one transaction. Only then does callback work start.

Pre-commit refusal returns the intact envelope. Post-commit failure and caller
cancellation leave transferred ownership in destination/provider journals,
borrow ownership in its original source-owner journal, and callback work in the
provider journal; each joins its existing terminal barrier. The endpoint
receives one non-cloneable `PortableAdmittedCall`; executor-local
representations are adapter output, not Core authority or a shadow registry.
The refusal also exposes a typed, move-only `PortableCallRecovery`. Consuming
that recovery yields the original packet plus owned transfers and borrow claims
in attachment order. Generated adapters may therefore call each transfer's
existing rollback operation and republish the exact source-local owner
representation. Abandoning the recovery drops the same transfers and retains
the ordinary release-on-drop fallback; no claim is cloned or indexed by a
shadow identifier.

One portable provider publishes an adapted `PortableServiceEndpoint` into the
existing Core `ServiceStore`. The ordinary `(Service, service realm)` slot,
contract table, exact occurrence identity, provider generation gate, lifecycle
visibility and Effect cleanup remain authoritative. A resolved
`PortableServiceRef` retains the selected occurrence and revalidates both the
consumer generation and provider occurrence before every callback. Core
admits each callback as an exact provider-generation journal occurrence; the
ordinary generation drain cancels and joins accepted callback work before its
terminal barrier. Normal completion atomically replaces the callback cleanup
with a generation-owned completion barrier, then framework-owned work joins the
task and retires that barrier. Dropping the invoking future abandons the
result and leaves admitted work with the provider generation. A detached
retirement waits for callback settlement before removing its journal entry.
Provider termination can still cancel and join any admitted callback.
Provider callback panics retain an explicit provider-panic diagnostic rather than
becoming false staleness.

Invocation topology is represented by an opaque Core capability, never by an
endpoint-visible topology oracle. An executor explicitly binds each Fiber
generation to a `PortableExecutionDomain` with reentrant or serialized
semantics. The binding slot belongs to Core's authoritative generation record,
so every ForeignContext capture of that generation observes the same value;
conflicting binds fail, a stale capture cannot affect its replacement, and a
restart opens a fresh unbound slot. Publication retains the provider domain inside the exact Service occurrence;
resolution retains the consumer domain inside its reference. Core alone
compares those private capabilities before callback admission. Endpoints see
only an already-admitted `ValuePacket`. The capability exposes no identity,
equality, topology, marker, origin, downcast, or admission operation to sibling
executors. An unbound Context fails closed with `ExecutionDomainUnbound`.
Native explicitly binds a reentrant domain. Each Wasm Store and V8
Compatibility Domain binds one serialized domain. Core records active waits
between portable executor domains and refuses direct reentry into a serialized
domain. It also rejects cycles that require a blocked Store to reenter.
V8's executor admits cross-domain callbacks through its parked-turn
protocol, which retains the exact invocation and generation.
Callback completion or cancellation retires the corresponding wait edge.

Service mutation and callback admission use one lock order: exact generation
gate or gates, then the provider cleanup journal when admission needs it, then
`ServiceStore`. A preliminary store lookup may preserve exact stale-occurrence
error precedence, but it must release the store before acquiring a generation
gate and revalidate at commit. Core validates request and response packets
outside ServiceStore locks. Executors
retain engine state only inside their endpoint adapter; they do not retain a
provider registry, availability table or dispatcher.

The exact-JavaScript opaque lane remains separate and continues to use
`ExecutorLocalContract` and `ExecutorLocalValue`. Publishing a portable facade
requires an explicit adapter and does not change or clone JavaScript identity.

## Consequences

- Same-name contract mismatch and malformed requests fail before guest callback
  work.
- Withdrawal, restart or replacement makes a retained occurrence stale; it is
  never rebound by name.
- Rust closures, V8 callbacks and Wasm Component callbacks adapt to the same
  endpoint trait and Core lifecycle rather than introducing executor stores.
- Serialized executors return the structured
  `ExecutionDomainReentryUnsupported` refusal instead of queueing work that
  cannot make progress.
- Generated native Rust bindings declare the exact contract and explicit
  request/response packet codecs; the adapter captures the ordinary Plugin
  Context generation and introduces no native availability store.
- Event continuations and resource/future/stream ownership require separate
  Core occurrence capabilities; they must not be simulated with counters or
  inferred from this Service endpoint.
