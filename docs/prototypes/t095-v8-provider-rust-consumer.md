# T095 generated JavaScript provider to Rust consumer

T095 proves the focused reverse cross-language Service and Event path through
production seams. An immutable `PreparedTargetCatalog` resolves generated V8
Service and Event providers and generated native Rust consumers as ordinary
`LoadPlan` occurrences in one Cordis Runtime. Core's `ServiceStore` and
`EventStore` remain the only authorities for contracts, provider publication,
listener registration, dispatch, stale identity and generation cleanup.

The generated native Service consumer resolves one exact Core publication,
receives the record-plus-bytes response, preserves the provider's structured
domain error and retains the old reference across provider replacement. The old
reference returns `StaleOccurrence`; a fresh Core lookup reaches the replacement
publication. The generated native Event consumer receives a typed query answer
and the V8 listener's structured domain failure. Runtime observation records
both Event registrations and both terminal removals.

The four catalog identities hash the exact generated artifacts executed by the
providers and compiled into the consumers:

- `generated-echo.mjs` for the V8 Service provider;
- `generated-lookup.mjs` for the V8 Event provider;
- `generated_echo.rs` for the native Service consumer;
- `generated_lookup.rs` for the native Event consumer.

Those bindings come from the canonical `contracts.schema.mjs` AST. The test
introduces no JSON or name-only bridge, host surrogate, availability cache,
shadow registry/dispatcher, permission policy, budget or compatibility branch.

The structured receipt is assembled from protocol results: generated response,
typed Event answer, structured Service/Event failures, stale result, fresh
replacement calls, every Loader shutdown member, EventStore listener deltas,
and terminal Core/V8 counters. It contains no provider/consumer language label.

Focused verification:

```bash
bash crates/cordis-js-exact-prototype/scripts/verify-t095.sh
```

The verifier inventories and runs the single focused test, compares the full
receipt exactly, checks both generators for staleness, verifies every executed
artifact hash, rejects a JSON codec in either V8 binding, and requires this
architecture record. Removing an occurrence, protocol assertion, cleanup fact,
generated artifact or generator update makes the verifier fail.
