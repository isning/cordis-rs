# T011 foreign post-delivery cancellation

Baseline: T010 commit `7c86bad87b8e92a47a65fa5e0b975b46c71940e6`.

## Ownership boundary

T010 ends at `PluginExecutor::instantiate -> Ready(Ok(instance))`. After that
handoff, `ForeignPlugin::apply` places the instance behind one move-only lease,
registers its terminal `close` as an ordinary generation Effect, and only then
enters `ForeignInstance::activate`.

The T011 barrier stops inside `activate`, after delivery and close ownership
commit. Dropping the caller's `Context::spawn` future drops the activation
future and returns the leased instance to the core-owned close cell. The
existing `CreationGuard` then completes generation rollback, Fiber disposal and
exact Registry unlink independently of caller polling. No executor cleanup
ledger or second terminal owner is introduced.

## Deterministic trace

```text
prepare
instantiate(1) -> instance delivered
close Effect registered
activate(1) -> deterministic wait
caller aborts spawn
InstanceLease -> core-owned close cell
CreationGuard -> close(1) exactly once -> Fiber Removed
Runtime ordinary Fibers=0, Services=0
guest live=0, closed=1, pre-delivery-cancelled=0
healthy generation 2 -> Active -> close(2) -> Disposed
```

The shared fake distinguishes an unclosed instance dropped before delivery
from one dropped after delivery. This contract observes only `Close(1)` and
never `CancelBeforeDelivery` or `DropAfterDelivery`, proving the committed
generation Effect—not Rust value drop—reached terminal executor cleanup.

## Verification

```bash
cargo test -p cordis-executor --features experimental-foreign \
  --test foreign_plugin \
  --test pending_convergence \
  --test failure_rollback \
  --test pre_delivery_cancellation \
  --test post_delivery_cancellation
```

The barrier and Runtime residency observations contain no elapsed sleeps. The
test waits for the same admitted FiberId's `Removed` record before reading the
public terminal snapshot and immutable fake trace.
