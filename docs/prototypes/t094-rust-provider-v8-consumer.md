# T094 generated Rust provider to JavaScript consumer

T094 proves one focused cross-language Service cell through production seams.
An immutable `PreparedTargetCatalog` resolves a generated native Rust provider
and real generated V8 Service and Event consumers as ordinary `LoadPlan`
occurrences. They run in one Cordis Runtime. Core's existing `ServiceStore` and
`EventStore` own the exact contract identities, Service publication occurrence,
Event listener occurrence, callback admission, dispatch and generation cleanup.

The V8 modules invoke the Rust Service callback through its retained Core-issued
reference and dispatch the generated query through Core's listener order. The
receipt contains no language labels or prefilled success vector. It records the
generated record/bytes response, typed query result, structured provider
failure, structured stale result, and every Loader shutdown member's actual
terminal claim, final state and cleanup-failure count. A Runtime observer also
records Core `EventStore` listener registration/unregistration, proving its live
count returns to zero. Provider replacement does not rebind the old V8
reference. Four distinct Loader occurrences cover the original provider, both
consumers and replacement provider; terminal state is root-only with no
Service, listener, V8 instance or unjoined actor thread.

The generated bindings come from the canonical `contracts.schema.mjs` AST.
`echo.contract.json` is only its generated compatibility/hash artifact. Values
cross the executor boundary as the non-JSON `ValuePacket` codec. The adapter
adds no name lookup, raw occurrence handle, availability cache, registry,
dispatcher, permission layer, budget or compatibility branch.
The Event consumer catalog provenance and receipt hash the exact executed
`fixtures/portable/generated-lookup.mjs` V8 artifact; the Rust generated Event
binding is not substituted as its module identity.

Focused verification:

```bash
bash crates/cordis-js-exact-prototype/scripts/verify-t094.sh
```

The verifier requires the exact acceptance-test inventory, executes the real
Loader/V8 path, validates the structured `T094_RECEIPT`, checks the generated
binding for staleness, and rejects whitespace errors. It is not the repository
canonical gate.
