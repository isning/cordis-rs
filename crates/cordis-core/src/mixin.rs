//! Runtime-local, generation-owned foreign mixin projections.
//!
//! The store owns visibility and exact-generation cleanup, isolating targets by
//! the caller's effective Service realm (`RealmKey`). Foreign executors receive
//! only an opaque registration capability and immutable projection metadata;
//! they never receive the Runtime store or lifecycle authority.

use crate::context::{ForeignContextCapability, RealmKey, StaleForeignGeneration};
use crate::effect::DisposableToken;
use crate::fiber::{Fiber, GenerationId};
use crate::gated::{GatedPublishError, PublishStep};
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};

#[derive(Default)]
struct MixinStoreState {
    by_realm: HashMap<RealmKey, HashMap<String, MixinOccurrence>>,
    targets_by_id: HashMap<MixinOccurrenceId, Vec<(RealmKey, String)>>,
}

#[derive(Clone)]
pub(crate) struct MixinStore {
    state: Arc<Mutex<MixinStoreState>>,
}

impl MixinStore {
    pub(crate) fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(MixinStoreState::default())),
        }
    }

    fn withdraw(&self, id: MixinOccurrenceId) {
        let mut state = self.state.lock();
        let targets = state
            .targets_by_id
            .remove(&id)
            .expect("single-claim mixin cleanup owns published target list");
        for (realm, target) in targets {
            let realm_map = state
                .by_realm
                .get_mut(&realm)
                .expect("published mixin realm remains present until withdrawn");
            let _ = realm_map
                .remove(&target)
                .expect("published mixin target remains present until withdrawn");
            if realm_map.is_empty() {
                state.by_realm.remove(&realm);
            }
        }
    }

    pub(crate) fn resolve(&self, realm: RealmKey, target: &str) -> Option<ForeignMixinProjection> {
        let (id, owner, generation) = {
            let state = self.state.lock();
            let occurrence = state.by_realm.get(&realm)?.get(target)?;
            (
                occurrence.id,
                occurrence.owner.upgrade()?,
                occurrence.generation.clone(),
            )
        };

        // Publication acquires the generation gate before the store. Match
        // that order, then recheck the exact occurrence after the unlocked gap.
        let _gate = owner.service_mutation_gate.lock();
        if !owner.admits_generation_while_gated(&generation) {
            return None;
        }
        let state = self.state.lock();
        let occurrence = state.by_realm.get(&realm)?.get(target)?;
        if occurrence.id != id {
            return None;
        }
        Some(ForeignMixinProjection {
            source: Arc::clone(&occurrence.source),
            key: Arc::clone(&occurrence.key),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct MixinOccurrenceId(u64);

impl MixinOccurrenceId {
    fn fresh() -> Self {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        let prev = crate::runtime::fetch_checked_add_one_u64(&NEXT_ID, Ordering::Relaxed)
            .expect("mixin occurrence identity space exhausted");
        Self(prev)
    }
}

struct MixinOccurrence {
    id: MixinOccurrenceId,
    owner: Weak<Fiber>,
    generation: GenerationId,
    source: Arc<str>,
    key: Arc<str>,
}

struct MixinPublish<'a> {
    store: &'a MixinStore,
    id: MixinOccurrenceId,
    owner: &'a Arc<Fiber>,
    generation: &'a GenerationId,
    source: Arc<str>,
    entries: &'a [(RealmKey, String, Arc<str>)],
}

impl PublishStep for MixinPublish<'_> {
    type Output = ();
    type Error = String;

    fn publish(&mut self) -> Result<(), String> {
        let mut state = self.store.state.lock();
        if let Some((_, target, _)) = self.entries.iter().find(|(realm, target, _)| {
            state
                .by_realm
                .get(realm)
                .is_some_and(|realm_map| realm_map.contains_key(target))
        }) {
            return Err(target.clone());
        }
        let mut reverse_targets = Vec::with_capacity(self.entries.len());
        for (realm, target, key) in self.entries {
            state.by_realm.entry(*realm).or_default().insert(
                target.clone(),
                MixinOccurrence {
                    id: self.id,
                    owner: Arc::downgrade(self.owner),
                    generation: self.generation.clone(),
                    source: Arc::clone(&self.source),
                    key: Arc::clone(key),
                },
            );
            reverse_targets.push((*realm, target.clone()));
        }
        state.targets_by_id.insert(self.id, reverse_targets);
        Ok(())
    }
}

/// Immutable source projection resolved by the authoritative Runtime store.
#[doc(hidden)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForeignMixinProjection {
    source: Arc<str>,
    key: Arc<str>,
}

