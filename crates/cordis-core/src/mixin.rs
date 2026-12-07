//! Runtime-local, generation-owned foreign mixin projections.
//!
//! The store owns visibility and exact-generation cleanup. Foreign executors
//! receive only an opaque registration capability and immutable projection
//! metadata; they never receive the Runtime store or lifecycle authority.

use crate::context::{ForeignContextCapability, StaleForeignGeneration};
use crate::effect::DisposableToken;
use crate::fiber::{Fiber, GenerationId};
use crate::gated::{GatedPublishError, PublishRefused, PublishStep};
use parking_lot::Mutex;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Weak};

#[derive(Clone)]
pub(crate) struct MixinStore {
    state: Arc<Mutex<BTreeMap<String, MixinOccurrence>>>,
}

impl MixinStore {
    pub(crate) fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(BTreeMap::new())),
        }
    }

    fn withdraw(&self, id: &MixinOccurrenceId) -> bool {
        let mut state = self.state.lock();
        let before = state.len();
        state.retain(|_, occurrence| occurrence.id != *id);
        state.len() != before
    }

    fn resolve(&self, target: &str) -> Option<ForeignMixinProjection> {
        let (id, owner, generation) = {
            let state = self.state.lock();
            let occurrence = state.get(target)?;
            (
                occurrence.id.clone(),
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
        let occurrence = state.get(target)?;
        if occurrence.id != id {
            return None;
        }
        Some(ForeignMixinProjection {
            source: occurrence.source.clone(),
            key: occurrence.key.clone(),
        })
    }
}

#[derive(Clone)]
struct MixinOccurrenceId(Arc<()>);

impl MixinOccurrenceId {
    fn fresh() -> Self {
        Self(Arc::new(()))
    }
}

impl PartialEq for MixinOccurrenceId {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for MixinOccurrenceId {}

struct MixinOccurrence {
    id: MixinOccurrenceId,
    owner: Weak<Fiber>,
    generation: GenerationId,
    source: String,
    key: String,
}

struct MixinPublish<'a> {
    store: &'a MixinStore,
    id: MixinOccurrenceId,
    owner: &'a Arc<Fiber>,
    generation: &'a GenerationId,
    source: &'a str,
    entries: &'a [(String, String)],
    occupied: Option<String>,
}

impl PublishStep for MixinPublish<'_> {
    fn publish(&mut self) -> Result<(), PublishRefused> {
        let mut state = self.store.state.lock();
        if let Some((target, _)) = self
            .entries
            .iter()
            .find(|(target, _)| state.contains_key(target))
        {
            self.occupied = Some(target.clone());
            return Err(PublishRefused);
        }
        for (target, key) in self.entries {
            state.insert(
                target.clone(),
                MixinOccurrence {
                    id: self.id.clone(),
                    owner: Arc::downgrade(self.owner),
                    generation: self.generation.clone(),
                    source: self.source.to_owned(),
                    key: key.clone(),
                },
            );
        }
        Ok(())
    }
}

/// Immutable source projection resolved by the authoritative Runtime store.
#[doc(hidden)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForeignMixinProjection {
    source: String,
    key: String,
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
        self.store.withdraw(&self.id)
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
        let unique = entries
            .iter()
            .map(|(target, _)| target.as_str())
            .collect::<BTreeSet<_>>();
        if unique.len() != entries.len() {
            return Err(ForeignMixinError::DuplicateTarget);
        }
        let (root, owner, generation) = self
            .runtime_parts()
            .map_err(|_: StaleForeignGeneration| ForeignMixinError::StaleGeneration)?;
        let id = MixinOccurrenceId::fresh();
        let cleanup_store = root.mixins.clone();
        let cleanup_id = id.clone();
        let mut step = MixinPublish {
            store: &root.mixins,
            id: id.clone(),
            owner: &owner,
            generation: &generation,
            source: &source,
            entries: &entries,
            occupied: None,
        };
        let cleanup = crate::gated::push_gated_generation(
            &owner,
            &generation,
            crate::effect::sync_cleanup(move || {
                cleanup_store.withdraw(&cleanup_id);
            }),
            &mut step,
        )
        .map_err(|error| match error {
            GatedPublishError::InactiveContext => ForeignMixinError::StaleGeneration,
            GatedPublishError::PublishRefused => ForeignMixinError::TargetOccupied {
                target: step
                    .occupied
                    .take()
                    .expect("mixin refusal records the conflicting target"),
            },
        })?;
        Ok(ForeignMixinRegistration {
            store: root.mixins.clone(),
            id,
            owner: Arc::downgrade(&owner),
            cleanup,
        })
    }

    /// Resolve one target only inside this capability's owning Runtime.
    pub fn resolve_mixin(
        &self,
        target: &str,
    ) -> Result<Option<ForeignMixinProjection>, StaleForeignGeneration> {
        let (root, _, _) = self.runtime_parts()?;
        Ok(root.mixins.resolve(target))
    }
}
