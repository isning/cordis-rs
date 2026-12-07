# T112 diagnostic delivery defect

The deterministic contract `contained::t112_host_diagnostic_write_failure_must_not_escape`
guards host diagnostic write errors. Run:

```sh
cargo test --offline -p cordis-core --lib t112_host_diagnostic_write_failure_must_not_escape
```

`report_text(None, ...)` previously used `eprintln!`, which panicked on stderr
write failure. The extracted private writer now treats delivery as best-effort;
its thread-local test seam returns an I/O error instead of writing. The contract
proves that error cannot unwind across the containment boundary. Reset on scope
exit prevents injection leaking between tests. No supported API changes.

This matters beyond detached observer delivery: synchronous containment callers
report before returning to their cleanup drain. A reporting panic can therefore
escape that boundary. This test proves the reporting defect, not a skipped
cleanup or an altered Registry ledger.

Current evidence and remaining acceptance are tracked in
[the T112 prototype](prototypes/t112-observer-diagnostic-isolation.md).
