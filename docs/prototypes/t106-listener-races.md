# T106 listener races

The verifier runs channel-controlled remove-before-claim and claim-before-remove
checks, an unreached once snapshot check, competing barrier-started once
responder/mapper/Around dispatches, and a reentrant once waterfall.

Crate-private `cfg(test)` probes force the two cleanup operations to overlap after
the exact EventStore removal has committed and its lock has been released. One
schedule pauses manual removal while generation cleanup observes the occurrence
gone; the other pauses cleanup while manual removal is refused. Each retains the
removed Hook until release and then destroys its capture exactly once.

Two further probes surround gated registration without pausing under the cleanup
journal or EventStore locks. One pauses a fully committed registration while a
concurrent close drains it; the other pauses before admission while close commits,
then requires `InactiveContext` on resumption. These are exact controlled overlap
schedules, not an exhaustive interleaving proof. The probes compile only in Core
unit tests and add no supported or sibling API. All overlap and terminal facts are
required for receipt acceptance.

Negative controls generate a temporary dedicated integration target. Three
independent invocations remove `.once()` from exactly one responder, mapper, or
Around registration, introducing repeatable dispatch. Each must fail its own
callback-count assertion. A fourth adds a real second `Next::call` consumption;
the compiler must reject it with E0382 because Next consumes self. No local tail
duplication is used as cursor evidence. Ordinary tests read no mutation flags;
the verifier clears inherited T106_MUTATE_* flags. The temporary target is removed
after controls finish. Missing individual controls or schedules are rejected by
shared evidence validation and its self-test.

Run `node scripts/verify-t106.mjs`, then the production receipt validator.
The verifier includes failure-receipt self-tests and adjacent lifecycle owners.
