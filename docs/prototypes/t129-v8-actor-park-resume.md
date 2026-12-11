# T129 V8 actor park/resume scheduler

T129 replaces the blocking V8 actor command lane with one generation-owned,
event-driven scheduler. The actor's current-thread Tokio runtime selects among
the active JavaScript promise, Deno event-loop progress, and queued actor work.
There is no polling interval or timeout in the correctness path.

## Authority and execution

- One actor thread remains the only owner of its non-`Send` `JsRuntime`.
- A portable provider invocation is one exact `ActiveGenerationTurn`, carrying
  both its actor instance and Core generation context.
- A callback command parks that turn in `DomainControlState`, starts a distinct
  nested turn for the same actor, executes it sequentially on the same isolate,
  publishes the result through the existing Core invocation registry, and
  resumes the exact parked turn.
- The nested turn uses the same Promise/event-loop/command-lane scheduler as
  the outer turn. It never recursively `block_on`s a V8 callback. While its
  Promise is pending, matching lifecycle control remains live and unrelated
  commands remain FIFO.
- Claim-bearing nested recursion is refused as
  `portable/js-nested-capability-recursion` before claims are installed.
- Only a `Close` for the exact parked instance, `Shutdown`, or a committed
  parked-generation interrupt may terminate the outer JavaScript invocation.
  An unrelated generation's `Close`, ordinary work, and read commands remain
  queued and run FIFO after the exact outer turn resumes.
- Same-generation capability re-entry continues to be rejected by Core; the
  scheduler does not relax admission or manufacture a host surrogate.

## Real proof

`portable_capability_v8` uses three generated V8 fixtures. A publishes a
capability and calls B through a portable Service; B borrows the transferred
owner and calls back into A; A parks and resumes; B then exercises a real Core
credit stream before retiring every claim. C starts the chain and observes the
response. Focused lifecycle fixtures stop the actor after the nested callback
has entered a real pending JavaScript Promise and the outer turn is parked,
then independently exercise caller cancellation, restart, dispose, shutdown,
and hard interrupt. They prove terminal-barrier joining,
stale occurrence replacement, a healthy peer/replacement, and zero actor/Core
capability, invocation, stream, resource, and thread ledgers. Before releasing
each deterministic park barrier, tests await an explicit Core terminal or
replacement claim, actor queue admission, interrupt claim, or shutdown claim.
They then assert that the lifecycle operation is still pending, the old
generation remains before its terminal barrier, and no replacement or consumer
side effect has crossed it. No elapsed-time poll or single scheduler yield is
used as admission evidence.

Core closing observation uses retained broadcast `watch` state, not a
single-consumer notification. Two cloned `ForeignContext` waiters are polled
pending before one replacement claim and both wake; another pair does the same
for one disposal claim. A claim published while subscribers are pending is
retained and broadcast rather than consumed by only one waiter. Each waiter
also carries its captured exact generation: an old `ForeignContext` subscribing
after replacement has completed returns immediately, while a late disposal
subscriber observes the retained terminal claim.

The capability-specific error proof sends domain failure, plain throw/panic,
and malformed codec output through B back to the parked A turn. The generated
adapter retains an exact structured actor invocation/provider receipt (or
capability invocation/reference receipt for codec rejection) in a field
separate from code, message, and diagnostic. No text suffix or parsed string is
part of this protocol. The test compares the returned envelope with the exact
authoritative identities, then proves a healthy request still completes after
all three failures. Event receipts are not used as substitute evidence.

Run:

```bash
crates/cordis-js-exact-prototype/scripts/verify-t129-v8-park-resume.sh
```

The verifier first obtains both focused inventories from `cargo test -- --list`,
checks the four-test main suite and requires seven named lifecycle tests.
It runs each required test independently and also runs the Core generation
waiter regression.

## Subsequent completion

T129 closed the V8 actor scheduler prerequisite without claiming the broader
matrix at that checkpoint. T128 subsequently completed the generated
Rust/V8/Wasm wiring and the complete nine-cell matrix. Combined Rust-owned DSH acceptance is covered separately by the
[T117 differential](t117-dsh-differential.md).
