//! Unified RAII rollback guard (`LoadRollbackGuard`) for Loader handoff and managed lifecycles.
//!
//! Abandoned or failed pre-delivery successes roll back every spawned [`FiberHandle`] in reverse
//! order through core's framework-owned completion seam, and then deduplicate and retire any
//! acquired [`RuntimeDomainShutdown`] handles in reverse order so neither fibers nor runtime
//! domains can leak on panic, cancellation, or partial startup failure.

use std::collections::HashSet;

use cordis_core::logger::Logger;
use cordis_core::{FiberHandle, RuntimeDomainShutdown};

use crate::outcome::{EntryOutcome, LoadOutcome};

/// Unified RAII guard that rolls back spawned fibers and retires deduplicated runtime domains
/// unless explicitly committed via [`Self::finish`] or disarmed.
pub(crate) struct LoadRollbackGuard {
    entries: Option<Vec<EntryOutcome>>,
    extra_fibers: Vec<FiberHandle>,
    runtime_domains: Vec<RuntimeDomainShutdown>,
    logger: Logger,
    armed: bool,
}

/// Backwards-compatible internal alias for `LoadPlan::load`.
pub(crate) type ResultHandoff = LoadRollbackGuard;

impl LoadRollbackGuard {
    #[cfg(feature = "internal-api")]
    pub(crate) fn new(logger: Logger) -> Self {
        Self {
            entries: None,
            extra_fibers: Vec::new(),
            runtime_domains: Vec::new(),
            logger,
            armed: true,
        }
    }

    pub(crate) fn with_capacity(capacity: usize, logger: Logger) -> Self {
        Self {
            entries: Some(Vec::with_capacity(capacity)),
            extra_fibers: Vec::new(),
            runtime_domains: Vec::new(),
            logger,
            armed: true,
        }
    }

    #[cfg(feature = "internal-api")]
    pub(crate) fn push_fiber(&mut self, fiber: FiberHandle) {
        if let Some(domain) = fiber.executor_domain() {
            self.runtime_domains.push(domain);
        }
        self.extra_fibers.push(fiber);
    }

    #[cfg(feature = "internal-api")]
    pub(crate) fn take_single_fiber(&mut self) -> Option<FiberHandle> {
        let fiber = self.extra_fibers.pop();
        if self.extra_fibers.is_empty()
            && self.entries.as_ref().is_none_or(Vec::is_empty)
        {
            self.runtime_domains.clear();
            self.armed = false;
        }
        fiber
    }

    pub(crate) fn push_runtime_domain(&mut self, domain: RuntimeDomainShutdown) {
        self.runtime_domains.push(domain);
    }

    pub(crate) fn push(&mut self, outcome: EntryOutcome) {
        self.entries
            .as_mut()
            .expect("unfinished load rollback guard owns its entries")
            .push(outcome);
    }

    pub(crate) fn len(&self) -> usize {
        self.entries
            .as_ref()
            .expect("unfinished load rollback guard owns its entries")
            .len()
    }

    pub(crate) fn finish(mut self) -> LoadOutcome {
        self.armed = false;
        let entries = self
            .entries
            .take()
            .expect("load rollback guard finishes exactly once");
        LoadOutcome::new(entries, std::mem::take(&mut self.runtime_domains))
    }

    /// Deterministically roll back all tracked fibers and retire deduplicated runtime domains
    /// inline on the caller's future. If cancelled mid-await, [`Drop`] detaches rollback for any
    /// remaining fibers and domains.
    #[cfg(feature = "internal-api")]
    pub(crate) async fn rollback_async(mut self) {
        while let Some(fiber) = self.extra_fibers.pop() {
            cordis_core::__internal::rollback_fiber(fiber, &self.logger).await;
        }
        if let Some(entries) = self.entries.as_mut() {
            while let Some(entry) = entries.pop() {
                if let EntryOutcome::Spawned { fiber_handle, .. } = entry {
                    cordis_core::__internal::rollback_fiber(fiber_handle, &self.logger).await;
                }
            }
        }
        let domains = std::mem::take(&mut self.runtime_domains);
        if !domains.is_empty() {
            retire_domains_dedup(domains).await;
        }
        self.armed = false;
    }
}

/// If final delivery never happens, roll back every spawned fiber in reverse order and then
/// retire every deduplicated `RuntimeDomainShutdown` in reverse order.
impl Drop for LoadRollbackGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let entries = self.entries.take().unwrap_or_default();
        let extra_fibers = std::mem::take(&mut self.extra_fibers);
        let domains = std::mem::take(&mut self.runtime_domains);
        if entries.is_empty() && extra_fibers.is_empty() && domains.is_empty() {
            return;
        }
        rollback_all(entries, extra_fibers, domains, self.logger.clone());
    }
}

pub(crate) async fn retire_domains_dedup(domains: Vec<RuntimeDomainShutdown>) {
    let mut seen = HashSet::with_capacity(domains.len());
    for domain in domains.into_iter().rev() {
        let id = domain.identity();
        if seen.insert(id) {
            let _ = domain.shutdown().await;
        }
    }
}

fn rollback_all(
    entries: Vec<EntryOutcome>,
    extra_fibers: Vec<FiberHandle>,
    domains: Vec<RuntimeDomainShutdown>,
    logger: Logger,
) {
    cordis_core::__internal::detach_completion(async move {
        for fiber in extra_fibers.into_iter().rev() {
            cordis_core::__internal::rollback_fiber(fiber, &logger).await;
        }
        for entry in entries.into_iter().rev() {
            let EntryOutcome::Spawned { fiber_handle, .. } = entry else {
                continue;
            };
            cordis_core::__internal::rollback_fiber(fiber_handle, &logger).await;
        }
        retire_domains_dedup(domains).await;
    });
}
