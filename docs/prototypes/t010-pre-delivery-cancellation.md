# T010 foreign pre-delivery cancellation

Baseline: T009 commit `cd2b5680e067e7146cc1bddf56774e7173d77cd4`.

## Ownership boundary

`Context::spawn` attaches the ordinary Fiber before its initial settle. If the
caller drops that creation future, the existing core `CreationGuard` completes
disposal and exact Registry unlink independently of caller polling.

Guest allocation has a second, narrower ownership boundary:

```text
PluginExecutor::instantiate future owns pending allocation
  -> Ready(Ok(ForeignInstance))
ForeignPlugin registers ForeignInstance::close as a core Effect
```

Before `Ready(Ok(_))`, core has no instance on which it could call
`ForeignInstance::close`. The executor's instantiate future therefore retains
terminal ownership of any partial allocation and must release it if that future
is dropped. The trait documentation now states this cancellation contract.
After delivery, the existing core Effect claim is the only close owner; that is
the separate T011 boundary.

## Deterministic traces

The shared FakeExecutor has a one-shot barrier on either side of allocation.
Neither test uses a sleep to establish order.

Cancellation before allocation:

```text
prepare
instantiate-wait(no generation)
caller aborts spawn
CreationGuard -> Fiber Removed
guest live=0, closed=0, cancelled=0
Runtime ordinary Fibers=0, Services=0
```

Cancellation after allocation but before delivery:

```text
prepare
instantiate(1)
instantiate-wait(1)
caller aborts spawn
instantiate future drops pending instance
cancel-before-delivery(1) exactly once
CreationGuard -> Fiber Removed
guest live=0, ForeignInstance::close calls=0, cancelled=1
Runtime ordinary Fibers=0, Services=0
```

The second scenario then starts a healthy generation 2, reaches Active and
disposes it through the ordinary core-owned close Effect. Final counters are
`live=0`, `closed=1`, `cancelled=1`, proving cancellation did not poison later
creation or grant the canceled guest publication authority.

## Verification

```bash
cargo test -p cordis-executor --features experimental-foreign \
  --test foreign_plugin \
  --test pending_convergence \
  --test failure_rollback \
  --test pre_delivery_cancellation
```

The Runtime observation used by the contract is public postcommit evidence:
the test waits for the same Fiber's `Admitted` and `Removed` records before
asserting the terminal snapshot. The Fake ledger remains observation-only; it
does not select or drive Fiber lifecycle.
