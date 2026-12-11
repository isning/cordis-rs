# T125 — generation-owned Wasm Context capability

T125 changes the canonical experimental Component world so `activate` transfers
an owned `context` resource to the guest instance. The instance may retain that
resource and use generated Service and Event operations after activation has
returned. This is a lifetime correction, not a new authority surface.

## Authority and lifecycle

- The authoritative identity remains Core's exact `Fiber` generation held by
  `ForeignContext`. The WIT resource representation is opaque and Store-local.
- Every imported operation validates the Store-local resource and then enters
  the existing `ForeignContext` Service/Event operation, which revalidates the
  exact generation, realm and occurrence at its commit boundary.
- Restart creates a new Store, a new owned Context resource and a distinct Core
  generation. The old resource becomes unusable when its Store is destroyed.
- Dispose, shutdown and hard interruption converge through the Core terminal
  barrier. The Store, actor future/stream, registrations, Component instance
  resource and retained Context are retired before that barrier completes.
- Caller cancellation does not create a second owner. An active guest callback
  remains generation-owned and exact-generation hard interruption drains it.

There is no command registry, shadow dispatcher, JSON bridge, package-specific
branch, permission layer or execution budget in this change. The fixture's
`retained-context` configuration selects acceptance behavior only; production
dispatch continues through Core's authoritative EventStore and ServiceStore.

## Real Component evidence

`active_component_callback_uses_its_retained_generation_context` activates the
tracked Rust Component, returns from activation, then enters the guest through
Core's query Event. The generated callback uses its retained Context to publish
a Service. Restart proves generation `g1` becomes `g2`; disposal withdraws the
Service and reaches the exact zero Wasm ledger.

`hard_interrupt_revokes_a_retained_context_and_drains_its_active_callback`
starts a post-activation callback, cancels its caller, and interrupts the exact
generation while a healthy Component remains Active. The target reaches
`Disposed`, the healthy peer's ledger is unchanged, and final peer disposal
returns the complete ledger and runtime residency to zero/root-only.

The Rust, C and WASIp2 fixtures all receive and retain the owned Context. Their
tracked Components and canonical WIT are rebuilt by:

```bash
bash scripts/build-component-fixtures.sh all --verify
cargo test --locked -p cordis-wasm-prototype --test component_lifecycle \
  retained_context -- --test-threads=1
bash scripts/verify-wasm-stage.sh report
```

This remains an experimental Component ABI. It does not stabilize the portable
SDK or complete the Rust/JavaScript/Wasm matrix by itself; it supplies the
missing active-generation callback capability required by that matrix.
