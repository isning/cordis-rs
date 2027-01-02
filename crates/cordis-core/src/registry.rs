//! Private Registry residency and exact allocation claims.

use crate::fiber::{Fiber, FiberId, LifecycleRecursion};
use parking_lot::Mutex;
use std::any::TypeId;
#[cfg(feature = "internal-api")]
use std::collections::HashSet;
use std::collections::{BTreeMap, HashMap};
#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Weak};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum PluginKey {
    Typed(TypeId),
    #[cfg(feature = "internal-api")]
    Foreign(TypeId, crate::plugin::ForeignRegistryIdentity),
    #[cfg(test)]
    Anonymous(u64),
}

#[derive(Default)]
struct PluginGroupMembers {
    ordered: BTreeMap<u64, Arc<Fiber>>,
    by_id: HashMap<FiberId, u64>,
    next_seq: u64,
}

impl PluginGroupMembers {
    fn insert(&mut self, fiber: Arc<Fiber>) {
        let seq = self.next_seq;
        self.next_seq = self
            .next_seq
            .checked_add(1)
            .expect("PluginGroup sequence overflow");
        let previous = self.by_id.insert(fiber.id().clone(), seq);
        debug_assert!(
            previous.is_none(),
            "a Fiber may attach once per PluginGroup"
        );
        self.ordered.insert(seq, fiber);
    }

    fn remove(&mut self, id: &FiberId) -> Option<Arc<Fiber>> {
        let seq = self.by_id.remove(id)?;
        self.ordered.remove(&seq)
    }

    fn len(&self) -> usize {
        self.ordered.len()
    }

    fn is_empty(&self) -> bool {
        self.ordered.is_empty()
    }

    fn snapshot(&self) -> Vec<Arc<Fiber>> {
        self.ordered.values().cloned().collect()
    }
}

pub(crate) struct PluginGroup {
    id: PluginKey,
    fibers: Mutex<PluginGroupMembers>,
}

impl PluginGroup {
    fn new(id: PluginKey) -> Arc<Self> {
        Arc::new(Self {
            id,
            fibers: Mutex::new(PluginGroupMembers::default()),
        })
    }
    fn fiber_count(&self) -> usize {
        self.fibers.lock().len()
    }
    fn take_fiber(&self, fiber: &Arc<Fiber>) -> (Option<Arc<Fiber>>, bool) {
        let mut fibers = self.fibers.lock();
        let removed = fibers.remove(fiber.id());
        (removed, fibers.is_empty())
    }
}

#[cfg(feature = "internal-api")]
#[derive(Default)]
pub(crate) struct ForeignAliasTable {
    forward:
        HashMap<crate::plugin::ForeignRegistryIdentity, crate::plugin::ForeignRegistryIdentity>,
    reverse: HashMap<
        crate::plugin::ForeignRegistryIdentity,
        HashSet<crate::plugin::ForeignRegistryIdentity>,
    >,
}

#[cfg(feature = "internal-api")]
impl ForeignAliasTable {
    pub(crate) fn resolve(
        &self,
        identity: crate::plugin::ForeignRegistryIdentity,
    ) -> crate::plugin::ForeignRegistryIdentity {
        self.forward.get(&identity).copied().unwrap_or(identity)
    }

    pub(crate) fn is_referenced(&self, identity: crate::plugin::ForeignRegistryIdentity) -> bool {
        self.forward.contains_key(&identity) || self.reverse.contains_key(&identity)
    }

    pub(crate) fn replace(
        &mut self,
        source: crate::plugin::ForeignRegistryIdentity,
        target: crate::plugin::ForeignRegistryIdentity,
    ) -> crate::plugin::ForeignRegistryIdentity {
        if let Some(old_target) = self.forward.remove(&target)
            && let Some(sources) = self.reverse.get_mut(&old_target)
        {
            sources.remove(&target);
            if sources.is_empty() {
                self.reverse.remove(&old_target);
            }
        }
        let resolved = self.forward.get(&source).copied().unwrap_or(source);
        if resolved != target {
            if let Some(repointed) = self.reverse.remove(&resolved) {
                let target_sources = self.reverse.entry(target).or_default();
                for alias in repointed {
                    self.forward.insert(alias, target);
                    target_sources.insert(alias);
                }
            }
            self.forward.insert(resolved, target);
            self.reverse.entry(target).or_default().insert(resolved);
        }
        resolved
    }
}

