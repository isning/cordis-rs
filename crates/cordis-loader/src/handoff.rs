//! Single-purpose linear RAII rollback guards for Loader handoff and managed lifecycles.
//!
//! - [`FiberRollbackGuard`] tracks individual fibers created during managed mutations and rolls
//!   them back in reverse order unless moved out via [`Self::into_single_fiber`].
//! - [`LoadOutcomeHandoff`] tracks `LoadPlan::load` entry outcomes and delivers them once via
//!   [`Self::finish`].
//! - Both guards share [`OrderedRuntimeDomains`], an `O(D)` deduplicated ordered set of
//!   [`RuntimeDomainShutdown`] handles, logging any `Failed` or `Panicked` retirement outcomes.

use std::collections::{BTreeMap, HashMap};

#[cfg(feature = "internal-api")]
use cordis_core::FiberHandle;
use cordis_core::logger::Logger;
use cordis_core::{RuntimeDomainIdentity, RuntimeDomainRetirement, RuntimeDomainShutdown};

use crate::outcome::{EntryOutcome, LoadOutcome};

/// `O(D)` deduplicated ordered set of [`RuntimeDomainShutdown`] handles.
///
/// Re-inserting an already-tracked domain refreshes its sequence slot to the tail so reverse
/// retirement always proceeds in reverse-last-seen order without unbounded memory growth.
#[derive(Default)]
pub(crate) struct OrderedRuntimeDomains {
    next_seq: u64,
    by_seq: BTreeMap<u64, RuntimeDomainShutdown>,
    seq_by_id: HashMap<RuntimeDomainIdentity, u64>,
}

impl OrderedRuntimeDomains {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.by_seq.len()
    }

    #[cfg(feature = "internal-api")]
    pub(crate) fn is_empty(&self) -> bool {
        self.by_seq.is_empty()
    }

    pub(crate) fn push(&mut self, domain: RuntimeDomainShutdown) {
        let id = domain.identity();
        if let Some(prev_seq) = self.seq_by_id.insert(id, self.next_seq) {
            self.by_seq.remove(&prev_seq);
        }
        self.by_seq.insert(self.next_seq, domain);
        self.next_seq = self
            .next_seq
            .checked_add(1)
            .expect("runtime domain sequence counter exhausted");
    }

    #[cfg(feature = "internal-api")]
    pub(crate) fn extend(&mut self, domains: impl IntoIterator<Item = RuntimeDomainShutdown>) {
        for domain in domains {
            self.push(domain);
        }
    }

    #[cfg(feature = "internal-api")]
    pub(crate) fn clear(&mut self) {
        self.by_seq.clear();
        self.seq_by_id.clear();
    }

    pub(crate) fn into_vec(self) -> Vec<RuntimeDomainShutdown> {
        self.by_seq.into_values().collect()
    }

    pub(crate) async fn retire_all(mut self, logger: &Logger) {
        while let Some((_seq, domain)) = self.by_seq.pop_last() {
            match domain.shutdown().await {
                RuntimeDomainRetirement::Failed { diagnostic } => {
                    logger.warn(format!("runtime domain shutdown failed: {diagnostic}"));
                }
                RuntimeDomainRetirement::Panicked { diagnostic } => {
                    logger.warn(format!("runtime domain shutdown panicked: {diagnostic}"));
                }
                RuntimeDomainRetirement::Shutdown | RuntimeDomainRetirement::Retained { .. } => {}
            }
        }
    }
}

/// Single-purpose linear RAII guard for managed mutation fiber admissions.
#[cfg(feature = "internal-api")]
pub(crate) struct FiberRollbackGuard {
    fibers: Vec<FiberHandle>,
    runtime_domains: OrderedRuntimeDomains,
    logger: Logger,
    armed: bool,
}

#[cfg(feature = "internal-api")]
impl FiberRollbackGuard {
    pub(crate) fn new(logger: Logger) -> Self {
        Self {
            fibers: Vec::new(),
            runtime_domains: OrderedRuntimeDomains::new(),
            logger,
            armed: true,
        }
    }

    pub(crate) fn push_fiber(&mut self, fiber: FiberHandle) {
        if let Some(domain) = fiber.executor_domain() {
            self.runtime_domains.push(domain);
        }
        self.fibers.push(fiber);
    }

