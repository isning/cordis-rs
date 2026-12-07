# T093 canonical portable-contract schema and code generation

`contracts.schema.mjs` is the single versioned declaration source for the
portable Service, Event/Next, capability owner/borrow, operation/future,
resource, stream, and callback-ledger fixtures. The JSON files beside generated
bindings are compatibility artifacts emitted from that source; they are not
edited inputs and are never a runtime transport.

The schema fixes exact namespace/package/interface/version identity, typed
request/result and error variants, and ownership for Service calls,
Event/Next, owner/resource/reference, operation/future and sender/receiver
stream operations. Each digest is SHA-256 over the schema version, normalized
semantic shape and exact coordinate; there are no fixture-byte placeholders.
It also fixes the non-JSON `ValuePacket` vocabulary: records, variants, bytes,
sequences and unsigned ordinals. Rust, V8 and Wasm guest bindings are
regenerated from the same source. The portable section of the fixed
`cordis:plugin@0.1.0` WIT world is rendered directly from the structured
interface AST (uses, records, variants, resources, methods, parameters,
results and ownership). No handwritten portable WIT body remains.

`scripts/verify-t093-portable-schema.sh` checks every generator, rebuilds the
real Component byte-for-byte, writes `target/t093/receipt.json`, and runs real
pre-callback refusal evidence for malformed packets, contract identity/shape
mismatch, generated Event digests, and the complete generated capability
matrix. Generator mutation checks independently vary schema kind, exact Event
name, interface, schema version, method request/result, ownership/move/borrow,
typed error payload, stream-half order, Next signature, stream admission roles,
callback-ledger record shape and capability coordinates. After removing the
digest comment, every ABI mutation must still change the generated WIT body;
version mutation changes the digest-bearing generated artifact. A deleted or stale
binding, changed Component, collapsed digest, or runtime JSON bridge fails the
focused verifier.

The verifier introduces no registry, dispatcher, permission/grant, configurable
budget, source patch or compatibility branch. Core remains the sole authority
for occurrences, generations, callbacks and terminal cleanup.

```bash
bash scripts/verify-t093-portable-schema.sh
```