impl ForeignMixinProjection {
    /// Service name whose current core occurrence supplies the projected value.
    pub fn source(&self) -> &str {
        &self.source
    }

    /// Property read from the resolved source Service value.
    pub fn key(&self) -> &str {
        &self.key
    }
}

/// Opaque claim for one exact generation-owned mixin registration.
#[doc(hidden)]
#[must_use = "dropping a mixin registration leaves generation cleanup armed"]
pub struct ForeignMixinRegistration {
    store: MixinStore,
    id: MixinOccurrenceId,
    owner: Weak<Fiber>,
    cleanup: DisposableToken,
}

impl ForeignMixinRegistration {
    /// Remove this exact registration early if its generation still owns it.
    pub fn dispose(self) -> bool {
        let Some(owner) = self.owner.upgrade() else {
            return false;
        };
        let Some(cleanup) = owner.remove_disposable(self.cleanup) else {
            return false;
        };
        drop(cleanup);
        self.store.withdraw(self.id);
        true
    }
}

/// Refusal to register one foreign mixin projection set.
#[doc(hidden)]
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ForeignMixinError {
    /// The caller's exact generation no longer admits registrations.
    #[error("the foreign Context generation is stale")]
    StaleGeneration,
    /// A target was repeated in the requested projection set.
    #[error("mixin projection contains duplicate targets")]
    DuplicateTarget,
    /// A live Runtime-local registration already owns one requested target.
    #[error("mixin target `{target}` is already registered")]
    TargetOccupied {
        /// First requested target already held by a live occurrence.
        target: String,
    },
    /// An empty projection set has no observable mixin behavior.
    #[error("mixin projection cannot be empty")]
    Empty,
}

impl ForeignContextCapability {
    /// Register one atomic Runtime-local projection set through this exact generation.
    pub fn register_mixin(
        &self,
        source: String,
        entries: Vec<(String, String)>,
    ) -> Result<ForeignMixinRegistration, ForeignMixinError> {
        if entries.is_empty() {
            return Err(ForeignMixinError::Empty);
        }
        let mut unique = HashSet::with_capacity(entries.len());
        for (target, _) in &entries {
            if !unique.insert(target.as_str()) {
                return Err(ForeignMixinError::DuplicateTarget);
            }
        }
        let (root, owner, generation) = self
            .runtime_parts()
            .map_err(|_: StaleForeignGeneration| ForeignMixinError::StaleGeneration)?;
        let resolved_entries: Vec<(RealmKey, String, Arc<str>)> = entries
            .into_iter()
            .map(|(target, key)| {
                let realm = self.isolate_key(&target);
                (realm, target, Arc::from(key))
            })
            .collect();
        let id = MixinOccurrenceId::fresh();
        let cleanup_store = root.mixins.clone();
        let mut step = MixinPublish {
            store: &root.mixins,
            id,
            owner: &owner,
            generation: &generation,
            source: Arc::from(source),
            entries: &resolved_entries,
        };
        let (cleanup, ()) = crate::gated::push_gated_generation(
            &owner,
            &generation,
            crate::effect::sync_cleanup(move || {
                cleanup_store.withdraw(id);
            }),
            &mut step,
        )
        .map_err(|error| match error {
            GatedPublishError::InactiveContext => ForeignMixinError::StaleGeneration,
            GatedPublishError::PublishRefused(target) => {
                ForeignMixinError::TargetOccupied { target }
            }
        })?;
        Ok(ForeignMixinRegistration {
            store: root.mixins.clone(),
            id,
            owner: Arc::downgrade(&owner),
            cleanup,
        })
    }

    /// Resolve one target only inside this capability's owning Runtime and effective Service realm.
    pub fn resolve_mixin(
        &self,
        target: &str,
    ) -> Result<Option<ForeignMixinProjection>, StaleForeignGeneration> {
        self.validate()?;
        Ok(self.root().mixins.resolve(self.isolate_key(target), target))
    }
}
