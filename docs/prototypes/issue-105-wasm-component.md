# Issue 105: Wasmtime Component lifecycle prototype

Status: disposable prototype on the issue-103 foreign executor seam. This is
not a supported public ABI.

## Required-proof status

The executor now owns a per-generation Store actor. Core-owned responder and
mapper callbacks retain only a weak actor capability plus the generation-local
callback id; they invoke the guest after activation without exposing a Store to
Core. Typed `ForeignContext` operations publish and consume the fixture Service
contracts and register/query/waterfall through the authoritative Core stores.

Attachment entries declare `borrowed` or `owned`; duplicate transfer of one
owned handle is rejected as malformed ABI data. The exact profile is trusted:
it adds no Cordis permission grants or configurable resource budgets. Fixtures
also register Effects successfully and then return a guest error or trap;
Fiber rollback leaves no guest Store or Fiber.

## Proven boundary

The prototype uses `wasmtime = 50.0.1` with the 0.2 Component Model. A
`WasmEngine` owns one shareable `Engine`, the generation allocator and aggregate
resource observation. Any number of `WasmExecutor` frontends may borrow that
owner. `prepare` compiles a `Component` and creates a shareable typed
`PluginPre`; every Cordis Fiber generation creates a fresh async `Store` and
instance. Prepared definitions cannot cross to a different `WasmEngine`. The
raw Engine, Store and instance never leave the adapter.

`ForeignPlugin<WasmExecutor>` is still an ordinary Cordis `Plugin`, so the
existing Fiber owns admission, activation publication, rollback, restart and
terminal Effects. The Component adapter has no Registry, Service store, Event
store, dependency graph or cleanup ledger of its own.

The T085 acceptance composition registers that ordinary Plugin preparation in
the existing immutable `PreparedTargetCatalog`. A declarative `PluginEntry`
then travels through the unchanged `LoadPlan::load` path and yields the normal
`EntryOutcome::Spawned` or `EntryOutcome::Failed`. The adapter has no second
Loader or outcome tree; `cordis-loader` and `cordis-package` are test-only
dependencies of this disposable prototype.

The base WIT package is `cordis:plugin@0.1.0` and the world is
`cordis:plugin/plugin@0.1.0`. Generated bindings separate Context, Service,
Event and Effect interfaces. Admission calls the generated guest descriptor
and requires the exact plugin id, world declaration,
`cordis:value-packet@0.1.0`, operation ids and portable Service/Event contract
coordinates and schema digests declared by the host configuration. Operation
declarations must also be structurally valid and duplicate-free. The typed
`PluginPre` additionally checks the Component's actual
imports and exports. The trusted host linker contains the Cordis interfaces
and the standard WASIp2 interfaces supplied by Wasmtime.

The non-recursive value packet is a node table containing unit, booleans,
signed/unsigned integers, float64, text, bytes, sequence references, named
field references and owned/borrowed host attachment indices. The host validates
root and child references, attachment indices and cycles across the complete
node table before a packet crosses a semantic operation boundary. That includes
packets returned by native Service providers and packets sent from native Event
listeners into a guest callback. Imported Event dispatch enters the
authoritative Core EventStore: query uses the typed query algebra and flow uses
an identity-tailed typed waterfall. Graph validation uses an explicit iterative
DFS, so trusted packets have no artificial depth limit and do not consume the
native call stack recursively. It is not JSON.

## Lifecycle evidence

The Rust and C fixtures both call the host registration import during
activation. The host maps that request to `ForeignContext::effect_sync`, so the
real Cordis generation owns it. A successful activation is not reported until
that import has returned; this is the registration barrier.

During terminal drain, the Cordis Effect first makes the guest callback ready.
The Wasmtime instance then invokes that callback and performs cleanup in this
observable order:

```text
guest-disposer:gN:c7
guest-disposer:gN:c8
guest-close:gN
resource-drop:gN
store-drop:gN
```

The Rust guest registers `c8` before `c7`; observing `c7` before `c8`
therefore proves that Cordis drains the guest-owned registrations in strict
LIFO order before closing the instance and releasing Wasmtime resources.
If a disposer traps or returns an error, later LIFO disposers and guest `close`
are still attempted before the guest resource and Store are released; the first
failure is returned only after that complete terminal drain.

Restart preserves the Fiber identity while creating a new generation and a
new Store. A retained `ForeignContext` from the old generation returns
`ForeignContextError::StaleGeneration`. Admission and activation failures
leave no live Store and no non-root Fiber.

## Failure and trusted execution model

