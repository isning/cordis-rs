# T103 cancellation boundaries

Run `node scripts/verify-t103.mjs`, then `node scripts/validate-ticket-evidence.mjs T103 target/production/T103/receipt.json`.

Preparation is synchronous before residency attachment. The new Core race-barrier test aborts the awaiting caller while its blocking preparation is paused, then releases and joins the orphan candidate's destruction: it is never admitted or applied. Instantiate evidence covers both sides of allocation: cancellation before allocation publishes nothing and needs neither cancellation nor close, while cancellation after allocation but before delivery performs one cancellation, no close, and reaches terminal empty residency. Apply evidence pauses activation after delivery and aborts creation; Core creation ownership must close that delivered instance exactly once and unlink. The post-allocation executor tests also prove a subsequent healthy creation works without conflating its cleanup counters with the cancelled generation's terminal classification.

The verifier reuses T107 supervision and T102 failure-receipt self-tests, including deletion-sensitive startup invalidation and interrupted descendant draining. Its internal self-test bypass is fail-closed: a bypassed run that reaches evidence publication produces an invalid-evidence failure receipt, never a pass. Each named test and terminal fact is required before success. Adjacent lifecycle_barriers and generation_ownership suites run under supervision. Failure receipts retain exact phase, terminal classification and log digest.

No canonical ticket gates were run; the task restriction overrides the generic AGENTS.md pre-commit gate instruction. No production lifecycle state or DSH changes were introduced.