struct RegistryState {
    allocations: Mutex<HashMap<PluginKey, Arc<PluginGroup>>>,
    #[cfg(feature = "internal-api")]
    foreign_aliases: Mutex<ForeignAliasTable>,
    /// Flat strong residency authority. Current-allocation detach does not
    /// remove a Fiber; only its exact terminal residency release does.
    residents: Mutex<HashMap<FiberId, Arc<Fiber>>>,
    #[cfg(test)]
    admissions: AtomicUsize,
}

pub(crate) struct Registry {
    state: Arc<RegistryState>,
}

impl Registry {
    pub(crate) fn new() -> Self {
        Self {
            state: Arc::new(RegistryState {
                allocations: Mutex::new(HashMap::new()),
                #[cfg(feature = "internal-api")]
                foreign_aliases: Mutex::new(ForeignAliasTable::default()),
                residents: Mutex::new(HashMap::new()),
                #[cfg(test)]
                admissions: AtomicUsize::new(0),
            }),
        }
    }
    pub(crate) fn snapshot_fibers(&self) -> Vec<Arc<Fiber>> {
        // Serialize flat observation with membership publication.
        let _guard = self.state.allocations.lock();
        self.state.residents.lock().values().cloned().collect()
    }
    #[cfg(feature = "internal-api")]
    pub(crate) fn snapshot_group(&self, key: PluginKey) -> Vec<Arc<Fiber>> {
        let allocations = self.state.allocations.lock();
        allocations
            .get(&key)
            .map_or_else(Vec::new, |allocation| allocation.fibers.lock().snapshot())
    }
    #[cfg(feature = "internal-api")]
    pub(crate) fn resolve_foreign_identity(
        &self,
        identity: crate::plugin::ForeignRegistryIdentity,
    ) -> crate::plugin::ForeignRegistryIdentity {
        self.state.foreign_aliases.lock().resolve(identity)
    }

