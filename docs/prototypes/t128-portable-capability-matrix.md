# T128 generated portable capability matrix

This checkpoint exercises the Rust/V8/Wasm portable-capability interoperability
matrix through generated contract identities and one Core-owned authority
graph. There is no JSON bridge, name-only lookup, host surrogate, shadow
registry, or recursive V8 isolate entry.

T130 supplies the source-side stream-control prerequisite for Wasm destinations.
The combined test now emits one receipt per cell from the assertions actually
executed in that cell; adapter-family destructive-lifecycle tests remain
separate focused evidence and are not copied into those receipts.

## Combined matrix

`one_catalog_load_plan_owns_all_nine_generated_capability_cells` builds one
`PreparedTargetCatalog` and one `LoadPlan` containing 20 real occurrences. Nine
shared Loader realms isolate the fixed generated Service names while preserving
one Runtime and one Loader outcome set. Each realm contains one source and one
destination selected from Rust, V8, and Wasm. The V8-to-Wasm and Wasm-to-Wasm
cells additionally contain an independent generated stream-controller
occurrence, so no provider Store or isolate is recursively entered.

Every cell performs the same semantic sequence:

1. the source issues a generated owner and a separate borrowed reference;
2. `PortableCallEnvelope` transfers the owner and admits the borrow through the
   exact generated Echo Service occurrence;
3. the destination retains both claims instead of cloning authority;
4. a later generated trigger invokes the source-owned callback without Store or
   isolate reentry;
5. every destination receives a real sender half at zero credit; a distinct
   source-control generation retains the receiver, the destination's ordinary
   generated Echo turn blocks in `send`, and a later ordinary generated
   StreamControl turn grants credit and receives two exact ordered items. No
   Event is used as a stream surrogate;
6. a malformed call carrying a real staged owner is refused before commit;
   the returned typed recovery preserves the exact occurrence, and rollback is
   observed rather than inferred;
7. reverse Harness shutdown retires every Fiber, actor, Store, capability, operation,
   stream half, queued command, and generated resource. Core returns to the root
   Fiber and every executor ledger reaches zero.

`generated_capability_adapters_complete_all_nine_provider_consumer_cells` is an
independent construction of the same current cells. It prevents the
catalog/plan wiring from becoming the only evidence.

## Canonical contracts and evidence

`contracts.schema.mjs` is the canonical AST for the Echo packet schema and the
owner, borrow, and stream capability contracts. The generator emits
`echo.contract.json` as a compatibility and reproducible-hash artifact, not an
edited declaration source. The same AST generates the V8 and native Rust
bindings and the Component binding. The generators contain deletion-resistant checks proving that every
destination admission count changes the formatted outputs. The protocol fixes
the typed direction to source-retained receiver and destination-transferred
sender; non-canonical role values fail before code generation. The generated
native, V8, and Wasm adapters consume the canonical classifier and assignment
when handling bootstrap, control, and destination calls. The verifier checks
the schema, all three bindings, and the Component bytes by SHA-256.

Each matrix cell emits a structured manifest row derived from its shared
assertion harness. Every row must contain exactly: happy path, owner transfer,
borrow, record/variant/bytes, callback, future operation, zero-credit stream,
two-item ordering, typed refusal, rollback, Harness shutdown, stale authority,
and terminal-zero. Each assertion names one unique observed
protocol fact; the verifier rejects missing, duplicate, extra, aliased, or
unnamed facts. Single-terminal-winner races remain focused lifecycle evidence
rather than a synthetic per-cell claim.

Each execution path builds a typed observation at the corresponding protocol
boundaries: committed owner transfer, borrowed call, record/variant/bytes
validation, source callback entry receipt, future settlement, retained zero-credit checkpoint,
and the actually received item sequence. Native stores the boundary record next
to its retained claims; V8 publishes the independently updated fields as its
actor trace; Wasm reports only its destination-local facts while the host source
harness merges the Core checkpoint count and received sequence. No adapter
returns a prefilled success vector. One field is consumed by exactly one
assertion class, and the verifier fixes each class to its exact fact and source
identity. A separate matrix-level receipt records root-only Runtime residency
and the global Core capability ledger reaching zero; those global facts are not
repeated as if they were per-cell observations.

