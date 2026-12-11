# T123 generation-scoped guest-tail suspension

T123 adds one generic executor seam for generated waterfall consumers. It does
not add an Event dispatcher, registry, listener list, or `Next` implementation.
Core's `EventStore` retains and drives the original waterfall future.

The executor first commits an asynchronous cleanup occurrence against the
captured exact generation, then starts a framework-owned supervisor while
holding its private owner state. If admission loses to disposal, no guest task
starts. The occurrence owns cancellation and completion; it never binds
through a plain Context to a replacement generation and no caller owns a task
handle.

The first turn drives it until Core invokes the mandatory tail and returns the
transformed packet to the guest. The guest executes its generated tail in its
ordinary V8 isolate or Wasmtime Store turn. A consuming opaque handle then
resumes the same Core future with exactly one success or failure outcome.
Dropping either caller only signals cancellation. The generation-journal
occurrence remains armed until the framework supervisor has stopped the Core
future and published its shared completion receipt; only that supervisor may
then disarm the occurrence. Concurrent disposal, restart, shutdown, or hard
interruption therefore waits at the existing terminal barrier. Result
publication is not completion: normal and no-tail callers await the same
completion receipt before returning. A closed tail-request channel or failed
tail-result send likewise cancels and awaits that supervisor before returning
the typed `TailNotRequested` failure.

Cancellation and completion receipts use retained `watch` state rather than
edge-triggered notifications, so publication between a waiter's state check
and await cannot be lost. Both generated adapters also resume the original
Core invocation on guest-tail failure: V8 sends a structured code/message
outcome and the Wasm WIT uses
`waterfall-outcome::{success,failure,panic}`. Codec or domain rejection resumes
as a returned failure, while a V8 runtime throw or Component trap resumes via
Core's existing panic containment. Every outcome settles the same occurrence
instead of abandoning the suspension for later generation cleanup.

This two-turn protocol is required because neither a serialized V8 isolate nor
a Wasmtime Store may be re-entered while its importing call is suspended. It
also rejects the tempting but incorrect alternative of precomputing a guest
tail: the focused V8 RED produced `v8:tail:native-after`, while the retained
Core invocation produces `v8-tail:native-before:v8:native-after`. The real
Component produces `wasm-tail:native-before:wasm:native-after` through the same
semantic seam.

The public supported API is unchanged. The suspension types and generated
host operations remain behind the existing unsupported foreign/internal
adapter boundary. No permission, grant, allowlist, budget, DSH-specific branch,
Event-name dispatch, JSON bridge, or compatibility source patch is involved.

Focused verification:

Active generated V8 and Wasm consumers retain their generation Context and
enter the same Core-owned waterfall from an existing portable Service callback.
The focused lifecycle matrix observes one live suspension before caller
cancellation, restart, disposal, or hard interruption, then requires the exact
generation barrier and every adapter/Store/Core ledger to return to zero.
Both real generated consumers also retain the same opaque suspension only
inside their unsupported test fixtures: the first resume commits the Core tail,
while a direct second resume of that same representation returns the adapter's
typed `portable/already-used` or WIT `already-used` refusal. The tests require one Core side effect, a healthy
peer, and zero adapter, Store, task, and Core ledgers; no production control
surface is exposed.

V8 terminal control retains each activation-issued `ForeignContext` capability
inside one actor-owned domain-control state; it is not recovered from
observation. Callback admission atomically publishes one exact-generation
isolate turn there. Hard interrupt atomically changes domain admission from
`Open` to `Interrupt(claim)` and claims that turn before terminating V8. The actor cancels
V8's termination state as that exact turn exits and acknowledges the same
turn-scoped request. Immediately after that irreversible claim, a framework-owned
supervisor concurrently drives the target generation's Core disposal and waits
for the actor reset acknowledgement. Only after both complete does it reopen
domain admission and publish a shared completion receipt; the interrupt caller
only awaits that receipt, so cancelling the caller cannot detach or cancel the
transaction. Request publication, `terminate_execution`, turn
completion, `cancel_terminate_execution`, and acknowledgement are serialized by
the actor-owned domain-control state. Closing is identity-bearing:
`Interrupt(claim)` may reopen only when the supervisor still owns that exact
claim, while domain-wide `Shutdown` permanently supersedes any interrupt claim,
joins its post-commit transaction, and cannot be reopened by its late receipt.
An actor panic performs the same terminal handshake boundary: it permanently
upgrades admission to `Shutdown`, takes the active turn and drops its terminal
acknowledgement after the unwound isolate has cleared termination state. The
framework supervisor therefore finishes exact-generation Core disposal and its
receipt without reopening the crashed domain.
No replacement turn can enter between target selection and
termination, while unrelated same-domain generations remain active. Domain
shutdown remains domain-wide: it permanently commits the `Shutdown` transition,
rejects new preparation/allocation and activation commits, and disposes every
already-committed generation before joining the actor. The only reverse edge is
the ordinary Fiber disposer calling
the idempotent actor-instance `close`; `close` never initiates terminal control,
so actor cleanup and the Core terminal barrier cannot recursively own each
other.

The checkpoint operations, magic fixture labels, duplicate-resume hook and
public harness constructors compile only with each prototype crate's
default-off `test-support` feature. The ordinary host facade contains no
checkpoint operation or duplicate-resume branch, and the focused test targets
declare the feature explicitly. Cancellation must drain to zero while the
original Fiber remains Active and then accept another call in that same
generation; restart exercises the replacement; roster/actor shutdown joins the
live suspension; and hard interruption leaves an unrelated native peer healthy.

```bash
cargo test --locked -p cordis-executor --features experimental-foreign \
  --test portable_event
cargo test --locked -p cordis-executor --features experimental-foreign \
  published_result_does_not_count_as_joined_task_completion
cargo test --locked -p cordis-js-exact-prototype --features test-support --test portable_event_v8 \
  generated_v8_waterfall
cargo test --locked -p cordis-wasm-prototype --features test-support --test portable_event_wasm \
  wasm_waterfall
node crates/cordis-executor/scripts/generate-portable-event.mjs --check
bash scripts/build-component-fixtures.sh rust --verify
```