    #[cfg(feature = "internal-api")]
    pub(crate) fn replace_foreign_identity(
        &self,
        source: crate::plugin::ForeignRegistryIdentity,
        target: crate::plugin::ForeignRegistryIdentity,
    ) -> crate::plugin::ForeignRegistryIdentity {
        self.state.foreign_aliases.lock().replace(source, target)
    }
    #[cfg(feature = "internal-api")]
    pub(crate) fn foreign_identity_referenced(
        &self,
        identity: crate::plugin::ForeignRegistryIdentity,
    ) -> bool {
        self.state.foreign_aliases.lock().is_referenced(identity)
    }
    #[cfg(test)]
    pub(crate) fn admission_count(&self) -> usize {
        self.state.admissions.load(Ordering::SeqCst)
    }
    #[cfg(test)]
    fn resident_fiber_count(&self) -> usize {
        let _guard = self.state.allocations.lock();
        self.state.residents.lock().len()
    }
    /// Atomically attach one Fiber and install its exact residency claim.
    ///
    /// Claim installation happens while the Registry mapping is locked and
    /// before membership becomes visible to detach. A remover therefore cannot
    /// freeze this Fiber until its ordinary terminal barrier can release the
    /// exact allocation occurrence. The claim itself is weak to avoid a cycle.
    pub(crate) fn attach_fiber(&self, key: PluginKey, fiber: Arc<Fiber>) {
        let mut allocations = self.state.allocations.lock();
        let allocation = allocations
            .entry(key)
            .or_insert_with(|| PluginGroup::new(key))
            .clone();
        let claim = ResidencyClaim {
            allocation: Arc::downgrade(&allocation),
            fiber: Arc::downgrade(&fiber),
            registry: Arc::downgrade(&self.state),
        };
        let previous = fiber.residency.lock().replace(claim);
        assert!(
            previous.is_none(),
            "a Fiber may have only one residency occurrence"
        );
        allocation.fibers.lock().insert(fiber.clone());
        let previous_resident = self
            .state
            .residents
            .lock()
            .insert(fiber.id().clone(), fiber);
        debug_assert!(
            previous_resident.is_none(),
            "a Fiber may have only one flat residency entry"
        );
        #[cfg(test)]
        self.state.admissions.fetch_add(1, Ordering::SeqCst);
    }
    /// Move one live Fiber's exact residency occurrence to another grouping
    /// allocation without changing flat residency or Fiber identity.
    #[cfg(feature = "internal-api")]
    pub(crate) fn move_fiber(&self, key: PluginKey, fiber: &Arc<Fiber>) {
        let (removed, old_allocation) = {
            let mut allocations = self.state.allocations.lock();
            let mut residency = fiber.residency.lock();
            let previous = residency
                .take()
                .expect("a live prepared Fiber has one residency occurrence");
            let old_allocation = previous
                .allocation
                .upgrade()
                .expect("a live residency occurrence retains its allocation");
            if old_allocation.id == key {
                *residency = Some(previous);
                return;
            }

            let (removed, old_empty) = old_allocation.take_fiber(fiber);
            let removed_allocation = if old_empty
                && allocations
                    .get(&old_allocation.id)
                    .is_some_and(|current| Arc::ptr_eq(current, &old_allocation))
            {
                allocations.remove(&old_allocation.id)
            } else {
                None
            };

            let allocation = allocations
                .entry(key)
                .or_insert_with(|| PluginGroup::new(key))
                .clone();
            allocation.fibers.lock().insert(fiber.clone());
            *residency = Some(ResidencyClaim {
                allocation: Arc::downgrade(&allocation),
                fiber: Arc::downgrade(fiber),
                registry: Arc::downgrade(&self.state),
            });
            (removed, removed_allocation)
        };
        drop(removed);
        drop(old_allocation);
    }
    /// Atomically detach one current allocation and freeze its completion set.
    ///
    /// Attach uses the same Registry → allocation lock order, so a Fiber is
    /// either already in `fibers` when the mapping is detached or it observes
    /// the missing mapping and attaches to a fresh allocation. Recursion is
    /// checked while both facts are fixed and therefore refuses before detach.
    fn detach_for_removal(
        &self,
        key: PluginKey,
    ) -> std::result::Result<Option<DetachedGroup>, LifecycleRecursion> {
        let mut allocations = self.state.allocations.lock();
        let Some(allocation) = allocations.get(&key).cloned() else {
            return Ok(None);
        };
        let fibers = allocation.fibers.lock();
        crate::fiber::refuse_group_removal_recursion(fibers.ordered.values())?;
        let frozen = fibers.snapshot();
        let detached = allocations
            .remove(&key)
            .expect("current allocation remains mapped while Registry lock is held");
        drop(fibers);
        Ok(Some(DetachedGroup {
            allocation: detached,
            fibers: frozen,
        }))
    }
}

/// One committed bulk-removal allocation. Keeping the allocation strongly alive
/// lets every frozen Fiber release its exact weak residency claim while the old
/// mapping is detached and a same-key replacement may already exist.
struct DetachedGroup {
    allocation: Arc<PluginGroup>,
    fibers: Vec<Arc<Fiber>>,
}

impl DetachedGroup {
    async fn dispose_all(self, root: &Arc<crate::context::Root>) {
        let Self { allocation, fibers } = self;
        for fiber in fibers {
            fiber.dispose().await;
            // Exact disposal and unlink have completed, but this frozen
            // snapshot can now be the last Arc retaining user Plugin input.
            // Contain its destructor separately so a panic cannot skip the
            // remaining members or suppress group completion.
            let logger = root.logger.logger_for_fiber(&fiber.name);
            crate::contained::contain("bulk removal member destruction", Some(&logger), || {
                drop(fiber)
            });
        }
        debug_assert_eq!(allocation.fiber_count(), 0);
    }
}

