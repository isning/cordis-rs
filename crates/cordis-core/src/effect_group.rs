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
    state: Mutex<GroupState>,
    terminal: AtomicBool,
    done: tokio::sync::Notify,
}

impl GroupInner {
    async fn drain(self: Arc<Self>) -> bool {
        let work = {
            let owner = self.owner.upgrade();
            let _gate = owner
                .as_ref()
                .map(|fiber| fiber.service_mutation_gate.lock());
            let mut state = self.state.lock();
            if !state.open {
                return false;
            }
            state.open = false;
            std::mem::take(&mut state.work)
        };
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
        true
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
        if !Weak::ptr_eq(&self.inner.owner, &Arc::downgrade(owner))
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
        state.sequence += 1;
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
        let registration = self.outer.lock().take();
        if let Some(registration) = registration {
            let disposed = registration.dispose().await;
            if !matches!(disposed, Ok(true)) {
                let _ = self.inner.clone().drain().await;
            }
        }
        self.inner.wait_report().await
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
        if !group.clone().drain().await {
            return Ok(());
        }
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
