# T130 generated source-side stream control

T130 extends the existing generated native call seam so a declared call shape
can admit move-only Core stream halves. `NativePortableCallService` declares the
exact sender and receiver counts; reservation rejects every other shape before
callback work. `NativePortableAdmittedCall` exposes only the halves admitted by
Core for the destination generation.

Generated native stream wrappers can be staged into a call exactly once. The
source retains the peer half and drives credit/receive from a separate source
generation turn. Core remains the sole stream authority and owns rollback,
waiting senders, closure, stale-generation refusal, and terminal cleanup.

Focused seam:

```bash
cargo test --locked -p cordis-executor --features experimental-foreign \
  --test portable_capability_native \
  generated_native_call_admits_one_declared_stream_sender_half -- --exact
```

This first slice proves the reusable native admission seam and zero-credit
source/destination scheduling.

The canonical Echo schema now also declares the source-side stream-control
Service. The same schema generator emits:

- `GeneratedStreamControl` for native Rust;
- `streamControlDescriptor`, `provideStreamControl`, and
  `resolveStreamControl` for V8;
- `stream_control_contract`, `provide_stream_control`, and
  `resolve_stream_control` for Wasm.

The schema also owns all three protocol phases and the canonical stream-half roles. Bootstrap
requires one owner and one borrow; ordinary control requires no claims; the
destination call requires that pair plus one sender while the source retains
the receiver. Generated JavaScript and Wasm classifiers reject other shapes.
Generator mutation checks alter each destination admission count, so semantic
drift changes the generated bindings even when the Service coordinate is
unchanged. The schema deliberately fixes the only implemented half direction:
the source retains the receiver and the destination receives the sender.
Non-canonical roles are rejected before any binding is generated; there is no
runtime panic pretending that the opposite typed direction is supported.

Both generators contain deletion-resistant checks proving that changing the
stream-control coordinate changes their output. Fixture verification hashes
the canonical schema, all generated bindings, and the rebuilt Component.

The V8 binding supports all three protocol phases without a second control surface:
`resolveStreamControl.invokeCall()` carries the initial owner/borrow claims into
the independent source-control generation, while ordinary `invoke()` drives
credit and receive later. `provideStreamControl` receives the exact Core-
admitted claims as its second argument. This is the generated seam required by
the three-generation V8 design; no host-side claim surrogate is introduced.

All three sources now transfer a sender half at zero credit to the Wasm
destination. Rust uses its generated native controller. V8 uses separate
bootstrap and controller compatibility domains. Wasm uses separate bootstrap
and controller Stores. The destination's ordinary generated Echo turn blocks
until an ordinary generated StreamControl turn grants credit and receives the
exact item. The direct 3×3 harness and the combined 20-occurrence LoadPlan run
the same protocol without a FlowEvent, self-grant, pre-grant, recursive isolate,
or host surrogate.

Every Wasm-destination cell sends and receives two ordered items. The focused
Core seam proves rollback and half-survival. The focused Wasm path also
proves that disposing a destination with a zero-credit sender pending cancels
and joins the send before the terminal barrier, then returns all three Store and
Core ledgers to zero. A second focused path hard-interrupts that exact pending
destination generation, preserves an unrelated healthy native peer, joins the
woken sender, and reaches the same terminal-zero state. Restart likewise wakes
the old sender, establishes a replacement generation without inheriting its
stream half, and rejects use until a fresh bootstrap transfers new authority.
Cancelling the original caller does not abandon an admitted callback: framework
ownership retains the zero-credit send until provider disposal cancels and
joins it at the terminal barrier.

Restarting the independent Wasm source-controller makes the old control state
unusable until bootstrap runs again. Hard interruption removes that exact
controller occurrence; a fresh controller plus fresh bootstrap restores the
protocol and completes two ordered zero-credit sends.

The per-cell structured manifest reports only assertions executed by the shared
matrix harness. It deliberately does not claim an unrelated healthy peer for
each cell; peer isolation is exercised by the focused hard-interrupt and
Harness-shutdown paths instead of being synthesized into every receipt.

T131 closes the graph-shutdown boundary: the same real provider/controller/
bootstrap LoadPlan now enters `LoadOutcome::shutdown` while its sender is parked
at zero credit. Core joins all three terminal barriers, preserves an unrelated
healthy Fiber, and reaches exact Store/Core zero before executor-domain shutdown.

Every zero-credit transition in the direct matrix, lifecycle paths, and Harness
shutdown paths is admitted through the retained Core capability checkpoint.
Sender completion racing ahead of that checkpoint is a deterministic failure;
no polling, yield loop, sleep, or timeout establishes protocol correctness.
`verify-t130-stream-control.mjs` inventories those exact paths, rejects the old
polling shape, and retains the 20-occurrence and two-item-ordering evidence.

The focused Core call-seam test used by these generated adapters independently
proves precommit refusal rollback for sender and receiver halves, successful
sender-only and receiver-only transfer, survival of each opposite peer half,
cross-generation credit, and terminal cleanup. The T130 source check verifies
that test's transfer and rollback assertions. The T128 and T131 shell verifiers
check its inventory and execute it by exact name.
