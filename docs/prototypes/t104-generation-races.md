# T104 generation races

Native `Context` is Fiber-stable: registrations bind to its current open generation.
`ForeignContextCapability` captures exact-generation authority. The test captures
that capability before update, restart, dispose, or era swap and requires exactly
`StaleForeignGeneration` while cleanup is blocked and after it drains.

A channel barrier in the old generation cleanup proves each lifecycle operation
has begun revocation and cannot complete before release. Cleanup runs once, even
through repeated disposal. Update, restart, and era replacement contexts publish
successfully; dispose has no replacement. Every case ends with zero services and
zero ordinary fibers. No production Context semantics change is required.

Run `node scripts/verify-t104.mjs`, then
`node scripts/validate-ticket-evidence.mjs T104 target/production/T104/receipt.json`.
The verifier requires all four named tests and operation-specific terminal facts,
runs adjacent lifecycle suites, and supervises child process groups. Its failure
self-test checks stale receipt deletion, malformed input, a read-only unknown-phase
sentinel, bypass rejection, interruption, and exact failure phase/terminal/hash.
Evidence under target is generated locally and must be regenerated after commit.
