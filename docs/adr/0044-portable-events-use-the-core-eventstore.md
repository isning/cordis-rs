# Portable Events use the Core EventStore and invocation-owned Next

Status: proposed

This proposal records an experimental seam, not a released Rust interface.
Generated native, V8, and Wasm bindings now prove the complete interoperability
matrix. Its vocabulary remains behind `experimental-foreign` and `internal-api`
until combined Rust-owned DSH acceptance promotes it.

A portable Event has one runtime-local semantic name and two exact binary
`PortableContract` identities: arguments and output. Values cross executor
seams only as validated `ValuePacket` graphs. Binding, routing, listener order,
priority options, once-claim, role preflight, invocation failure, observation,
and cleanup remain in the existing Core `EventStore`; executors must not add a
registry, dispatcher, availability table, or name-only contract bridge.

Query responders and Around listeners are ordinary EventStore occurrences
owned by the registering Fiber generation. Dispatch is admitted against the
caller's exact generation and the selected listener occurrence is claimed by
the existing Core protocol. Removing or restarting a listener affects future
claims only; work that already won its claim follows the native Event rules.

Around receives an opaque `PortableNext`. All adapter-visible clones share one
Core continuation occurrence, and exactly one call may take it. Packet
validation happens before the remaining chain is invoked and after it returns.
An already-normalized downstream `InvocationFailure` remains that same failure;
adapters must not flatten it into a domain error. The capability is not a
dispatcher and cannot discover another Event or listener.

The admitted evidence now includes generated native Rust query and Around,
generated V8 query and Around, the complete Rust/V8/Wasm query and Around 3x3 matrices, and
a real generated Rust Component Around listener that calls Core's single-use
`Next` through an invocation-owned WIT resource. The checked-in bindings are
derived deterministically from canonical Event IR that owns names, contracts,
schemas, and stable codec error identities. Independent digest and mutation
tests cover identity and executable codecs, while generated encode and decode
paths enforce the same declared constraints. Native and foreign Context entry points
share one capability-based implementation. Codec-domain failures preserve their
generated code and message; focused downstream failure evidence preserves the
original Core invocation kind and diagnostic through `Next` and Around.
Executor registration adapters retain `ListenerRegistrationError` until their
final transport projection: lifecycle closure is stale generation and contract
conflict is contract mismatch, without diagnostic-string parsing. Likewise,
guest-returned structured errors are portable domain failures, while runtime
traps, actor termination, and lifecycle interruption stay inside Core's panic
or lifecycle containment rather than being flattened to `ReturnedError`.
An unhandled executor runtime failure crosses generated Query and Around
adapters as a structured runtime-panic outcome; Core normalizes it to the existing
`InvocationFailureKind::Panic` with the exact selected listener occurrence,
without diagnostic-string parsing.
Executor termination, cancellation, unavailable actors, and stale actor
instances cross the same boundary as a structured lifecycle outcome. Core
contains that outcome as a listener panic with the selected occurrence; it is
never reconstructed as a portable domain error.
Every cross-executor Around cell directly proves onion order, single-use Next,
structured domain/codec/panic identity, exact listener occurrence, stale old
registration control, distinct replacement and terminal cleanup. T128 satisfies
the separate capability-transport requirement. Final combined Rust-owned DSH
acceptance remains the promotion requirement, so this decision remains
proposed.

Generated V8 and WIT registration now return an opaque executor-local control
that owns the original Core `ListenerRegistration`. Explicit removal consumes
that control; repeated removal and stale generations remain distinct typed
outcomes. Local numeric/resource representations are never semantic listener
identity, and observation receipts remain correlation-only. Structured
waterfall suspension transports `PortableAroundFailure`, preserving an
already-normalized downstream `InvocationFailure` and its exact listener
receipt rather than reconstructing it from text.

The registration retains the issuing generation for dispatch admission. Query
and Waterfall preflight refuse serialized executor reentry before claiming a
listener. A Waterfall continuation also checks the domain of the Around
callback that owns it before calling a downstream listener. Core retains the
same typed invocation failure across the continuation boundary.
