# T108 concurrent cleanup failures

Base ancestry includes 27a6d7d1a296b598d3fb365b49f4fd1f97897e4d.

The EffectGroup fixture extends the attempt-all containment behavior exercised by
registry_removal::cleanup_failure_and_panic_do_not_stop_other_frozen_members and
the effects suite. Four children return an error, panic, succeed, and park on a
oneshot channel. Four retained arrival messages prove concurrent progress while
the parked child prevents the terminal barrier from completing. Release permits
completion; the report must contain exactly the panic and returned error, in
reverse-start order, with exact diagnostics. Repeated close must preserve that
report and all four invocation counts must remain one.

The runtime snapshot must contain no services and only the root fiber. The group
has no independent executor ledger; its completed report is the terminal proof.
This fixture does not establish a general timeout policy or cancellation budget.
The verifier's process timeout is solely an outer failure guard.

Run `node scripts/verify-t108.mjs` and
`node scripts/test-t108-failure-receipt.mjs`. Evidence is written under
`target/production/T108`. The failure self-test replaces stale success evidence
and verifies the exact failed phase. Discriminating assertions reject a skipped
child, duplicate invocation, omitted/extra/reordered failure, early terminal
completion, changed diagnostic, or residual runtime registration. Adjacent
EffectGroup, registry removal, lifecycle barrier, and effects tests run together.

The verifier now requires three executable source mutations in exclusively owned
copies under `target/t108-mutation-*`. The dedicated generated `t108_mutation`
target omits the later error child after the panic in reverse-start order,
drops one retained failure, or publishes terminal completion while cleanup runs
in a spawned task. Controls must exit 101 at `T108 attempt-all`,
`T108 retained failures`, and `T108 terminal barrier`, respectively. The skip
control waits for three arrivals so omission reaches the attempt assertion
without relying on a timeout. Ordinary tests have no mutation switches.
Each subprocess has a dedicated process group; cleanup kills that group before
removing only its owner's directory. Uncatchable interruption may leave an
owned directory behind; another run never deletes it. The 180-second timeout
is an outer failure guard and cannot count as a successful negative control.
Run `node scripts/validate-t108-receipt.mjs` to independently validate receipt
facts and the intended assertion evidence for every control.
