//! Experimental generation-owned groups of cleanup obligations.
//!
//! The group is one ordinary generation effect. Its children remain private
//! core work and never form an executor-owned cleanup ledger.

use crate::Context;
use crate::effect::{
    Cleanup, CleanupResult, EffectFailureKind, EffectRegistration, EffectRegistrationError,
    execute_cleanup, normalized_async_cleanup,
};
use futures::future::join_all;
use parking_lot::Mutex;
use std::collections::BTreeMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};

/// Cleanup scheduling policy for one generation-owned group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum EffectGroupStrategy {
    /// Start and finish every child in strict reverse commit order.
    SequentialLifo,
    /// Start children in reverse commit order, then join every completion.
    ReverseStartConcurrentJoin,
}

/// One normalized child cleanup failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectGroupFailure {
    kind: EffectFailureKind,
    diagnostic: String,
}

impl EffectGroupFailure {
    /// Whether the child returned an error or panicked.
    pub fn kind(&self) -> EffectFailureKind {
        self.kind
    }

    /// Owned diagnostic text from the existing effect containment boundary.
    pub fn diagnostic(&self) -> &str {
        &self.diagnostic
    }
}

/// Terminal report from one complete group drain.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EffectGroupReport {
    failures: Vec<EffectGroupFailure>,
}

impl EffectGroupReport {
    /// Every failure in reverse-start order. One failure never skips later work.
    pub fn failures(&self) -> &[EffectGroupFailure] {
        &self.failures
    }
}

/// Why a child cleanup could not be committed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum EffectGroupRegistrationError {
    /// The owning generation or the group has begun terminal cleanup.
    #[error("effect group is closed")]
    Closed,
}

/// Exact manual-claim capability for one child of an experimental Effect group.
///
/// Dropping this value is inert: the group remains the cleanup authority. The
/// compatibility executor uses [`disarm`](Self::disarm) only after the guest
/// explicitly invokes its public disposer; automatic generation cleanup keeps
/// the child in the core-owned group.
pub struct EffectGroupRegistration {
    token: u64,
    owner: Weak<GroupInner>,
}

impl EffectGroupRegistration {
    /// Remove this child without running it. Returns `false` when the group
    /// drain already claimed the child.
    pub fn disarm(self) -> bool {
        let Some(owner) = self.owner.upgrade() else {
            return false;
        };
        let cleanup = {
            let mut state = owner.state.lock();
            state.work.remove(&self.token)
        };
        cleanup.is_some()
    }
}

struct GroupState {
    open: bool,
    sequence: u64,
    work: BTreeMap<u64, Cleanup>,
    report: Option<EffectGroupReport>,
}

struct GroupInner {
    strategy: EffectGroupStrategy,
    owner: Weak<crate::fiber::Fiber>,
    generation: crate::fiber::GenerationId,
    runtime_binding: Arc<crate::runtime::RuntimeBinding>,
    state: Mutex<GroupState>,
    terminal: AtomicBool,
    done: tokio::sync::Notify,
}

impl GroupInner {
    fn ensure_drain_started(self: &Arc<Self>) {
        let owner = self.owner.upgrade();
        let work = {
            let _gate = owner
                .as_ref()
                .map(|fiber| fiber.service_mutation_gate.lock());
            let mut state = self.state.lock();
            if !state.open {
                return;
            }
            state.open = false;
            if state.work.is_empty() {
                state.report = Some(EffectGroupReport::default());
                self.terminal.store(true, Ordering::Release);
                self.done.notify_waiters();
                return;
            }
            std::mem::take(&mut state.work)
        };

        let group = Arc::clone(self);
        let captured = crate::fiber::capture_settle_attribution();
        drop(self.runtime_binding.spawn_completion(async move {
            crate::fiber::with_settle_attribution(captured, async move {
                match owner {
                    Some(owner) => {
                        crate::fiber::with_drain_joined_attribution(
                            owner,
                            group.run_drain_work(work),
                        )
                        .await;
                    }
                    None => {
                        group.run_drain_work(work).await;
                    }
                }
            })
            .await;
        }));
    }

    async fn run_drain_work(&self, work: BTreeMap<u64, Cleanup>) {
        let work = work.into_values().rev();

        let mut failures = Vec::new();
        match self.strategy {
            EffectGroupStrategy::SequentialLifo => {
                for cleanup in work {
                    if let Some(failure) = execute_cleanup(cleanup).await.finish().await {
                        failures.push(EffectGroupFailure {
                            kind: failure.kind(),
                            diagnostic: failure.diagnostic().to_owned(),
                        });
                    }
                }
            }
            EffectGroupStrategy::ReverseStartConcurrentJoin => {
                let completed = join_all(work.map(execute_cleanup)).await;
                failures.extend(
                    join_all(completed.into_iter().map(|cleanup| cleanup.finish()))
                        .await
                        .into_iter()
                        .flatten()
                        .map(|failure| EffectGroupFailure {
                            kind: failure.kind(),
                            diagnostic: failure.diagnostic().to_owned(),
                        }),
                );
            }
        }

        self.state.lock().report = Some(EffectGroupReport { failures });
        self.terminal.store(true, Ordering::Release);
        self.done.notify_waiters();
    }