    /// Consume this guard when it holds a single admitted fiber, disarming rollback.
    pub(crate) fn into_single_fiber(mut self) -> Option<FiberHandle> {
        if self.fibers.len() == 1 {
            self.armed = false;
            self.runtime_domains.clear();
            self.fibers.pop()
        } else {
            None
        }
    }

    /// Deterministically roll back all tracked fibers and retire deduplicated runtime domains
    /// inline on the caller's future. If cancelled mid-await, [`Drop`] detaches rollback for any
    /// remaining fibers and domains.
    pub(crate) async fn rollback_async(mut self) {
        while let Some(fiber) = self.fibers.pop() {
            cordis_core::__internal::rollback_fiber(fiber, &self.logger).await;
        }
        let domains = std::mem::take(&mut self.runtime_domains);
        if !domains.is_empty() {
            domains.retire_all(&self.logger).await;
        }
        self.armed = false;
    }
}

#[cfg(feature = "internal-api")]
impl Drop for FiberRollbackGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let fibers = std::mem::take(&mut self.fibers);
        let domains = std::mem::take(&mut self.runtime_domains);
        if fibers.is_empty() && domains.is_empty() {
            return;
        }
        let logger = self.logger.clone();
        cordis_core::__internal::detach_completion(async move {
            for fiber in fibers.into_iter().rev() {
                cordis_core::__internal::rollback_fiber(fiber, &logger).await;
            }
            domains.retire_all(&logger).await;
        });
    }
}

/// Single-purpose linear RAII guard for `LoadPlan::load` outcome delivery.
pub(crate) struct LoadOutcomeHandoff {
    entries: Vec<EntryOutcome>,
    runtime_domains: OrderedRuntimeDomains,
    logger: Logger,
    armed: bool,
}

impl LoadOutcomeHandoff {
    pub(crate) fn with_capacity(capacity: usize, logger: Logger) -> Self {
        Self {
            entries: Vec::with_capacity(capacity),
            runtime_domains: OrderedRuntimeDomains::new(),
            logger,
            armed: true,
        }
    }

    pub(crate) fn push(&mut self, outcome: EntryOutcome) {
        self.entries.push(outcome);
    }

    pub(crate) fn push_runtime_domain(&mut self, domain: RuntimeDomainShutdown) {
        self.runtime_domains.push(domain);
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(crate) fn finish(mut self) -> LoadOutcome {
        self.armed = false;
        let entries = std::mem::take(&mut self.entries);
        let domains = std::mem::take(&mut self.runtime_domains).into_vec();
        LoadOutcome::new(entries, domains)
    }
}

impl Drop for LoadOutcomeHandoff {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let entries = std::mem::take(&mut self.entries);
        let domains = std::mem::take(&mut self.runtime_domains);
        if entries.is_empty() && domains.by_seq.is_empty() {
            return;
        }
        let logger = self.logger.clone();
        cordis_core::__internal::detach_completion(async move {
            for entry in entries.into_iter().rev() {
                let EntryOutcome::Spawned { fiber_handle, .. } = entry else {
                    continue;
                };
                cordis_core::__internal::rollback_fiber(fiber_handle, &logger).await;
            }
            domains.retire_all(&logger).await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::OrderedRuntimeDomains;
    use cordis_core::RuntimeDomainShutdown;

    #[test]
    fn ordered_runtime_domains_deduplicates_without_unbounded_growth() {
        let mut domains = OrderedRuntimeDomains::new();
        let d1 = RuntimeDomainShutdown::new(|| Box::pin(async { Ok(()) }));
        let d2 = RuntimeDomainShutdown::new(|| Box::pin(async { Ok(()) }));
        let d3 = RuntimeDomainShutdown::new(|| Box::pin(async { Ok(()) }));

        for _ in 0..1_000 {
            domains.push(d1.clone());
            domains.push(d2.clone());
        }
        domains.push(d3.clone());
        // Re-push d1 so last-seen order is [d2, d3, d1], reverse-last-seen is [d1, d3, d2].
        domains.push(d1.clone());

        assert_eq!(domains.len(), 3);
        let ordered = domains.into_vec();
        assert_eq!(ordered.len(), 3);
        assert_eq!(ordered[0].identity(), d2.identity());
        assert_eq!(ordered[1].identity(), d3.identity());
        assert_eq!(ordered[2].identity(), d1.identity());
    }
}