The V8 destination retains `claims.borrows[0]` exactly as admitted; it never
derives a replacement reference from the transferred owner. Owner and borrow
callbacks publish different source-entry receipts, so all three `* -> V8`
cells fail if the submitted borrow transport is removed or substituted. Rust,
V8, and Wasm source callbacks capture their source Entry identity when the
generation is constructed. Their generation-owned entry ledger increments at
the callback boundary and records the submitted endpoint role, request
invocation identity, and unique ordinal. Destinations record operation
start/settlement and return the opaque entry receipt. After all operations, the
shared harness reads the native ledger, V8 generation traces, or the Wasm
Store's complete ledger through the generated `callbackLedger` Service. That
typed query runs against the exact source generation and returns a canonical
`sequence<record{sourceIdentity, endpointRole, invocationIdentity, ordinal}>`
packet, not text, JSON, or newline-delimited bytes. The generated Rust, V8, and
Wasm codecs return every captured entry; the harness requires exactly one
matching borrow entry with ordinal one
and no extra or wrong-cell record. A repeated callback or wrong endpoint
therefore fails the same nine-cell test. The focused
`wasm_source_callback_ledger_rejects_extra_or_wrong_entry` test keeps that
rejection deletion-sensitive rather than relying on prose or a string-only
verifier.

The independent nine-adapter test drives the Wasm source callback twice through
the real capability reference, queries the same Store ledger, and proves the
single-entry validator rejects the complete two-entry result. It also queries
with a wrong-cell identity and observes the typed provider refusal. A query
implementation that returns only the first entry therefore fails acceptance.

## Lifecycle and error matrix

The combined verifier also runs the generation-owned lifecycle evidence for
each generated adapter family:

- native Rust proves move, borrow, future, zero-credit stream, cancellation,
  restart-stale occurrence, terminal cleanup, and the single terminal winner;
- V8 proves cross-actor callback scheduling, zero-credit backpressure, exact
  domain/throw/codec errors, structured invocation/provider/reference receipts,
  and recovery of the parked outer turn;
- Wasm proves retained representation staleness without rebinding, operation
  cancellation racing provider teardown, hard interruption of active operation
  and zero-credit stream state, healthy-peer progress, and exact Store/Core zero.

Rust, V8, and Wasm source-controller tests each prove restart, old-generation
refusal, replacement-before-bootstrap refusal, fresh bootstrap with ordered
two-item delivery, generation interruption, and terminal-zero accounting.
Native and V8 readiness use retained Core checkpoints rather than a no-op poll
or promise-turn guess.

These use the same Core occurrence, generation gate, cleanup journal, future,
stream, and terminal barrier used by the nine cells. The verifier does not use
timeouts as correctness evidence. Its inventory stage requires the exact test
names and non-zero suite counts, so deleting or renaming matrix/lifecycle proof
fails before execution.

The Core stream-half transfer proof owns and joins every spawned send task,
explicitly drops each closed half, and observes the exact one-resource/zero-
stream ledger before provider release. It therefore cannot depend on Rust local
drop order or leave a live sender for the global completion runtime to retire
under concurrent workspace-test load.

Domain errors and panic/trap/throw fidelity, caller/provider cancellation,
restart, and hard interruption are destructive adapter-family evidence because
performing them would consume the cell under test. Harness shutdown, stale
authority and exact zero accounting are asserted in each
of the nine cell receipts. Healthy-peer isolation is claimed only by the
focused tests that actually create and exercise that peer; it is deliberately
absent from the per-cell manifest.

## Generated Wasm fixture

The Rust Component includes independent bootstrap, stream-controller, and
destination behaviors. They use the generated Echo/StreamControl bindings and
official generated WIT capability resources; each behavior runs in its own
Store/generation and all cross-generation authority is transferred through
Core claims.
The `bindings` stage pins the tracked Component's SHA-256 and compares it
with a fresh build.

## Reproduction

```bash
bash scripts/verify-t128-capability-matrix.sh all
```

Use `inventory` to check test selection, `bindings` to verify generated
artifacts, or `tests` to run the focused suites after checking their inventory.
The repository canonical gate has broader coverage.