impl crate::Context {
    /// Remove the current allocation for typed Plugin `P`.
    ///
    /// Detach is the irreversible commit: members already attached are frozen
    /// into this removal, while later same-type spawns create or join a fresh
    /// allocation. After detach, disposal is framework-owned and reaches every
    /// member's ordinary terminal unlink barrier even if this caller is
    /// cancelled or keeps this future without polling it. An absent allocation
    /// is already removed. As with
    /// [`FiberHandle::dispose`](crate::FiberHandle::dispose), await this future
    /// rather than blocking a Tokio worker thread on it.
    ///
    /// A call from the settle context of a Fiber in the current allocation is
    /// refused before detach so it cannot synchronously wait on its own teardown.
    pub async fn remove_plugins<P: crate::Plugin>(
        &self,
    ) -> std::result::Result<(), LifecycleRecursion> {
        let detached = self
            .root
            .registry
            .detach_for_removal(PluginKey::Typed(TypeId::of::<P>()))?;
        let Some(detached) = detached else {
            return Ok(());
        };

        let report = crate::framework_task::PanicReport {
            logger: self.logger(),
            operation: "typed plugin removal",
            context: format!("plugin={}", std::any::type_name::<P>()),
        };
        let root = self.root.clone();
        crate::effect::CallerDriven::new(root.runtime.clone(), Some(report), async move {
            detached.dispose_all(&root).await;
        })
        .await;
        Ok(())
    }
}

pub(crate) struct ResidencyClaim {
    allocation: Weak<PluginGroup>,
    fiber: Weak<Fiber>,
    registry: Weak<RegistryState>,
}

