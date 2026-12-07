# T109 JavaScript isolate retirement evidence

With the pinned Rust 1.98.1 toolchain on PATH, run the receipt controls, the
four exact owner tests, and the production receipt validator:

```sh
node scripts/verify-t109.mjs --self-test
node scripts/verify-t109.mjs
node scripts/validate-ticket-evidence.mjs T109 target/production/T109/receipt.json
```

- Apply enters the guest loop after a JavaScript checkpoint.
- The synchronous listener enters its guest loop through exact-profile
  `Context.emit`. The actor reports the enclosing activation phase.
- The async portable Around callback reaches its checkpoint before the hard
  interrupt claims the live turn. A fresh dispatch runs only the tail. A
  retained reference to a real Service occurrence on the retired actor fails
  with `StaleOccurrence`. The healthy peer retains its exact publication and
  still serves requests.
- The disposer enters its guest loop from the committed cleanup. The
  interruption reports exactly one cleanup failure.

Each owner rejects admission to the retired actor, compares allocated and closed
actor instance IDs for exact multiplicity, checks terminal resource counts, and
exercises a healthy peer. The tests drive the races with barriers. The verifier
supervises each exact owner, preserves its log, and records the failing stage
and process terminal on failure. The pass receipt binds all three acceptance
assertions to the combined owner log and records the source and toolchain
identities. T103 / #214 remains the issue dependency.
