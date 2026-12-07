# T025: V8 actor lifecycle

## Fixed inputs

- Cordis-rs native gate: T016 `e173497`.
- Package/catalog gate: T021–T023, ending at `d6f3dc4` in its source worktree.
- Exact-domain research: P2 `dc53dc57b19eb61f97bd57693d61954728cecef1`.
- V8 adapter: `deno_core 0.413.0`, pinned transitively by this repository's
  `Cargo.lock`.
- Official Cordis baseline and selected fixture bytes remain those recorded by
  the P2 artifacts.

## Ownership topology

```text
Cordis-rs Runtime
  └─ ordinary Fiber generation
       └─ ForeignPlugin core Effect (sole close claimant)
            └─ V8ActorInstance endpoint
                 └─ lifecycle command/reply
                      └─ dedicated actor thread
                           ├─ JsRuntime / isolate
                           ├─ module cache and V8 values
                           └─ engine instance allocations
```

The actor owns engine objects only. It has no Registry, Loader plan, Service
availability map, Event listener ledger, Fiber state machine or Effect cleanup
stack. `ForeignPlugin` admission and the core Effect drain remain the only
lifecycle authority. Actor events are immutable diagnostics and are never read
to decide core behavior.

## Phase and terminal contract

The actor records an ordered trace for domain start, allocation, activation,
task completion/failure, close and domain teardown. Failures remain distinct:

| Failure | Core lifecycle boundary | Actor terminal |
| --- | --- | --- |
| guest `TypeError` | activate | running; later work is admitted |
| caller cancellation before delivery | instantiate allocation rollback | running |
| caller cancellation after delivery | core generation drain and close | running |
| thread-safe V8 termination | activate | interrupted; isolate retired |
| actor-fatal injection | activate | crashed; isolate retired |

The hard-interrupt path uses V8's thread-safe isolate handle only while an
activation is in flight. It never cancels termination and reuses that isolate.
The actor drops the complete `JsRuntime`, and a subsequent healthy task starts
on a fresh actor. Terminal shutdown also clears the host's thread-safe isolate
control handle and consumes the actor `JoinHandle`; both are explicit rows in
the resource snapshot rather than inferred from process exit.

## TDD slices

Each public acceptance was red before implementation:

1. Missing actor executor/config API, then unchanged selected fixture plus
   ordinary Fiber close.
2. Missing generation probes, then restart/dispose staleness.
3. Missing allocation barrier, then pre-delivery cancellation rollback.
4. Missing activation barrier, then post-delivery terminal drain.
5. Missing guest-error workload, then stable activate-phase error with actor
   reuse.
6. Missing hard-interrupt/terminal API, then isolate retirement and fresh-actor
   recovery.
7. Missing actor-crash workload, then independent crashed terminal state.
8. Missing package/Loader dependencies, then one prepared catalog binding
   entering the existing LoadPlan outcome.

The barriers are deterministic condition/notification seams. No elapsed sleep
is used as ordering or cleanup evidence.

## Verification

```bash
cargo test --locked -p cordis-js-exact-prototype --test v8_actor_lifecycle
cargo test --locked -p cordis-js-exact-prototype
cargo test --locked -p cordis-executor --features experimental-foreign
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
cargo rustdoc --locked -p cordis-js-exact-prototype -- -D warnings
cargo fmt --all --check
R5_ROOT=/path/to/r5 bash crates/cordis-js-exact-prototype/verify.sh all
```

## Boundary left to later tickets

T025 intentionally does not stabilize a production V8 package API. It does
not yet prove multiple Fiber leases sharing one Compatibility Domain, general
prepared-graph evaluation, the complete virtual `cordis` module, public plugin
component shapes, dynamic Service/Event semantics, exact Effect return algebra
or Node/Web profiles. Those remain red in the compatibility matrix and belong
to T026 onward.
