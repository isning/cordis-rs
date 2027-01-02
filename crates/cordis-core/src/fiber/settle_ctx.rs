//! Exact-allocation attribution for lifecycle-recursion refusal.
//!
//! `bracket` records every Fiber whose apply/settle or teardown body is running
//! on this task (`AttributionKind::Settling`). `run_task` and detached
//! `EffectGroup` drains record the Fiber generation whose drain joins completion
//! (`AttributionKind::DrainJoined`). Correctness compares the concrete
//! allocation pointer itself; `FiberId` is used only in the typed public
//! diagnostic.

use std::cell::RefCell;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};

use super::{Fiber, FiberRuntimeFlags, LifecycleOperation, LifecycleRecursion};

tokio::task_local! {
    static SETTLE_CTX: RefCell<SettleCtx>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AttributionKind {
    Settling,
    DrainJoined,
}

/// One exact-allocation attribution frame shared across task boundaries.
/// The source scope deactivates the frame when it exits, so a transferred
/// snapshot cannot keep a stale recursion refusal alive after the dependency
/// that made the wait unsafe has ended.
#[derive(Clone)]
struct AttributionFrame {
    fiber: Weak<Fiber>,
    active: Arc<AtomicBool>,
    kind: AttributionKind,
}

impl AttributionFrame {
    fn new(fiber: &Arc<Fiber>, kind: AttributionKind) -> Self {
        Self {
            fiber: Arc::downgrade(fiber),
            active: Arc::new(AtomicBool::new(true)),
            kind,
        }
    }

    fn is_active_for(&self, target: &Fiber) -> bool {
        self.active.load(Ordering::SeqCst)
            && std::ptr::eq(self.fiber.as_ptr(), target as *const Fiber)
    }

    fn deactivate(&self) {
        self.active.store(false, Ordering::SeqCst);
    }
}

/// Exact allocation facts carried by one task on a single unified stack.
/// The source scope guard pins each named Fiber while its frame is live;
/// transferred snapshots keep only weak identity so they do not extend
/// allocation lifetime after that scope ends.
#[derive(Clone, Default)]
pub(crate) struct SettleCtx {
    frames: Vec<AttributionFrame>,
}

fn drain_joined_wait_is_doomed(fiber: &Fiber, operation: LifecycleOperation) -> bool {
    match operation {
        LifecycleOperation::Ready | LifecycleOperation::WaitState => {
            fiber.runtime_flags.contains(FiberRuntimeFlags::DRAINING)
        }
        LifecycleOperation::Restart
        | LifecycleOperation::Update
        | LifecycleOperation::EraSwap
        | LifecycleOperation::Dispose
        | LifecycleOperation::RemovePlugins => true,
    }
}

fn is_doomed(fiber: &Fiber, operation: LifecycleOperation) -> bool {
    SETTLE_CTX
        .try_with(|cell| {
            cell.borrow().frames.iter().any(|candidate| {
                candidate.is_active_for(fiber)
                    && match candidate.kind {
                        AttributionKind::Settling => true,
                        AttributionKind::DrainJoined => {
                            drain_joined_wait_is_doomed(fiber, operation)
                        }
                    }
            })
        })
        .unwrap_or(false)
}

pub(crate) fn refuse_recursion(
    fiber: &Fiber,
    operation: LifecycleOperation,
) -> std::result::Result<(), LifecycleRecursion> {
    if is_doomed(fiber, operation) {
        Err(LifecycleRecursion::new(operation, fiber.id().clone()))
    } else {
        Ok(())
    }
}

/// Capture the caller's exact allocation attribution before work changes task.
/// Framework continuations and `Context::spawn_attributed` transfer this
/// snapshot across task boundaries.
pub(crate) fn capture_attribution() -> SettleCtx {
    SETTLE_CTX
        .try_with(|cell| cell.borrow().clone())
        .unwrap_or_default()
}

/// Scope work to previously captured attribution. Tokio task-locals are
/// otherwise intentionally not inherited by spawned tasks.
pub(crate) async fn with_attribution<R>(
    attribution: SettleCtx,
    work: impl Future<Output = R>,
) -> R {
    SETTLE_CTX.scope(RefCell::new(attribution), work).await
}

/// Cancellation/unwind guard for one live attribution frame. Deactivates the
/// shared liveness bit for transferred copies and pops the exact frame from
/// the current task-local stack.
struct SettleFrameGuard {
    frame: AttributionFrame,
    _allocation_pin: Arc<Fiber>,
}

impl Drop for SettleFrameGuard {
    fn drop(&mut self) {
        self.frame.deactivate();
        let _ = SETTLE_CTX.try_with(|cell| {
            let mut ctx = cell.borrow_mut();
            if let Some(idx) = ctx
                .frames
                .iter()
                .rposition(|entry| Arc::ptr_eq(&entry.active, &self.frame.active))
            {
                ctx.frames.remove(idx);
            }
        });
    }
}

async fn with_pushed_frame<R>(
    fiber: Arc<Fiber>,
    kind: AttributionKind,
    work: impl Future<Output = R>,
) -> R {
    let frame = AttributionFrame::new(&fiber, kind);
    if SETTLE_CTX
        .try_with(|cell| cell.borrow_mut().frames.push(frame.clone()))
        .is_ok()
    {
        let _guard = SettleFrameGuard {
            frame,
            _allocation_pin: fiber,
        };
        work.await
    } else {
        let guard_frame = frame.clone();
        SETTLE_CTX
            .scope(
                RefCell::new(SettleCtx {
                    frames: vec![frame],
                }),
                async move {
                    let _guard = SettleFrameGuard {
                        frame: guard_frame,
                        _allocation_pin: fiber,
                    };
                    work.await
                },
            )
            .await
    }
}

/// Attribute one apply/settle or teardown body to `fiber` for exactly `pass`.
/// Nested bodies form a stack so an inner Fiber cannot hide an outer allocation.
pub(crate) async fn bracket<R>(fiber: Arc<Fiber>, pass: impl Future<Output = R>) -> R {
    with_pushed_frame(fiber, AttributionKind::Settling, pass).await
}

/// Attribute one detached `EffectGroup` completion drain to its owning `fiber`
/// while preserving any caller-captured settle attribution frames underneath.
#[cfg(feature = "experimental-foreign")]
pub(crate) async fn drain_joined<R>(fiber: Arc<Fiber>, work: impl Future<Output = R>) -> R {
    with_pushed_frame(fiber, AttributionKind::DrainJoined, work).await
}

/// Scope one generation-owned `Context::run` body to its exact owning Fiber.
/// Mutators on that owner always self-wait; `ready`/`wait_state` do so only while
/// an active drain is joining the task.
pub(crate) async fn run_task<F>(fiber: Arc<Fiber>, task: F)
where
    F: Future,
{
    let frame = AttributionFrame::new(&fiber, AttributionKind::DrainJoined);
    let guard_frame = frame.clone();
    let _ = SETTLE_CTX
        .scope(
            RefCell::new(SettleCtx {
                frames: vec![frame],
            }),
            async move {
                let _guard = SettleFrameGuard {
                    frame: guard_frame,
                    _allocation_pin: fiber,
                };
                task.await
            },
        )
        .await;
}

#[cfg(test)]
mod tests {
    use super::{AttributionKind, SettleCtx};
    use crate::fiber::{Fiber, FiberRuntimeFlags, LifecycleOperation};
    use crate::test_harness as harness;
    use futures::FutureExt;
    use harness::cordis_test;
    use std::cell::RefCell;
    use std::future::pending;
    use std::panic::AssertUnwindSafe;
    use std::sync::Arc;

    const OPS: [LifecycleOperation; 7] = [
        LifecycleOperation::Ready,
        LifecycleOperation::WaitState,
        LifecycleOperation::Restart,
        LifecycleOperation::Update,
        LifecycleOperation::EraSwap,
        LifecycleOperation::Dispose,
        LifecycleOperation::RemovePlugins,
    ];
    const MUTATORS: [LifecycleOperation; 5] = [
        LifecycleOperation::Restart,
        LifecycleOperation::Update,
        LifecycleOperation::EraSwap,
        LifecycleOperation::Dispose,
        LifecycleOperation::RemovePlugins,
    ];

    fn fiber() -> Arc<Fiber> {
        Fiber::new("test")
    }

    fn refused(fiber: &Fiber, operation: LifecycleOperation) {
        let error = super::refuse_recursion(fiber, operation).unwrap_err();
        assert_eq!(error.operation(), operation);
        assert_eq!(error.fiber_id(), fiber.id());
    }

    fn active_frame_count() -> usize {
        super::SETTLE_CTX
            .try_with(|cell: &RefCell<SettleCtx>| cell.borrow().frames.len())
            .unwrap_or(0)
    }

    struct NestedStackCase {
        name: &'static str,
        outer_kind: AttributionKind,
        inner_kind: AttributionKind,
        same_allocation: bool,
        unwind_inner: bool,
    }

    cordis_test! {
        async fn nested_same_and_cross_allocation_frame_stack_push_pop_unwind_table() {
            const CASES: &[NestedStackCase] = &[
                NestedStackCase {
                    name: "same_alloc_settling_over_drain_joined_normal_pop",
                    outer_kind: AttributionKind::DrainJoined,
                    inner_kind: AttributionKind::Settling,
                    same_allocation: true,
                    unwind_inner: false,
                },
                NestedStackCase {
                    name: "same_alloc_settling_over_drain_joined_unwind_pop",
                    outer_kind: AttributionKind::DrainJoined,
                    inner_kind: AttributionKind::Settling,
                    same_allocation: true,
                    unwind_inner: true,
                },
                NestedStackCase {
                    name: "same_alloc_drain_joined_over_settling_unwind_pop",
                    outer_kind: AttributionKind::Settling,
                    inner_kind: AttributionKind::DrainJoined,
                    same_allocation: true,
                    unwind_inner: true,
                },
                NestedStackCase {
                    name: "cross_alloc_settling_over_settling_unwind_pop",
                    outer_kind: AttributionKind::Settling,
                    inner_kind: AttributionKind::Settling,
                    same_allocation: false,
                    unwind_inner: true,
                },
            ];

            let mut failures = Vec::new();
            for case in CASES {
                let outer = fiber();
                let inner = if case.same_allocation {
                    Arc::clone(&outer)
                } else {
                    fiber()
                };

                if active_frame_count() != 0 {
                    failures.push(format!("[{}] expected 0 frames before outer scope", case.name));
                }

                super::with_pushed_frame(Arc::clone(&outer), case.outer_kind, async {
                    if active_frame_count() != 1 {
                        failures.push(format!("[{}] expected 1 frame in outer scope", case.name));
                    }

                    let inner_fut = super::with_pushed_frame(
                        Arc::clone(&inner),
                        case.inner_kind,
                        async {
                            assert_eq!(active_frame_count(), 2);
                            // While both frames are active on the unified stack, Settling on
                            // `outer` or `inner` must refuse Ready even if DrainJoined isn't draining.
                            if case.outer_kind == AttributionKind::Settling
                                || (case.same_allocation
                                    && case.inner_kind == AttributionKind::Settling)
                            {
                                refused(&outer, LifecycleOperation::Ready);
                            }
                            if case.unwind_inner {
                                panic!("deliberate inner frame unwind");
                            }
                        },
                    );
                    let res = AssertUnwindSafe(inner_fut).catch_unwind().await;
                    if res.is_err() != case.unwind_inner {
                        failures.push(format!("[{}] unexpected unwind result", case.name));
                    }

                    // Inner guard must have popped ONLY its own frame, leaving outer intact!
                    if active_frame_count() != 1 {
                        failures.push(format!(
                            "[{}] expected 1 outer frame after inner exit, got {}",
                            case.name,
                            active_frame_count()
                        ));
                    }
                    for op in MUTATORS {
                        refused(&outer, op);
                    }
                    if case.outer_kind == AttributionKind::DrainJoined {
                        // Non-draining DrainJoined outer must admit Ready once inner Settling popped!
                        if super::refuse_recursion(&outer, LifecycleOperation::Ready).is_err() {
                            failures.push(format!(
                                "[{}] outer DrainJoined wrongly retained popped Settling refusal",
                                case.name
                            ));
                        }
                    } else {
                        refused(&outer, LifecycleOperation::Ready);
                    }
                })
                .await;

                if active_frame_count() != 0 {
                    failures.push(format!(
                        "[{}] expected 0 frames after outer exit, got {}",
                        case.name,
                        active_frame_count()
                    ));
                }
            }

            assert!(
                failures.is_empty(),
                "NestedStackCase failures ({}):\n{}",
                failures.len(),
                failures.join("\n")
            );
        }

        async fn typed_refusal_table_is_exact_to_operation_and_allocation() {
            let a = fiber();
            let b = fiber();
            let c = fiber();
            for operation in OPS {
                super::refuse_recursion(&a, operation).unwrap();
            }

            super::bracket(a.clone(), async {
                for operation in OPS {
                    refused(&a, operation);
                    super::refuse_recursion(&b, operation).unwrap();
                }
            })
            .await;

            super::bracket(
                a.clone(),
                super::bracket(b.clone(), async {
                    for operation in OPS {
                        refused(&a, operation);
                        refused(&b, operation);
                        super::refuse_recursion(&c, operation).unwrap();
                    }
                }),
            )
            .await;

            super::run_task(a.clone(), async move {
                for operation in MUTATORS {
                    refused(&a, operation);
                    super::refuse_recursion(&b, operation).unwrap();
                }
                for operation in [LifecycleOperation::Ready, LifecycleOperation::WaitState] {
                    super::refuse_recursion(&a, operation).unwrap();
                }
                a.runtime_flags.set(FiberRuntimeFlags::DRAINING);
                for operation in [LifecycleOperation::Ready, LifecycleOperation::WaitState] {
                    refused(&a, operation);
                }
                a.runtime_flags.clear(FiberRuntimeFlags::DRAINING);
            })
            .await;
        }

        async fn attribution_survives_lifecycle_death_by_allocation_identity() {
            let a = fiber();
            let id = a.id().clone();
            a.terminal.mark_graph_terminal();
            super::bracket(a.clone(), async {
                for operation in OPS {
                    let error = super::refuse_recursion(&a, operation).unwrap_err();
                    assert_eq!(error.operation(), operation);
                    assert_eq!(error.fiber_id(), &id);
                }
            })
            .await;
        }

        async fn captured_attribution_transfers_exactly_without_leaking() {
            let a = fiber();
            let b = fiber();
            let probe = a.clone();
            super::bracket(a.clone(), async {
                let captured = super::capture_attribution();
                tokio::spawn(super::with_attribution(captured, async move {
                    refused(&probe, LifecycleOperation::EraSwap);
                    super::refuse_recursion(&b, LifecycleOperation::EraSwap).unwrap();
                }))
                .await
                .unwrap();
            })
            .await;
            super::refuse_recursion(&a, LifecycleOperation::EraSwap).unwrap();
        }

        async fn transferred_attribution_expires_with_its_source_scope() {
            let a = fiber();
            let probe = a.clone();
            let (release_tx, release_rx) = tokio::sync::oneshot::channel();
            let (child_tx, child_rx) = tokio::sync::oneshot::channel();
            super::bracket(a.clone(), async {
                let captured = super::capture_attribution();
                let child = tokio::spawn(super::with_attribution(captured, async move {
                    release_rx.await.unwrap();
                    super::refuse_recursion(&probe, LifecycleOperation::Ready).unwrap();
                }));
                child_tx.send(child).unwrap();
            })
            .await;

            let child = child_rx.await.unwrap();
            release_tx.send(()).unwrap();
            child.await.unwrap();
            super::refuse_recursion(&a, LifecycleOperation::Ready).unwrap();
        }

        async fn cancelled_nested_bracket_pops_only_its_allocation() {
            let a = fiber();
            let b = fiber();
            super::bracket(a.clone(), async {
                {
                    let nested = super::bracket(b.clone(), pending::<()>());
                    tokio::pin!(nested);
                    tokio::select! {
                        biased;
                        _ = &mut nested => unreachable!(),
                        _ = tokio::task::yield_now() => {}
                    }
                }
                refused(&a, LifecycleOperation::Ready);
                super::refuse_recursion(&b, LifecycleOperation::Ready).unwrap();
            })
            .await;
        }

        async fn scopes_start_clean_and_raw_tokio_spawn_does_not_inherit_attribution() {
            let a = fiber();
            super::bracket(a.clone(), async {
                super::SETTLE_CTX.with(|cell: &RefCell<SettleCtx>| {
                    let cell = cell.borrow();
                    assert_eq!(cell.frames.len(), 1);
                    assert_eq!(cell.frames[0].kind, AttributionKind::Settling);
                });
                refused(&a, LifecycleOperation::Ready);
                let unrelated = a.clone();
                tokio::spawn(async move {
                    super::refuse_recursion(&unrelated, LifecycleOperation::Ready).unwrap();
                })
                .await
                .unwrap();
            })
            .await;
            super::refuse_recursion(&a, LifecycleOperation::Ready).unwrap();

            let b = fiber();
            let probe = b.clone();
            super::run_task(b, async move {
                super::SETTLE_CTX.with(|cell: &RefCell<SettleCtx>| {
                    let cell = cell.borrow();
                    assert_eq!(cell.frames.len(), 1);
                    assert_eq!(cell.frames[0].kind, AttributionKind::DrainJoined);
                    assert!(std::ptr::eq(
                        cell.frames[0].fiber.as_ptr(),
                        Arc::as_ptr(&probe)
                    ));
                });
            })
            .await;
        }
    }
}