`FailureKind` keeps guest-returned errors, traps, ABI/link failures, host
failures and lifecycle cancellation distinct. Wasmtime and operating-system
resource failures retain their original error text and are not normalized into
a Cordis policy denial. There is no Cordis memory, fuel, epoch, wall-time,
handle, resource or in-flight quota in this trusted same-process profile.

A trapping or hard-interrupted Rust Component is run beside a live C Component
on the same Engine. Each has its own Store and instance. The caller gives the
target configuration a dedicated `WasmGenerationControlPort`; that port binds
only the exact generation created from that configuration. Observation never
stores or returns an operational `ForeignContext`; it publishes immutable trace
and resource facts only. Hard interruption targets the caller-owned capability and
releases only that generation's Store, instance, guest-call future, actor
guest-issued registration handles and guest resource while the same-identity
peer remains Active. The asynchronous control operation returns only after the
Core-owned Fiber terminal barrier has published `Disposed`, unlinked the exact
Registry occurrence and reclaimed the target generation. The command stream is
owned by the actor task and is
released when that task terminates; a retained FiberHandle never keeps a dead
stream counted. The actor task holds only a weak reference to its caller-side
handle, so cancellation or a disposer failure drops the final sender and lets
the runtime terminate. The same generation capability can also interrupt a
guest call after ordinary disposal has already claimed the Fiber; it joins the
existing Core-owned terminal barrier instead of creating a second lifecycle.
No executor control surface bypasses core lifecycle
ownership. The resource fields, including waterfall suspensions, are read
under one lock, so each `WasmResourceSnapshot` is a consistent sample. Epoch progress runs only while
instantiation, descriptor, activation, invocation, disposer or close guest code
is executing. It is a lifecycle-interruption seam, not a deadline, quota or
policy budget.

The trusted-profile proof also runs a 2,048-node packet that the removed
1,024-node policy rejected, then performs reverse teardown through the actual
`examples_common::Roster` consumer used by the Harness examples. Every terminal
path finishes with an exact zero Store, instance, future, stream, handle and
resource ledger.

## Reproducible fixture matrix

Run:

```bash
bash scripts/build-component-fixtures.sh
```

| Fixture | Guest toolchain | Component ABI | Purpose |
| --- | --- | --- | --- |
| `rust-guest` | pinned Nix Rust + `wit-bindgen` 0.63.0 | 0.2 | registration, callback disposer, close, trap, guest error, spin and generated portable Service consumption |
| `c-guest` | `wit-bindgen c` 0.63.0 + Nix `wasm32-unknown-wasip1-clang` 21.1.8 | 0.2 | independently generated second-language Component, no imported WASI interface |
| `wasi-guest` | Nix Rust + `wit-bindgen` 0.63.0 | 0.2 | trusted Component exercising filesystem, sockets, clocks, random, CLI environment and stdio through generation-owned host adapters |
| malformed / empty Component | inline bytes | invalid / mismatched | compile and typed-world admission refusals |

The checked-in Component binaries are test fixtures. The script rebuilds and
validates them, then records SHA-256 digests under ignored `.scratch` output.
`scripts/build-component-fixtures.sh wasi --verify` independently regenerates
the passthrough fixture with its Nix-provided guest toolchain; `--update`
updates the checked-in bytes deliberately.

TinyGo 0.43.0 was evaluated for the second-language fixture. Its generated
bindings depend on `runtime.Pinner` through `go.bytecodealliance.org/pkg` 0.4.0,
which TinyGo does not provide. That matrix row is not claimed as working; C is
the independently usable second language.

## 0.3 async stop condition

Wasmtime 50.0.1's host API is configured with async imports and exports, and
Store execution is async. The admitted WIT package remains the stable 0.2
Component Model base world. No available guest toolchain in this run produced
an interoperable 0.3 async Component for this world, so the prototype does not
claim 0.3 async ABI support. Advancing that row requires two independent guest
toolchains that emit the same finalized async WIT contract and pass the same
Fiber rollback/cleanup suite; it must not be represented by silently changing
the 0.2 base world.

## Verification

Focused proof:

```bash
cargo test -p cordis-wasm-prototype --test component_lifecycle
cargo test -p cordis-wasm-prototype --test shared_engine_store
cargo test -p cordis-wasm-prototype --test component_loader
cargo test -p cordis-wasm-prototype --test trusted_profile_t090
```

The test suite proves Rust and C Components, exact ABI admission, real
trusted WASI host passthrough, real Fiber restart/dispose, registration rollback,
stale handles, strict cleanup order, target-specific hard-interrupt cleanup,
Harness shutdown and same-Engine isolation without a Cordis permission or budget
layer.
The Loader proof additionally covers one real Component becoming an ACTIVE
Fiber, generation authority becoming stale after disposal, exact activation
rollback diagnostics, and a zero terminal resource ledger.