    async fn wait_report(&self) -> EffectGroupReport {
        loop {
            let notified = self.done.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.terminal.load(Ordering::Acquire) {
                return self.state.lock().report.clone().unwrap_or_default();
            }
            notified.await;
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("effect group cleanup failed: {0}")]
struct GroupDrainError(String);

/// One generation-owned group of cleanup obligations.
#[derive(Clone)]
pub struct EffectGroup {
    inner: Arc<GroupInner>,
    outer: Arc<Mutex<Option<EffectRegistration>>>,
}

impl EffectGroup {
    /// Commit one asynchronous child cleanup into this group.
    pub fn effect<F, Fut, R>(&self, cleanup: F) -> Result<(), EffectGroupRegistrationError>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = R> + Send,
        R: CleanupResult,
    {
        let _registration = self.register_effect(cleanup)?;
        Ok(())
    }

    /// Commit one asynchronous child and return its exact manual-claim token.
    ///
    /// The group remains the only ordering and automatic-cleanup authority;
    /// the token can only disarm this exact child before the group claims it.
    pub fn register_effect<F, Fut, R>(
        &self,
        cleanup: F,
    ) -> Result<EffectGroupRegistration, EffectGroupRegistrationError>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = R> + Send,
        R: CleanupResult,
    {
        let cleanup = normalized_async_cleanup(cleanup);
        let Some(owner) = self.inner.owner.upgrade() else {
            drop(cleanup);
            return Err(EffectGroupRegistrationError::Closed);
        };
        let result = {
            let _gate = owner.service_mutation_gate.lock();
            if !owner.admits_generation_while_gated(&self.inner.generation) {
                Err((EffectGroupRegistrationError::Closed, cleanup))
            } else {
                self.push_cleanup(cleanup)
            }
        };
        match result {
            Ok(reg) => Ok(reg),
            Err((err, rejected_cleanup)) => {
                // Drop rejected user cleanup strictly outside all framework locks (`AP-67`).
                drop(rejected_cleanup);
                Err(err)
            }
        }
    }

    pub(crate) fn register_child_while_gated(
        &self,
        owner: &Arc<crate::fiber::Fiber>,
        generation: &crate::fiber::GenerationId,
        child: &crate::FiberHandle,
    ) -> Result<(), EffectGroupRegistrationError> {
        if !std::ptr::eq(self.inner.owner.as_ptr(), Arc::as_ptr(owner))
            || &self.inner.generation != generation
        {
            return Err(EffectGroupRegistrationError::Closed);
        }
        self.push_cleanup(normalized_async_cleanup(
            crate::__internal::foreign_child_cleanup(child),
        ))
        .map(|_| ())
        .map_err(|(err, _rejected)| err)
    }

    fn push_cleanup(
        &self,
        cleanup: Cleanup,
    ) -> Result<EffectGroupRegistration, (EffectGroupRegistrationError, Cleanup)> {
        let mut state = self.inner.state.lock();
        if !state.open {
            drop(state);
            return Err((EffectGroupRegistrationError::Closed, cleanup));
        }
        state.sequence = state
            .sequence
            .checked_add(1)
            .expect("EffectGroup sequence counter overflow");
        let token = state.sequence;
        state.work.insert(token, cleanup);
        Ok(EffectGroupRegistration {
            token,
            owner: Arc::downgrade(&self.inner),
        })
    }

    /// Close the group now, or join terminal cleanup already claimed by the
    /// owning generation. Every caller observes the same immutable report.
    pub async fn close(&self) -> EffectGroupReport {
        self.inner.ensure_drain_started();
        let report = self.inner.wait_report().await;
        let registration = self.outer.lock().take();
        if let Some(registration) = registration {
            let _ = registration.disarm();
        }
        report
    }
}

impl Context {
    /// Create one experimental cleanup group owned by this Fiber generation.
    pub fn experimental_effect_group(
        &self,
        strategy: EffectGroupStrategy,
    ) -> Result<EffectGroup, EffectRegistrationError> {
        let generation = self
            .fiber()
            .capture_generation()
            .map_err(|_| EffectRegistrationError::InactiveContext)?;
        self.effect_group_in_generation(strategy, generation)
    }

    fn effect_group_in_generation(
        &self,
        strategy: EffectGroupStrategy,
        generation: crate::fiber::GenerationId,
    ) -> Result<EffectGroup, EffectRegistrationError> {
        let inner = Arc::new(GroupInner {
            strategy,
            owner: Arc::downgrade(self.fiber()),
            generation,
            runtime_binding: Arc::clone(&self.root.runtime),
            state: Mutex::new(GroupState {
                open: true,
                sequence: 0,
                work: BTreeMap::new(),
                report: None,
            }),
            terminal: AtomicBool::new(false),
            done: tokio::sync::Notify::new(),
        });
        let outer = register_outer(self, inner.clone())?;
        Ok(EffectGroup {
            inner,
            outer: Arc::new(Mutex::new(Some(outer))),
        })
    }
}

impl crate::context::ForeignContextCapability {
    /// Register a cleanup group through this exact foreign generation.
    #[doc(hidden)]
    pub fn effect_group(
        &self,
        strategy: EffectGroupStrategy,
    ) -> Result<EffectGroup, EffectRegistrationError> {
        let (context, generation) = self
            .semantic_context()
            .map_err(|_| EffectRegistrationError::InactiveContext)?;
        context.effect_group_in_generation(strategy, generation)
    }
}

fn register_outer(
    context: &Context,
    group: Arc<GroupInner>,
) -> Result<EffectRegistration, EffectRegistrationError> {
    let generation = group.generation.clone();
    let cleanup = normalized_async_cleanup(move || async move {
        group.ensure_drain_started();
        let report = group.wait_report().await;
        if report.failures().is_empty() {
            Ok(())
        } else {
            Err(GroupDrainError(
                report
                    .failures()
                    .iter()
                    .map(EffectGroupFailure::diagnostic)
                    .collect::<Vec<_>>()
                    .join("; "),
            ))
        }
    });
    context.register_cleanup_generation(&generation, cleanup)
}

#[cfg(test)]
mod tests {
    use super::{EffectGroupRegistrationError, EffectGroupStrategy};
    use crate::test_harness as harness;
    use crate::{Context, FiberState, Plugin, PreparedPlugin};
    use harness::cordis_test;
    use std::convert::Infallible;
    use std::sync::Arc;

    struct DummyChild;

    impl Plugin for DummyChild {
        type Config = ();
        type Input = ();
        type PrepareError = Infallible;
        type ApplyError = Infallible;

        fn prepare(&self, (): ()) -> Result<(), Infallible> {
            Ok(())
        }

        async fn apply(&self, _ctx: Context, _: &()) -> Result<(), Infallible> {
            Ok(())
        }
    }

    struct RegisterChildCase {
        name: &'static str,
        mismatch_owner: bool,
        close_group_first: bool,
        expect_admitted: bool,
        expected_child_state_after_close: FiberState,
    }

    cordis_test! {
        async fn register_child_while_gated_enforces_exact_owner_and_open_group_table() {
            const CASES: &[RegisterChildCase] = &[
                RegisterChildCase {
                    name: "matching_owner_and_generation_disposes_child_on_group_close",
                    mismatch_owner: false,
                    close_group_first: false,
                    expect_admitted: true,
                    expected_child_state_after_close: FiberState::Disposed,
                },
                RegisterChildCase {
                    name: "mismatched_owner_pointer_refuses_closed_without_admitting_child",
                    mismatch_owner: true,
                    close_group_first: false,
                    expect_admitted: false,
                    expected_child_state_after_close: FiberState::Active,
                },
                RegisterChildCase {
                    name: "closed_group_refuses_matching_owner_without_admitting_child",
                    mismatch_owner: false,
                    close_group_first: true,
                    expect_admitted: false,
                    expected_child_state_after_close: FiberState::Active,
                },
            ];

            let mut failures = Vec::new();
            for case in CASES {
                let root = Context::new();
                let other_root = Context::new();
                let group = root
                    .experimental_effect_group(EffectGroupStrategy::SequentialLifo)
                    .unwrap();
                let child = root
                    .spawn(PreparedPlugin::from_input(DummyChild, ()))
                    .await
                    .unwrap();

                if case.close_group_first {
                    assert!(group.close().await.failures().is_empty());
                }

                let candidate_owner = if case.mismatch_owner {
                    Arc::clone(other_root.fiber())
                } else {
                    Arc::clone(root.fiber())
                };
                let generation = root.fiber().capture_generation().unwrap();

                let res = {
                    let _gate = candidate_owner.service_mutation_gate.lock();
                    group.register_child_while_gated(&candidate_owner, &generation, &child)
                };

                if res.is_ok() != case.expect_admitted {
                    failures.push(format!(
                        "[{}] expected admitted={}, got {res:?}",
                        case.name, case.expect_admitted
                    ));
                }
                if !case.expect_admitted && res != Err(EffectGroupRegistrationError::Closed) {
                    failures.push(format!(
                        "[{}] expected Closed error, got {res:?}",
                        case.name
                    ));
                }

                assert!(group.close().await.failures().is_empty());
                if child.state() != case.expected_child_state_after_close {
                    failures.push(format!(
                        "[{}] expected child state {:?}, got {:?}",
                        case.name,
                        case.expected_child_state_after_close,
                        child.state()
                    ));
                }
                if child.state() == FiberState::Active {
                    child.dispose().await.unwrap();
                }
            }

            assert!(
                failures.is_empty(),
                "RegisterChildCase failures ({}):\n{}",
                failures.len(),
                failures.join("\n")
            );
        }
    }
}
