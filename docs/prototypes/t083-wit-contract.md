# T083: fixed Cordis Component world

T083 freezes the first generated-binding coordinate without claiming that the
ABI is stable beyond its exact version:

- package: `cordis:plugin@0.1.0`;
- world: `cordis:plugin/plugin@0.1.0`;
- shared interface: `cordis:plugin/types@0.1.0`;
- imported interfaces: `context`, `service`, `event`, and `effect` at
  `cordis:plugin/*@0.1.0`;
- exported interface: `cordis:plugin/guest-plugin@0.1.0`;
- value schema: `cordis:value-packet@0.1.0`.

The WIT file is the one source for Wasmtime host bindings, Rust guest bindings,
and C guest bindings. `plugin-descriptor` reports the plugin id, exact world and
value-schema coordinates, typed Service/Event declarations and Effect contract
ids. A portable contract uses the exact identity approved by the architecture:
namespace, package, interface, exact version and canonical schema SHA-256. A
same-named contract is not accepted by name or SemVer range.

## Admission and ownership

The trusted host links Wasmtime's standard WASIp2 interfaces. After a Component
is compiled and linked, a fresh generation Store calls the generated
`descriptor` export before activation. The declared plugin id, world and value
schema must match. Service, Event and Effect ids plus every portable contract
coordinate and schema digest must exactly match the host declaration; identities
must also be structurally valid and duplicate-free. A mismatch fails with
`phase=descriptor terminal=rejected`; no Fiber reaches ACTIVE and Store,
instance, handle and guest-resource counters all return to zero.

The generated `context` resource is a generation identity, not a raw Wasmtime
Store handle. Service/Event/Effect host implementations use the existing
`ForeignContextCapability`. Registration publication is revalidated under the
core cleanup-journal lock against the captured generation, so an old Component
cannot publish into its replacement generation. Store, bindings and guest
resource remain inside the executor actor.

## TDD evidence

RED was recorded in two public-boundary failures:

1. replacing the mixed `host-context` interface with the fixed interfaces made
   the host and both guest languages fail generated-binding compilation;
2. adding the descriptor export made old Components fail link/admission, and
   there was no terminal counter covering instance, handle and resource state.

GREEN regenerates Rust and C Components from the same WIT, validates the guest
descriptor before activation, and asserts a real Rust Component owns exactly
one Store, one instance, two Effect handles and one guest resource while
ACTIVE. Normal dispose, descriptor rejection, guest error/trap, cancellation
and hard interruption finish with a zero `WasmResourceSnapshot` after the
ordinary Fiber lifecycle barrier drains registrations.

Rebuild and byte-check the tracked Components:

```bash
bash scripts/build-component-fixtures.sh all --verify
```

The original T083/T089 fixture builds recorded these historical digests:

- C: `a52a2c8a80b013b8375456b5cb278089c1ef369b35faee1f1211be3ee5e7ba9f`;
- Rust: `405df3b5d4a2d1b533c3f8a8617f98a55800c837e1a56be3c5a63d58d5f64f06`;
- WASI host-passthrough fixture (expanded by T089):
  `fbe5d08d749af26b10d8042ad05c459dd3a7b1c06a61b229a6935bfe40576b08`.

All Nix-provided fixture tools are resolved from Nixpkgs commit
`d4f25a3e562008648d45bcf2d70bcc7422cad84e`; the build script does not use a
caller's floating `nixpkgs` registry entry and enforces the pinned NAR hash.
The WASI fixture's standard packages are fetched from `wasi.dev` through the
digest-locked `wkg.lock`, rather than locally re-declaring partial official
interfaces. Its fixture world is generated from the canonical Cordis world by
adding only those official WASIp2 imports, and the build refuses a stale copy.

The focused lifecycle suite passes and the experimental foreign
executor suite passes 8 tests with the pinned Nix Rust toolchain. Workspace all-feature Clippy,
rustdoc with warnings denied, formatting, toolchain, version and vocabulary
contracts also pass. The complete workspace test reaches only the two
pre-existing pinned-toolchain trybuild text mismatches documented by T016;
neither golden snapshot is refreshed by this ticket.

## Deliberate boundary

This ticket fixes the generated ABI shape and exact coordinates. T084 owns the
production shared-Engine/generation-Store layer; T085 owns Loader integration;
T086–T088 own stabilized portable Service, Event and Effect behavior. The
working prototype exercises those paths through the real core owners, but this
ticket does not promote its fixture contract ids or application-specific typed
facades to a stable public SDK. The base world remains sync-shaped WIT backed by
async Wasmtime host functions. No finalized multi-language 0.3 async toolchain
is claimed.

## Portable event registration extension

The base `cordis:plugin/portable-event@0.1.0` interface keeps its existing
types and functions. `register-observer` and `register-mapper` belong to
`cordis:plugin/portable-event-registration@0.1.0`. The extension reuses the
base event contract, error and listener-registration resource, so the existing
resource removal and ownership rules also apply to these two registrations.

Rust guest bindings select the WIT world
`cordis:plugin/plugin-with-event-registration@0.1.0`, which includes the base
world and adds the extension import. The descriptor still identifies the base
Cordis ABI. Wasmtime checks the extra import at link time, before the host
creates a generation Store. A base guest can therefore run on an
extension-aware host. An extension guest requires an extension-aware host and
is intentionally rejected during linking on a base-only host. The C and WASI
fixtures use the base world.

The Rust Component checked in at `8ec1189` activated and disposed through the
Loader on the extension-aware host, leaving a zero resource snapshot. Its
activation-trap path also rolled back to a zero snapshot. The rebuilt Rust
Component was rejected by the host at `8ec1189` with an ABI link error naming
`cordis:plugin/portable-event-registration@0.1.0`. The old host recorded no
generation activity and a zero resource snapshot.
