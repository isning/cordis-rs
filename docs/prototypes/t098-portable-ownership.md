# T098 portable resource, future, and stream ownership

T098 is the focused ownership acceptance over the real T128/T130 generated
capability matrix. It does not add a second resource model or simulate language
labels. One ordinary Catalog/LoadPlan graph owns the nine Rust/V8/Wasm
provider-to-consumer cells and twenty real occurrences. Every cell uses the
same versioned portable contract and Core-owned capability occurrences.

The structured receipt is projected from the matrix's protocol observations
and the independent Core-owned single-use `Next` focused test, not a success
vector. For every cell it retains distinct facts for owner
transfer, borrowed invocation, future settlement, zero-credit backpressure,
two-item ordering, typed precommit refusal and rollback, Harness shutdown,
stale authority, and executor/retained-ledger zero. Separate focused tests
exercise caller cancellation, provider disposal, hard interrupt, restart, the
single terminal winner, and the Core stream-half join barrier. No detached
Runtime observation participates in acceptance.

Rust, V8, and Wasm use generated adapters from the canonical non-JSON schema.
Core owns transfer, borrow, operation, sender, receiver, credit, cancellation,
and stale-occurrence identity. No JSON/name-only bridge, bare handle, shadow
registry, permission policy, budget, or compatibility patch is introduced.

Artifact provenance is checked for the generated contract artifact, Rust and
V8 bindings, generated WIT projection at
`crates/cordis-wasm-prototype/wit/world.wit`, and real Wasm Component. The WIT
path and exact SHA-256 are mandatory receipt fields as well as an independent
hash gate. Generator staleness and exact SHA-256 values are verified
independently.

Each receipt binding records an exact repository-relative, SHA-256-qualified
source chain. The canonical schema is
`crates/cordis-executor/fixtures/portable/contracts.schema.mjs`. Rust and V8
chains contain that schema, their generator script, and their generated output;
the WIT chain contains the schema, WIT generator, and generated `world.wit`.
The Component is not attributed to one generator. Its chain contains the
schema; the actual echo artifact generator at
`crates/cordis-js-exact-prototype/scripts/generate-portable-echo.mjs` and its
`echo.contract.json`; the actual WIT generator at
`crates/cordis-wasm-prototype/scripts/generate-portable-abi-wit.mjs` and its
`world.wit`; the Wasm echo binding generator; the Event generator and its
`lookup.event.json`; the build script; guest `Cargo.toml`, `Cargo.lock`, every
tracked file directly under the guest `src/`; and the final Component. The
default verifier independently reconstructs these path lists,
recomputes every digest, compares them with the receipt, fixes the exact guest
source-directory inventory, and checks immutable expected hashes. Adding or
removing a guest source is therefore a failure even before the optional build.
The build script's Nixpkgs revision and NAR hash are checked separately. Set
`CORDIS_T098_REBUILD_FIXTURE=1` to additionally rebuild and byte-compare the
Component using that pinned Rust, LLD, and wasm-tools pipeline.

```bash
bash scripts/verify-t098.sh
CORDIS_T098_REBUILD_FIXTURE=1 bash scripts/verify-t098.sh
```

Removing any matrix cell, ownership fact, the Core-owned single-use `Next`
test, a lifecycle test, a generated artifact, or a terminal-zero assertion
makes the verifier fail.
