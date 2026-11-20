# T105 provider drift

Run `node scripts/verify-t105.mjs`, then
`node scripts/validate-ticket-evidence.mjs T105 target/production/T105/receipt.json`.

The Core unit test uses PORTABLE_COMPLETION_PROBE and PORTABLE_RESULT_PROBE
to pause invocation after the callback sends its accepted old packet (marker 105).
Provider disposal joins callback cleanup while settlement remains paused. A same-name,
same-contract replacement returns marker 205 through fresh lookup before the old
invocation resumes. The retained old reference rejects with StaleOccurrence; the
resumed invocation returns exactly marker 105. Completion cleanup is observed once
and terminal snapshots require zero services and ordinary Fibers. Semaphore handshakes
synchronize the race; the existing bounded disposal timeout is only a failure guard.
Production authority and semantics are unchanged.

The executor cancellation test remains adjacent coverage. The verifier runs both tests,
the Core portable admission suite, and the executor portable Service suite.
The negative control substitutes the replacement packet for the old accepted settlement
at the focused test's settlement assertion. It fails specifically with
"old accepted settlement must not rebind to replacement" (205 versus 105), rather
than a call-count mismatch. The actual failure output is retained in
target/production/T105/negative-control.log; the mutation was restored before verification.

The supervisor harness follows T104: receipts are deleted before startup parsing,
failures record exact phase and terminal plus log digest, invalid start uses a
read-only stale sentinel, bypass cannot publish pass, and SIGTERM waits for child
process-group drain. The self-test checks those receipts before passing evidence
can be emitted. The receipt carries all three exact production-plan assertion IDs
and the current source revision. Canonical gates are excluded by task instruction.
