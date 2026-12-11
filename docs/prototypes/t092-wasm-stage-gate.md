# T092: trusted Wasm Component lifecycle gate

Issue: `isning/mygo-int#203`

T092 closes the Wasm stage over real Components and the one existing path:
`PreparedTargetCatalog -> LoadPlan -> ForeignPlugin<WasmExecutor> -> Fiber`.
Core remains the only authority for generation lifecycle, Service occurrences,
Event registrations and dispatch, Effect claims, and terminal cleanup.

The resumable receipt runner has `fixtures`, `tests`, `report`, `self-test`, and `all` stages.
`all` includes the negative report self-test:

```bash
bash scripts/verify-wasm-stage.sh all
```

It writes stage logs under `target/wasm-stage/t092/`. Fixture regeneration uses
the pinned Nixpkgs revision and `wkg.lock` described by T089; it byte-compares
the rebuilt Components and never installs or updates a toolchain.

## Closed acceptance matrix

| Ticket | Accepted behavior | T092 evidence |
| --- | --- | --- |
| T083 | fixed `cordis:plugin/plugin@0.1.0` WIT and generated bindings | fixture hash and `component_lifecycle` |
| T084 | shared Engine with one fresh Store and instance per generation | `shared_engine_store` |
| T085 | Component admission through the existing catalog, Loader and Fiber | `component_loader` |
| T086 | typed Service operations use Core's authoritative Service semantics and withdraw on disposal | `component_lifecycle::actor_bridges_real_core_services_query_and_waterfall` |
| T087 | query and waterfall callbacks use Core's authoritative Event semantics and their handles return to the healthy-peer baseline | the same real-Component bridge test |
| T088 | guest disposer, Effect handles and Component resources drain with their generation | lifecycle LIFO, rollback and cancellation tests |
| T089 | filesystem, network, clock, random, environment and stdio use official WASIp2 passthrough | `wasi_host_passthrough` |
| T090 | no Cordis grant, allowlist, permission tier or configurable budget; lifecycle interruption still drains | exhaustive `WasmPluginConfig` construction, the formerly over-budget workload, trusted WASIp2 passthrough, and `trusted_profile_t090` |
| T091 | independently compiled C guest uses the same WIT, Fiber and generation-owned Effect semantics | `component_lifecycle::c_component_uses_the_same_wit_and_cordis_lifecycle` |
| T092 | every terminal path reaches exact zero without poisoning a healthy peer | all 92 focused integration tests below |

The focused matrix is exactly 92 tests: Loader 2, shared Engine 4, Component
lifecycle 14, trusted profile 5, WASIp2 passthrough 4, and portable Service
consumption/publication, Store scheduling, generated capability transfer/recovery,
operation cancellation, restart-stale representations, cross-Store stream
credit/cancellation, generated cleanup error/trap containment,
hard-interrupted operation/stream closure and cross-language matrix 34, plus portable Event query,
provider, contract-mismatch, listener-domain, generated-codec, caller-cancellation,
trap classification, Around/Next, generated listener removal, stale-removal observation withdrawal, retained-listener shutdown, Store-local representation isolation, generated waterfall success/domain-failure/trap suspension, hard-interrupt, live-registration restart, roster shutdown, and same-handle single-use evidence 29. It discriminates
ordinary success/dispose, activation and post-registration guest error/trap,
caller cancellation, restart, Harness shutdown, hard interruption, descriptor
and cross-Engine refusal, and disposer failure. The nearest rival outcomes are
also asserted: healthy peers remain Active, stale generation authority is
rejected, engine failures retain the original Wasmtime source chain, the
network error probe deterministically preserves the exact official WASIp2
`access-denied` value through the guest contract, and no Cordis
policy-shaped failure is accepted.

The tests stage also runs seven focused unit discriminators outside that 92-test
integration matrix. A real generated Component calls WIT `register-query`; the
host pauses after capturing its exact-generation registration snapshot, Core
fully disposes that generation, and the resumed host commit returns the WIT
`stale-generation` variant to the guest. Another exhaustively projects the
reviewed Core capability error identities into their generated WIT variants.
Three blocking tests cancel the explicit WIT owner-release, operation-cancel
and stream-close host-import futures, then prove Store-owned terminal tasks
retain their generated resource count until Core cleanup has completed.
Two additional tests prove cancelled imports self-reap their Store-owned task
and reuse a vacant identity, while forced identity exhaustion preserves every
active owner, operation and receiver representation for retry.

Terminal assertions use the exact `WasmResourceSnapshot` fields for Stores,
instances, guest futures, actor command streams, opaque handles, and Component
resources. Runtime snapshots additionally prove only the permanent root Fiber
remains; Service and Event assertions observe Core's public semantic surfaces.
The WASIp2 cancellation test reads the real `ResourceTable` population before
cancellation and matches that exact count at Store drop. All terminal snapshots
are `{0, 0, 0, 0, 0, 0}`.

Historical T092 coordinates and SHA-256 receipts:

```text
cordis:plugin/plugin@0.1.0
wasmtime 50.0.1
a52a2c8a80b013b8375456b5cb278089c1ef369b35faee1f1211be3ee5e7ba9f  c-guest.component.wasm
405df3b5d4a2d1b533c3f8a8617f98a55800c837e1a56be3c5a63d58d5f64f06  rust-guest.component.wasm
fbe5d08d749af26b10d8042ad05c459dd3a7b1c06a61b229a6935bfe40576b08  wasi-guest.component.wasm
2f50d1670fbf5a0cbf8e69d429d766291a2ffc46d8d49cf710365837d38107c6  wit/world.wit
```

For the current checkout, `scripts/verify-wasm-stage.sh report` checks the
current fixture and WIT digests. The WASIp2 builder removes the optional
WebAssembly `name` custom section after componentization because LLVM can
generate different private function-name suffixes for different build paths.
The executable code, WIT interface, and producer metadata are preserved.

## Deviations and limits

- Current official WASIp2 has no subprocess host interface. The gate adds no
  private WIT facsimile, source patch, shim or compatibility branch; subprocess
  remains unavailable until the official seam exists.
- C proves the same language-neutral Cordis WIT and generation semantics. The
  checked WASIp2 capability probe is a separate real Component generated from
  the official packages; no claim is made that the C fixture imports every WASI
  interface.
- This is the disposable Wasmtime Component executor stage, not the portable
  contract stage or the Rust DSH release gate.
- The repository-wide Clippy/toolchain diagnostic drift recorded by T090 is
  outside this stage diff. The parent owns the single canonical T092 gate.

## Stop conditions

Do not proceed to the portable-contract stage if any of these becomes true:

1. a regenerated Component or the WIT world differs from the recorded hash;
2. a Component bypasses the catalog, Loader or a real Core Fiber;
3. a terminal path leaves any Store, instance, guest future, actor stream,
   opaque handle, Component/WASI resource, Service occurrence or Event
   registration live;
4. trap, cancellation, restart, shutdown, dispose or hard interruption affects
   a healthy peer, loses the ordinary Wasmtime source chain, or changes the
   exact official WASIp2 `access-denied` value reported through the guest
   contract;
5. Cordis introduces a grant, allowlist, permission tier, configurable resource
   budget, controlled filesystem, shadow lifecycle or duplicate semantic store;
6. an official host capability is represented by private WIT, a patch, wrapper,
   shim, monkey patch or application-specific branch.