impl ResidencyClaim {
    /// Release only the exact allocation represented by this claim.
    pub(crate) fn release(self) {
        let (Some(registry), Some(allocation), Some(fiber)) = (
            self.registry.upgrade(),
            self.allocation.upgrade(),
            self.fiber.upgrade(),
        ) else {
            return;
        };
        // Match attach's registry → allocation lock order. This is what
        // prevents release from deadlocking an attach racing terminal unlink.
        let (removed_group_fiber, removed_resident, removed_allocation) = {
            let mut allocations = registry.allocations.lock();
            let current = allocations
                .get(&allocation.id)
                .is_some_and(|candidate| Arc::ptr_eq(candidate, &allocation));
            let (removed_group_fiber, idle) = allocation.take_fiber(&fiber);
            let removed_allocation = if current && idle {
                allocations.remove(&allocation.id)
            } else {
                None
            };
            let removed_resident = registry.residents.lock().remove(fiber.id());
            (removed_group_fiber, removed_resident, removed_allocation)
        };
        // A resident Fiber can own plugin/config values with arbitrary Drop.
        // Move every potentially-last strong reference out of all framework
        // critical sections before destruction.
        drop(removed_group_fiber);
        drop(removed_resident);
        drop(removed_allocation);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fiber::Fiber;
    use crate::{Context, Plugin, PreparedPlugin};
    use std::convert::Infallible;
    use std::future::{Future, ready};
    use std::sync::atomic::{AtomicBool, Ordering};

    struct ReentrantDrop {
        registry: Weak<RegistryState>,
        observed_unlocked: Arc<AtomicBool>,
    }

    impl Drop for ReentrantDrop {
        fn drop(&mut self) {
            let unlocked = self.registry.upgrade().is_some_and(|state| {
                state.allocations.try_lock().is_some() && state.residents.try_lock().is_some()
            });
            self.observed_unlocked.store(unlocked, Ordering::SeqCst);
        }
    }

    impl Plugin for ReentrantDrop {
        type Config = ();
        type Input = ();
        type PrepareError = Infallible;
        type ApplyError = Infallible;

        fn prepare(&self, (): ()) -> Result<(), Infallible> {
            Ok(())
        }

        fn apply(
            &self,
            _ctx: Context,
            _prepared: &(),
        ) -> impl Future<Output = Result<(), Infallible>> + Send {
            ready(Ok(()))
        }
    }

    fn attach(registry: &Registry, key: PluginKey, fiber: &Arc<Fiber>) {
        registry.attach_fiber(key, fiber.clone());
    }

    #[test]
    #[cfg(feature = "internal-api")]
    fn foreign_aliases_survive_the_last_fiber_of_the_current_allocation() {
        let registry = Registry::new();
        let first = crate::plugin::fresh_foreign_registry_identity();
        let second = crate::plugin::fresh_foreign_registry_identity();
        let third = crate::plugin::fresh_foreign_registry_identity();
        let unused = crate::plugin::fresh_foreign_registry_identity();
        let key = |identity| PluginKey::Foreign(TypeId::of::<()>(), identity);
        assert!(!registry.foreign_identity_referenced(first));
        assert!(!registry.foreign_identity_referenced(unused));
        assert!(registry.snapshot_group(key(first)).is_empty());
        let fiber = Fiber::new("alias");
        attach(&registry, key(first), &fiber);
        assert_eq!(registry.snapshot_group(key(first)).len(), 1);
        assert!(Arc::ptr_eq(&registry.snapshot_group(key(first))[0], &fiber));
        assert_eq!(registry.replace_foreign_identity(first, second), first);
        registry.move_fiber(key(second), &fiber);
        assert!(registry.snapshot_group(key(first)).is_empty());
        assert_eq!(registry.snapshot_group(key(second)).len(), 1);
        assert!(Arc::ptr_eq(
            &registry.snapshot_group(key(second))[0],
            &fiber
        ));
        registry.move_fiber(key(second), &fiber);
        assert_eq!(registry.snapshot_group(key(second)).len(), 1);
        assert_eq!(registry.replace_foreign_identity(first, third), second);
        registry.move_fiber(key(third), &fiber);
        assert!(registry.snapshot_group(key(second)).is_empty());
        assert_eq!(registry.snapshot_group(key(third)).len(), 1);
        assert!(Arc::ptr_eq(&registry.snapshot_group(key(third))[0], &fiber));
        assert_eq!(registry.resolve_foreign_identity(first), third);
        assert_eq!(registry.resolve_foreign_identity(second), third);
        let claim = fiber.residency.lock().take().unwrap();
        claim.release();
        assert!(registry.snapshot_group(key(third)).is_empty());
        assert_eq!(registry.resolve_foreign_identity(first), third);
        assert!(registry.foreign_identity_referenced(third));
        assert!(!registry.foreign_identity_referenced(unused));
    }

    #[test]
    fn registry_strongly_retains_an_admitted_fiber() {
        let registry = Registry::new();
        let fiber = Fiber::new("resident");
        let weak = Arc::downgrade(&fiber);
        attach(&registry, PluginKey::Anonymous(1), &fiber);

        drop(fiber);

        assert!(weak.upgrade().is_some());
        assert_eq!(registry.resident_fiber_count(), 1);
    }

    #[test]
    fn terminal_unlink_drops_the_last_fiber_outside_registry_locks() {
        let ctx = Context::new();
        let registry = &ctx.root.registry;
        let observed_unlocked = Arc::new(AtomicBool::new(false));
        let prepared = PreparedPlugin::from_input(
            ReentrantDrop {
                registry: Arc::downgrade(&registry.state),
                observed_unlocked: observed_unlocked.clone(),
            },
            (),
        );
        let PreparedPlugin {
            plugin,
            name,
            inject,
            contract: _,
            registry_key,
            runtime_domain_shutdown: _,
        } = prepared;
        let fiber = Fiber::new(name.clone());
        fiber
            .spawn_state
            .install(crate::fiber::InstalledSpawn {
                plugin,
                name,
                inject,
                scope: ctx.clone(),
                plugin_key: registry_key,
                spawning_ctx: ctx.clone(),
            })
            .unwrap();
        registry.attach_fiber(registry_key, fiber.clone());

        drop(fiber);
        let resident = registry
            .snapshot_fibers()
            .pop()
            .expect("Fiber remains resident");
        resident.release_residency();
        drop(resident);

        assert!(observed_unlocked.load(Ordering::SeqCst));
        assert_eq!(registry.resident_fiber_count(), 0);
    }

    crate::test_harness::cordis_test! {
    async fn typed_and_anonymous_claims_release_and_prune_their_exact_allocation() {
        let registry = Registry::new();
        let cases = [
            PluginKey::Typed(TypeId::of::<u8>()),
            PluginKey::Anonymous(2),
        ];

        for key in cases {
            let fiber = Fiber::new("resident");
            attach(&registry, key, &fiber);
            assert_eq!(registry.resident_fiber_count(), 1);

            fiber.dispose().await;

            assert_eq!(registry.resident_fiber_count(), 0);
            assert!(!registry.state.allocations.lock().contains_key(&key));
        }
    }
    }

    #[test]
    fn detached_members_remain_flat_residents_until_exact_terminal_release() {
        let registry = Registry::new();
        let key = PluginKey::Typed(TypeId::of::<u128>());
        let old = Fiber::new("old");
        attach(&registry, key, &old);

        let detached = registry
            .detach_for_removal(key)
            .unwrap()
            .expect("current typed allocation detaches");
        assert!(registry.state.allocations.lock().get(&key).is_none());
        assert!(
            registry
                .snapshot_fibers()
                .iter()
                .any(|fiber| Arc::ptr_eq(fiber, &old))
        );

        let replacement = Fiber::new("replacement");
        attach(&registry, key, &replacement);
        let residents = registry.snapshot_fibers();
        assert_eq!(residents.len(), 2);
        assert!(residents.iter().any(|fiber| Arc::ptr_eq(fiber, &old)));
        assert!(
            residents
                .iter()
                .any(|fiber| Arc::ptr_eq(fiber, &replacement))
        );

        old.release_residency();
        let residents = registry.snapshot_fibers();
        assert_eq!(residents.len(), 1);
        assert!(Arc::ptr_eq(&residents[0], &replacement));
        assert_eq!(detached.allocation.fiber_count(), 0);

        replacement.release_residency();
        assert!(registry.snapshot_fibers().is_empty());
    }

    #[test]
    fn attach_first_defeats_prune_for_typed_and_anonymous_allocations() {
        let registry = Registry::new();
        for key in [
            PluginKey::Typed(TypeId::of::<u16>()),
            PluginKey::Anonymous(7),
        ] {
            let first = Fiber::new("first");
            attach(&registry, key, &first);
            let allocation = registry.state.allocations.lock().get(&key).unwrap().clone();

            let second = Fiber::new("second");
            attach(&registry, key, &second);
            first.release_residency();

            assert_eq!(allocation.fiber_count(), 1);
            assert!(Arc::ptr_eq(
                registry.state.allocations.lock().get(&key).unwrap(),
                &allocation
            ));
            second.release_residency();
            assert!(!registry.state.allocations.lock().contains_key(&key));
        }
    }

    #[test]
    fn prune_first_forces_a_fresh_typed_or_anonymous_allocation() {
        let registry = Registry::new();
        for key in [
            PluginKey::Typed(TypeId::of::<u32>()),
            PluginKey::Anonymous(8),
        ] {
            let first = Fiber::new("first");
            attach(&registry, key, &first);
            let old = registry.state.allocations.lock().get(&key).unwrap().clone();
            first.release_residency();
            assert!(!registry.state.allocations.lock().contains_key(&key));

            let replacement = Fiber::new("replacement");
            attach(&registry, key, &replacement);
            let fresh = registry.state.allocations.lock().get(&key).unwrap().clone();
            assert!(!Arc::ptr_eq(&old, &fresh));
            replacement.release_residency();
        }
    }

    #[test]
    fn releasing_an_old_claim_cannot_prune_a_typed_or_anonymous_replacement() {
        let registry = Registry::new();
        for key in [
            PluginKey::Typed(TypeId::of::<u64>()),
            PluginKey::Anonymous(9),
        ] {
            let first = Fiber::new("first");
            attach(&registry, key, &first);

            // This is the committed-detach window of Registry removal: the old
            // allocation remains alive while its frozen Fibers are being disposed,
            // but the grouping key already selects a fresh allocation.
            let detached = registry.state.allocations.lock().remove(&key).unwrap();
            let replacement = Fiber::new("replacement");
            attach(&registry, key, &replacement);

            first.release_residency();

            assert_eq!(detached.fiber_count(), 0);
            assert_eq!(registry.resident_fiber_count(), 1);
            let replacement_allocation = replacement
                .residency
                .lock()
                .as_ref()
                .unwrap()
                .allocation
                .upgrade()
                .unwrap();
            assert!(Arc::ptr_eq(
                registry.state.allocations.lock().get(&key).unwrap(),
                &replacement_allocation
            ));
            replacement.release_residency();
            assert_eq!(registry.resident_fiber_count(), 0);
        }
    }

    #[test]
    fn plugin_group_thousand_member_random_removal_preserves_insertion_order() {
        let registry = Registry::new();
        let key = PluginKey::Anonymous(404);
        let mut live = Vec::with_capacity(1024);
        for idx in 0..1024_usize {
            let fiber = Fiber::new("group-member");
            attach(&registry, key, &fiber);
            live.push((idx, fiber));
        }

        let mut rng = crate::test_harness::SplitMix64::new(0x4E61_5749_1024_0034);
        for _ in 0..512 {
            let pick = rng.next_range(live.len());
            let (_, removed) = live.remove(pick);
            removed.release_residency();
        }
        assert_eq!(registry.resident_fiber_count(), 512);
        let group = registry.state.allocations.lock().get(&key).unwrap().clone();
        let snap = group.fibers.lock().snapshot();
        assert_eq!(snap.len(), live.len());
        for (actual, (_, expected)) in snap.iter().zip(&live) {
            assert_eq!(
                actual.id(),
                expected.id(),
                "BTreeMap sequence order must match insertion order"
            );
        }

        for (_, remaining) in live {
            remaining.release_residency();
        }
        assert_eq!(registry.resident_fiber_count(), 0);
        assert!(!registry.state.allocations.lock().contains_key(&key));
    }

    use crate::test_harness::{self as harness, cordis_test};

    cordis_test! {
        async fn final_arc_fiber_drop_on_residency_release_can_reenter_registry_without_deadlock() {
            use crate::{Context, Plugin, PreparedPlugin};
            use std::convert::Infallible;

            struct ReenterOnDrop {
                root: std::sync::Weak<crate::context::Root>,
                reentered: Arc<AtomicUsize>,
            }

            impl Drop for ReenterOnDrop {
                fn drop(&mut self) {
                    if let Some(root) = self.root.upgrade() {
                        let _ = root.registry.snapshot_fibers();
                        self.reentered.fetch_add(1, Ordering::SeqCst);
                    }
                }
            }

            struct DestructorProbePlugin;

            impl Plugin for DestructorProbePlugin {
                type Config = Arc<ReenterOnDrop>;
                type Input = Arc<ReenterOnDrop>;
                type PrepareError = Infallible;
                type ApplyError = Infallible;

                fn prepare(&self, cfg: Self::Config) -> Result<Self::Input, Infallible> {
                    Ok(cfg)
                }

                async fn apply(&self, _ctx: Context, _input: &Self::Input) -> Result<(), Infallible> {
                    Ok(())
                }
            }

            let root_ctx = Context::new();
            let reentered = Arc::new(AtomicUsize::new(0));
            let guard = Arc::new(ReenterOnDrop {
                root: Arc::downgrade(&root_ctx.root),
                reentered: reentered.clone(),
            });
            let handle = root_ctx
                .spawn(PreparedPlugin::from_input(DestructorProbePlugin, guard))
                .await
                .expect("spawn probe plugin");
            handle.dispose().await.expect("dispose probe plugin");
            drop(handle);
            assert_eq!(
                reentered.load(Ordering::SeqCst),
                1,
                "destructor reentered Registry::snapshot_fibers cleanly without deadlock"
            );
        }
    }

    #[cfg(feature = "internal-api")]
    #[test]
    fn foreign_alias_table_matches_splitmix64_bidirectional_reference_model() {
        let mut table = ForeignAliasTable::default();
        let ids: Vec<_> = (0..16)
            .map(|_| crate::plugin::fresh_foreign_registry_identity())
            .collect();
        let mut model: Vec<_> = ids.clone();
        let mut rng = crate::test_harness::SplitMix64::new(0xFA11_A57B_2026_0034);

        for step in 0..240 {
            let src_idx = rng.next_range(ids.len());
            let dst_idx = rng.next_range(ids.len());
            let src = ids[src_idx];
            let dst = ids[dst_idx];

            // Model semantics of ForeignAliasTable::replace(src, dst):
            // 1. `dst` ceases to forward anywhere (becomes canonical root for itself).
            model[dst_idx] = dst;
            // 2. Let `resolved = model[src_idx]`; if `resolved != dst`, repoint `resolved`
            //    and every alias currently forwarding to `resolved` directly to `dst`.
            let expected_resolved = model[src_idx];
            if expected_resolved != dst {
                for entry in &mut model {
                    if *entry == expected_resolved {
                        *entry = dst;
                    }
                }
                if let Some(res_pos) = ids.iter().position(|&x| x == expected_resolved) {
                    model[res_pos] = dst;
                }
            }

            let actual_resolved = table.replace(src, dst);
            assert_eq!(
                actual_resolved, expected_resolved,
                "step {step}: replace return mismatch"
            );

            for (i, &id) in ids.iter().enumerate() {
                assert_eq!(
                    table.resolve(id),
                    model[i],
                    "step {step}: resolve mismatch for slot {i}"
                );
                let expected_ref = model[i] != id
                    || model
                        .iter()
                        .enumerate()
                        .any(|(j, &target)| j != i && target == id);
                assert_eq!(
                    table.is_referenced(id),
                    expected_ref,
                    "step {step}: is_referenced mismatch for slot {i}"
                );
            }
        }
    }
}

#[cfg(test)]
mod caller_driven_owner_tests {
    use super::*;
    #[cfg(not(target_family = "wasm"))]
    use crate::test_harness as harness;
    use crate::{Context, FiberState, Plugin, PreparedPlugin};
    use futures::FutureExt;
    use std::convert::Infallible;
    use std::panic::AssertUnwindSafe;

