# T099 backpressure and call cancellation

T099 is a focused acceptance over the real generated Rust, V8 and Wasm
capability adapters. The ordinary T128 Catalog/LoadPlan supplies all nine
provider/consumer cells and one Core-owned capability authority. Each cell's
receipt retains the protocol facts emitted at the retained zero-credit
checkpoint, actual two-item receiver sequence, and executor/occurrence terminal
zero. No Runtime observation delivery participates in acceptance.

Focused lifecycle paths add caller cancellation, provider disposal, destination
hard interruption with a usable healthy peer, Harness-triggered consumer/source
receive shutdown, and the native caller/provider terminal race. Harness only
selects and orders the shutdown transaction; Core is the sole owner of admitted
work retention, cancellation, exact terminal claims, and barriers. Provider and
consumer failures retain their structured Core/contract error kind and code,
postcommit stage, and terminal outcome instead of collapsing to booleans. Each
path emits its result only after the authoritative Core checkpoint or terminal
barrier and exact zero ledger assertions. These paths use no sleep, timeout, or
snapshot polling as correctness mechanisms.

The native race holds provider cleanup at a deterministic barrier. Core's
retained terminal receipt names `provider-dispose` as the sole winner, counts
both contenders, and reports `caller-cancel` only after it joins that same
barrier. The hard-interrupt case likewise records the actual structured
`provider-panicked` trap returned to the blocked sender, its lifecycle stage,
terminal outcome, and disposed target state.

Core freezes the winner and contender count once, immediately before publishing
the authoritative terminal barrier. Receipt clones therefore return identical
values, while a cancel/finalizer arriving after that publication only joins the
completed barrier and cannot rewrite its history. Normal provider success uses
the distinct `Completed` claim; it is never classified as caller cancellation.
Focused tests exercise both the late-contender case and successful completion.
Claim admission, the sole winner, contender count, finalizer start, retained
outcome, and barrier publication are one mutex-protected Core state machine.
There is no pending-claim queue or secondary publisher. A deterministic
regression interleaves cancellation between cleanup and journal publication,
then races the second publisher and verifies both receipt clones retain the
same two-contender snapshot; a claimant arriving afterward only joins it.
Cleanup created for a bilateral admission that never commits is recorded as
`AdmissionRefused` with zero contenders, rather than being misreported as
provider disposal or caller cancellation. The verifier runs the adjacent Core
terminal suite plus operation and stream admission-refusal cases, proving typed
refusal, retained wakeups, no panic, and a zero capability ledger.
The stream case is not a generation precheck: a deterministic gate pauses only
after Core has allocated the real `StreamState` and installed its provider
cleanup receipt. Closing the consumer then makes the authoritative bilateral
admission refuse the stream with the original `StaleGeneration` error. Its
retained terminal receipt is exactly `AdmissionRefused` with zero contenders;
the provider callback remains uncalled, the journal/barrier completes, and the
shared capability ledger returns to zero after the surviving owner is released.
`verify-t099.sh` runs this exact named regression, so deleting or renaming the
post-precheck path fails verification.

The versioned canonical schema and generated Rust/V8/WIT/Wasm artifacts are the
same artifacts verified by T098. `verify-t099.sh` first executes the complete
fixed `verify-t098.sh` gate (including fixed hashes, guest-source inventory,
build-script identity, and pinned Nix identity). T099 embeds that gate's exact
receipt, including the complete contract,
Rust/V8/WIT/Component source-chain and pinned build identity in its own receipt,
then independently compares the embedded value with its own fixed expected
inventory. T099 also reruns the generators in `--check` mode rather than defining
another provenance model. There is no JSON/name-only
bridge, bare handle, shadow registry/dispatcher, permission policy, budget, or
compatibility patch.

```bash
bash scripts/verify-t099.sh
```

Removing a matrix cell, zero-credit or ordering fact, lifecycle receipt, or
terminal-zero assertion makes the verifier fail.
