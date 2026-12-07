# T112 observer diagnostic isolation

The host diagnostic write defect is fixed: the private diagnostic writer treats
I/O failure as best-effort. The distinct owner is
`contained::t112_host_diagnostic_write_failure_must_not_escape`.

Run `node scripts/verify-t112.mjs`, then its `--validate` and `--self-test`
modes. Evidence is written to `target/production/T112/receipt.json` with the
source revision, input and log SHA-256 hashes, precise failing owner and
supervisor terminal facts. The verifier reuses the process-group supervisor.

Assertion mapping:

- T112/A1/850dce168835: eight-case lifecycle matrix and host writer contract.
- T112/A2/86c6b6bb3e6d: channel handshake, reverse occurrence ledger, repeated
  disposal, zero remaining ordinary fibers, and an exact Core publication
  ledger that is identical for no observer, observer error, and observer panic.
- T112/A3/c4290192eee1: supervised owner execution and receipt validation.

The inventory self-test rejects deletion, equal-cardinality substitution,
missing inputs and false terminal claims. Two executable test-only source
mutants exercise the actual production seams: diagnostic delivery escaping as a
panic, and a Fiber drain stopping after its first claimed cleanup. Both must be
killed by their focused assertions. The mutation switches exist only in
`cfg(test)` state, are scoped to one thread or one Fiber, and cannot affect the
supported runtime surface.