    /// One async cleanup gated by the test, so the committed removal owner
    /// reaches its first `Pending` inside the member's terminal drain.
    struct GatedCleanup(Arc<tokio::sync::Notify>);

    impl Plugin for GatedCleanup {
        type Config = ();
        type Input = ();
        type PrepareError = Infallible;
        type ApplyError = Infallible;
        fn prepare(&self, (): ()) -> Result<(), Infallible> {
            Ok(())
        }
        async fn apply(&self, ctx: Context, _: &()) -> Result<(), Infallible> {
            let gate = self.0.clone();
            ctx.effect(move || async move { gate.notified().await })
                .unwrap();
            Ok(())
        }
    }

    crate::test_harness::cordis_test! {
    /// A framework-invariant panic in the typed-removal owner after its
    /// hand-off at the first `Pending` still resumes in the removing caller.
    /// The owner is split at the detach commit exactly as
    /// `Context::remove_plugins` builds it, with a probe panic appended after
    /// the drain.
    async fn removal_owner_panic_after_first_pending_reaches_the_caller() {
        let ctx = Context::new();
        let gate = Arc::new(tokio::sync::Notify::new());
        let handle = ctx
            .spawn(PreparedPlugin::from_input(GatedCleanup(gate.clone()), ()))
            .await
            .unwrap();

        let detached = ctx
            .root
            .registry
            .detach_for_removal(PluginKey::Typed(TypeId::of::<GatedCleanup>()))
            .unwrap()
            .expect("the typed allocation is current");
        let root = ctx.root.clone();
        let mut owner = Box::pin(crate::effect::CallerDriven::new(
            crate::runtime::RuntimeBinding::new(None),
            None,
            async move {
                detached.dispose_all(&root).await;
                std::panic::panic_any("removal owner probe");
            },
        ));
        assert!(futures::poll!(owner.as_mut()).is_pending());
        gate.notify_one();

        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            AssertUnwindSafe(owner).catch_unwind(),
        )
        .await
        .expect("the owner reaches its probe");
        let payload = outcome.expect_err("the owner panic reaches the caller");
        assert_eq!(payload.downcast_ref::<&str>(), Some(&"removal owner probe"));
        assert_eq!(handle.state(), FiberState::Disposed);
    }
    }
}
