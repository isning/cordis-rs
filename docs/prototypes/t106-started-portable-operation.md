# T106 Core-owned started portable operation

Status: historical prerequisite checkpoint, superseded by the completed T128
native/V8/Wasm capability matrix

Portable capability invocation is now split into two operations. `start`
performs the existing exact consumer/provider generation admission, publishes
the operation in the provider cleanup journal, and returns a non-cloneable
`PortableStartedOperation`. `await_result`, `cancel`, handle drop, capability
release, and provider restart all converge on that same terminal occurrence.
The native generated wrapper contains the Core handle directly; a future
executor adapter may retain only a Store-local opaque representation and must
not use that representation as operation authority.

The existing value-only `invoke` path is unchanged semantically and is now a
composition of `start` and `await_result`. Native evidence covers successful
await, explicit cancellation, implicit drop cancellation, provider restart,
and terminal-zero operation accounting.
Before an implicit Drop, callers may retain a read-only completion receipt and
await the exact Core barrier deterministically. The receipt has no occurrence
identity or control operation and does not retain authority. Its retained
result is published only after cleanup and provider-journal replacement
removal, so it cannot report completion while the provider barrier is still
held.
When provider drain wins before replacement, the original cleanup wrapper owns
completion through the generic Effect cleanup-return receipt. Effect publishes
that acknowledgement outside the capability cleanup, only after contained
execution has returned to its framework owner. Replacement refusal does not
release the receipt early; deterministic evidence holds this outer Effect
acknowledgement after the Core finalizer has published its cleanup outcome and
proves both the capability receipt and provider barrier remain pending.

`PortableCapabilityEnvelope` also supports an ordered set of move-only owned
claims outside `ValuePacket`. Validation rejects malformed packets, duplicate
occurrences, missing claims, and contract mismatch before claims are exposed.
The native generated adapter proves a two-claim envelope without numeric
tokens or a side registry.
Attachment and consumption refusals return typed recovery wrappers containing
the original move-only values. Duplicate attachment is rejected before claim
rotation; initial rotation refusal returns the original owner; count and
contract mismatch return the intact envelope. Native and V8 adapters must
restore any local representation removed before one of these conversions.

Historical note: this prerequisite originally stopped before a generated
Service carrier existed. The later Core call carrier now commits staged
transfer and borrow claims atomically, and generated native, V8 and Wasm
vertical slices consume the same started-operation occurrence. The Wasm
adapter uses Store-local opaque WIT resources without a JSON bridge, numeric
authority, policy or shadow registry. T128 subsequently completed the
exhaustive capability matrix, stream/cancellation/error paths, restart,
Harness shutdown, and terminal-zero evidence. The remaining campaign boundary
is combined Rust-owned DSH acceptance, not a missing capability matrix cell.
