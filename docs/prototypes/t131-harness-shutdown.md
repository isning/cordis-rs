# T131 — Core-owned Harness/Roster shutdown

T131 graduates the concrete T130 need recorded by ADR 0046. One real
`LoadOutcome` freezes actual `LoadPlan` membership. `LoadOutcome::shutdown`
transfers that roster into a move-only Core transaction; tests never reconstruct
membership with a local vector.

## Transaction

1. Consume the delivered roster so only one Harness transaction can be started.
2. Lock every exact generation gate, commit the complete roster's terminal
   claims synchronously, then release admission. No member drain begins before
   this atomic roster commit.
3. Visit the already-claimed members in reverse Loader execution order and join full cleanup,
   publication withdrawal, Registry unlink, and retained capability receipts.
4. Continue after cleanup failure or panic because Fiber generation drains are
   already attempt-all.
5. After every Fiber terminal barrier, retire each distinct executor domain in
   reverse occurrence order. Returned errors and panics are contained and later
   domains are still attempted.

Executor domains are Core membership objects, not outcome-local callbacks.
Every Loader or direct spawn acquires one exact Fiber membership lease and its
terminal barrier releases it. An outcome shutdown reports `Retained { members }`
while another outcome/direct Fiber remains and records a retirement obligation
in the shared domain. The final lease release executes and joins that obligation,
including when every `LoadOutcome` was already consumed and the final member is
a direct spawn.

Every domain has one retained `Open`, `ShuttingDown`, or `Closed(result)` state.
Concurrent shutdown callers join the same `ShuttingDown` completion. Callback
failure or panic is retained as the immutable closed result and is projected into
each Harness receipt without retrying the callback or reporting early success.
The Fiber terminal path joins this release before publishing `Disposed`.
Committed era replacement holds one temporary domain lease across the identity
handoff and explicitly joins its release after successor success, apply failure,
or contained input-drop panic; `Drop` is only an interruption fallback.

The receipt has one row per exact `EntryId` + `FiberId` + opaque generation
capability, with claim winner,
terminal state, and original Effect failure kind/diagnostic, plus one row per
opaque exact runtime-domain identity and its shutdown/error/panic outcome.

The transaction runs on Core's completion runtime after commit. Cancellation of
the awaiting caller cannot abandon it. Concurrent restart and dispose cannot
create another winner. Unrelated Runtime Fibers are not roster members and remain
healthy.

## Acceptance

- `cordis-loader/tests/shutdown.rs` proves atomic all-member claim, reverse
  ordering, attempt-all cleanup/domain error/domain panic, caller cancellation,
  and concurrent restart/dispose.
- `portable_wasm::harness_shutdown_joins_zero_credit_sender` shuts the graph
  down at the zero-credit sender barrier. Its sibling
  `harness_shutdown_joins_pending_source_control_receive_after_zero_credit_checkpoint`
  proves the real generated Wasm provider/controller/bootstrap graph first
  reaches a zero-credit sender checkpoint, then starts a real receive without
  granting credit. Shutdown begins with both operations pending and joins all three
  Stores/generations, preserves an unrelated healthy Fiber, and reaches exact
  Core/Wasm zero.
- `portable_wasm::one_catalog_load_plan_owns_all_nine_generated_capability_cells`
  uses the same transaction for the full 20-occurrence generated matrix and
  shuts V8 actor domains only after their Fibers terminate.
- `t129_v8_park_lifecycle::harness_shutdown_joins_real_parked_v8_callback_before_domain_shutdown`
  proves a real active cross-actor callback remains joined by the roster barrier
  before either V8 compatibility domain retires.
- `shared_v8_domain_retires_only_after_every_outcome_and_direct_member_end`
  proves both outcomes retain a V8 domain shared with a direct spawn and the
  direct Fiber's final terminal barrier closes it without another Harness.
- Core domain-transaction tests prove concurrent callers join one callback and
  that callback error/panic results remain observable to later joiners.

Stream readiness uses retained Core watch acknowledgements for exact waiter
counts. The acceptance has no snapshot/yield polling loop or timeout-based
correctness.

The verifier extracts the Harness stream scenario and rejects the previous
`snapshot`/`yield_now` polling shape. Both zero-credit sender and pending receive
use retained Core waiter checkpoints.

Run `scripts/verify-t131-harness-shutdown.sh`. The verifier enumerates exact test
names before running them, so deleting or renaming a required path fails.
