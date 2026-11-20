# Harness shutdown is a Core terminal transaction over a frozen delivered roster

Status: accepted

A consumer may freeze the Fibers delivered by one real Loader execution into a
move-only Harness shutdown transaction. Loader supplies membership and reverse
dependency order from the immutable `LoadPlan` outcome; Core owns the committed
terminal transaction. It atomically closes admission for the complete exact
roster before any cleanup begins, then joins each Fiber's terminal barrier in
reverse execution order, attempt-all, and only then retires each distinct executor domain.
Caller cancellation cannot abandon the committed transaction.

Executor-domain retirement is guarded by a Core-owned exact Fiber membership
lease. Loader and direct spawn use the same membership state. A Harness that
does not own the final member records the retained member count and leaves the
retirement obligation in the shared domain transaction. The final lease release
starts and joins that obligation even when the final member is a direct Fiber
with no remaining Harness.

Domain retirement is one retained `Open -> ShuttingDown -> Closed(result)`
transaction. Concurrent retirement callers join the same completion. Returned
errors and panics become the immutable closed result, so later observers receive
the original structured outcome rather than an early or invented success.
The Fiber releases and, when required, joins its domain lease before publishing
`Disposed`. Era replacement carries one handoff lease across the source/successor
gap and explicitly joins its release on successful and failed committed paths.

This is not Fiber parenthood, Runtime-wide shutdown, Registry enumeration, or a
second cleanup journal. Membership consists only of explicitly delivered
`FiberHandle`s, every generation still owns its own resources, concurrent
restart/dispose/hard-interrupt claims coalesce through the existing Fiber terminal
arbiter, and unrelated Fibers in the same Runtime remain live. The structured
receipt reports exact Loader entry/Fiber/generation identity, claim outcome, final state,
contained cleanup diagnostics, and per-domain shutdown outcome without changing
the original lifecycle diagnostics. Domain panic is contained like a returned
error and cannot prevent later domain retirement.

## Rationale

The generated capability matrix has a concrete three-generation stream graph:
provider, source controller, and bootstrap. A zero-credit sender can be parked
across all three executor domains. Hand-written reverse `Vec<FiberHandle>` loops
cannot establish that caller cancellation, cleanup failure, terminal races, and
domain retirement share one completion barrier. A Core-owned transaction can,
while Loader remains the only authority for declarative membership and ordering.

## Deletion test

Delete the transaction and the T130 acceptance must again manually dispose graph
members and shut executor domains. Then cancellation between Fiber disposal and
domain retirement leaks actor/Store state, and no retained receipt names the
completed roster. Keeping the transaction therefore removes demonstrated
duplicated lifecycle choreography rather than adding a speculative owner.

## Limits

The permanent root Fiber is never a roster member. Dropping `LoadOutcome` remains
inert. Runtime-wide detach-all shutdown and discovery of arbitrary resident Fibers
remain absent.
