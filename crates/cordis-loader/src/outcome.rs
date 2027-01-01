//! Complete immutable semantic outcomes for one Loader execution.
//!
//! [`LoadOutcome`] contains exactly one [`crate::outcome::EntryOutcome`] for every entry in the
//! executed [`crate::LoadPlan`], ordered parent-before-descendant with siblings
//! retaining declaration order. Structural, disabled, and pruned declarations
//! remain explicit rows rather than hidden skips. Plugin execution is partial:
//! one resolver or spawn failure becomes that entry's [`crate::outcome::EntryOutcome::Failed`]
//! and does not erase successful FiberHandles or stop later reachable entries.
//!
//! [`crate::EntryId`] is the exact declarative correlation identity. Resolve
//! keys are repeatable execution metadata, so duplicate keys stay separate
//! occurrences and this module deliberately provides no resolve-key lookup.

use std::collections::HashMap;

use cordis_core::FiberHandle;
use cordis_core::RuntimeDomainShutdown;
use cordis_core::lifecycle::SpawnError;

use crate::plan::EntryId;
use crate::resolver::ResolverFailure;

/// The semantic result of executing one exact declarative plan entry.
///
/// Every plan entry contributes exactly one value. A descendant of a disabled
/// Plugin is always [`Pruned`](Self::Pruned), including structural groups and
/// separately disabled Plugins; otherwise a reachable group is [`Group`](Self::Group),
/// a reachable disabled Plugin is [`Disabled`](Self::Disabled), and a reachable
/// enabled Plugin is either [`Spawned`](Self::Spawned) or [`Failed`](Self::Failed).
#[derive(Debug)]
#[non_exhaustive]
pub enum EntryOutcome {
    /// One reachable structural sequencing group; no Fiber is spawned for it.
    #[non_exhaustive]
    Group {
        /// Exact plan-entry correlation identity.
        id: EntryId,
    },
    /// One reachable disabled Plugin declaration.
    #[non_exhaustive]
    Disabled {
        /// Exact plan-entry correlation identity.
        id: EntryId,
    },
    /// One descendant removed from execution by a disabled Plugin ancestor.
    #[non_exhaustive]
    Pruned {
        /// Exact plan-entry correlation identity.
        id: EntryId,
        /// The reachable disabled Plugin whose subtree pruning covers this row.
        disabled_ancestor: EntryId,
    },
    /// One reachable Plugin successfully resolved and spawned.
    #[non_exhaustive]
    Spawned {
        /// Exact plan-entry correlation identity.
        id: EntryId,
        /// Exact `key`, falling back to `name`, used for this occurrence.
        resolve_key: String,
        /// Consumer control handle for this exact successful Fiber occurrence.
        fiber_handle: FiberHandle,
    },
    /// One reachable Plugin whose independent execution attempt failed.
    #[non_exhaustive]
    Failed {
        /// Exact plan-entry correlation identity.
        id: EntryId,
        /// Exact `key`, falling back to `name`, used for this occurrence.
        resolve_key: String,
        /// Failure normalized at the Loader phase boundary that owns it.
        failure: LoaderFailure,
    },
}

impl EntryOutcome {
    /// Exact plan-entry correlation identity carried by this outcome.
    pub fn id(&self) -> &EntryId {
        match self {
            Self::Group { id }
            | Self::Disabled { id }
            | Self::Pruned { id, .. }
            | Self::Spawned { id, .. }
            | Self::Failed { id, .. } => id,
        }
    }
}

/// Failure of one reachable Plugin entry during Loader execution.
///
/// Failures belong to their containing [`EntryOutcome::Failed`] and never abort
/// the whole load. Resolver errors are already normalized by the synchronous
/// resolver firewall; core spawn errors remain intact.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum LoaderFailure {
    /// The valid resolve key was unknown to the resolver.
    #[error("resolver did not recognize `{key}`")]
    UnresolvedKey {
        /// Exact resolve key for the failed occurrence.
        key: String,
    },
    /// Target resolution, preparation, overlay, or sealing failed.
    #[error("{0}")]
    Resolver(ResolverFailure),
    /// Core lifecycle admission or initial creation failed.
    #[error("{0}")]
    Spawn(SpawnError),
}

/// Complete immutable result of one partial [`crate::LoadPlan`] execution.
///
/// The ordered slice has exactly one row per plan entry. [`LoadOutcome::entry`]
/// performs exact [`EntryId`] correlation, [`LoadOutcome::fiber_handles`] yields every
/// successful FiberHandle in the same semantic execution order, and
/// [`LoadOutcome::is_ok`] is true exactly when no row is
/// [`EntryOutcome::Failed`]. Resolve keys may repeat; Loader intentionally has
/// no last-wins resolve-key projection. Construction is the Loader-to-caller
/// ownership handoff for successful FiberHandles; after delivery, dropping this value or
/// any contained FiberHandle is inert and lifecycle composition is caller policy.
#[derive(Debug)]
#[must_use = "LoadOutcome carries the caller's FiberHandle controls; inspect or retain it explicitly"]
pub struct LoadOutcome {
    entries: Vec<EntryOutcome>,
    index_by_id: HashMap<EntryId, usize>,
    has_failed: bool,
    runtime_domains: Vec<RuntimeDomainShutdown>,
}

impl LoadOutcome {
    pub(crate) fn new(
        entries: Vec<EntryOutcome>,
        runtime_domains: Vec<RuntimeDomainShutdown>,
    ) -> Self {
        let mut index_by_id = HashMap::with_capacity(entries.len());
        let mut has_failed = false;
        for (idx, entry) in entries.iter().enumerate() {
            index_by_id.insert(entry.id().clone(), idx);
            if matches!(entry, EntryOutcome::Failed { .. }) {
                has_failed = true;
            }
        }
        Self {
            entries,
            index_by_id,
            has_failed,
            runtime_domains,
        }
    }

    /// Every execution outcome in deterministic Loader order.
    pub fn entries(&self) -> &[EntryOutcome] {
        &self.entries
    }

    /// Look up the one outcome carrying this exact plan-lineage identity.
    pub fn entry(&self, id: &EntryId) -> Option<&EntryOutcome> {
        self.index_by_id.get(id).map(|&idx| &self.entries[idx])
    }

    /// Iterate successful FiberHandles in their outcome/spawn order.
    pub fn fiber_handles(&self) -> impl Iterator<Item = &FiberHandle> {
        self.entries.iter().filter_map(|entry| match entry {
            EntryOutcome::Spawned { fiber_handle, .. } => Some(fiber_handle),
            _ => None,
        })
    }

    /// Whether this execution contains no [`EntryOutcome::Failed`] row.
    pub fn is_ok(&self) -> bool {
        !self.has_failed
    }

    /// End this delivered Loader graph in reverse execution order, then retire
    /// every distinct executor domain that backed it.
    ///
    /// Once shutdown starts on the first poll, the framework owns the
    /// transaction through terminal Fiber barriers and domain shutdown.
    pub async fn shutdown(self) -> ShutdownReceipt {
        let mut identities = Vec::new();
        let mut members = Vec::new();
        for entry in self.entries {
            if let EntryOutcome::Spawned {
                id, fiber_handle, ..
            } = entry
            {
                let key = identities.len();
                identities.push((id, fiber_handle.id()));
                members.push(cordis_core::HarnessMember::new(key, fiber_handle));
            }
        }
        let core = cordis_core::HarnessShutdown::new(members, self.runtime_domains)
            .run()
            .await;
        ShutdownReceipt {
            members: core
                .members
                .into_iter()
                .map(|member| {
                    let (entry, expected_fiber) = &identities[member.key];
                    debug_assert_eq!(&member.fiber, expected_fiber);
                    ShutdownMemberReceipt {
                        entry: entry.clone(),
                        fiber: member.fiber,
                        generation: ShutdownGeneration(member.generation),
                        claim: match member.claim {
                            cordis_core::HarnessTerminalClaim::Won => ShutdownClaim::Won,
                            cordis_core::HarnessTerminalClaim::Joined => ShutdownClaim::Joined,
                        },
                        final_state: member.final_state,
                        cleanup: member
                            .cleanup
                            .into_iter()
                            .map(|failure| ShutdownCleanupFailure {
                                kind: failure.kind,
                                diagnostic: failure.diagnostic,
                            })
                            .collect(),
                    }
                })
                .collect(),
            domains: core
                .domains
                .into_iter()
                .map(|domain| ShutdownDomainReceipt {
                    identity: ShutdownDomainIdentity(domain.identity),
                    outcome: match domain.outcome {
                        cordis_core::HarnessDomainOutcome::Shutdown => {
                            ShutdownDomainOutcome::Shutdown
                        }
                        cordis_core::HarnessDomainOutcome::Retained { members } => {
                            ShutdownDomainOutcome::Retained { members }
                        }
                        cordis_core::HarnessDomainOutcome::Failed { diagnostic } => {
                            ShutdownDomainOutcome::Failed { diagnostic }
                        }
                        cordis_core::HarnessDomainOutcome::Panicked { diagnostic } => {
                            ShutdownDomainOutcome::Panicked { diagnostic }
                        }
                    },
                })
                .collect(),
        }
    }
}

/// Structured result of one Loader graph's Core-owned shutdown transaction.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ShutdownReceipt {
    /// Reverse-dependency terminal result for every exact Loader entry/Fiber.
    pub members: Vec<ShutdownMemberReceipt>,
    /// Attempt-all executor-domain retirement results.
    pub domains: Vec<ShutdownDomainReceipt>,
}

/// Exact result for one declarative Loader entry and its Fiber generation.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ShutdownMemberReceipt {
    /// Exact declarative identity from the consumed `LoadOutcome`.
    pub entry: EntryId,
    /// Exact Fiber allocation identity.
    pub fiber: cordis_core::FiberId,
    /// Exact generation capability closed by the roster-wide claim commit.
    pub generation: ShutdownGeneration,
    /// Whether this transaction won or joined terminal ownership.
    pub claim: ShutdownClaim,
    /// State observed after the complete terminal barrier.
    pub final_state: cordis_core::FiberState,
    /// Original contained Effect failures from this member's terminal drain.
    pub cleanup: Vec<ShutdownCleanupFailure>,
}

/// Opaque correlation identity of one closed generation.
#[derive(Clone, PartialEq, Eq)]
pub struct ShutdownGeneration(cordis_core::HarnessGenerationIdentity);

impl std::fmt::Debug for ShutdownGeneration {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ShutdownGeneration(..)")
    }
}

/// Opaque correlation identity of one executor domain.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct ShutdownDomainIdentity(cordis_core::RuntimeDomainIdentity);

impl std::fmt::Debug for ShutdownDomainIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ShutdownDomainIdentity(..)")
    }
}

#[cfg(feature = "internal-api")]
impl From<cordis_core::HarnessGenerationIdentity> for ShutdownGeneration {
    fn from(identity: cordis_core::HarnessGenerationIdentity) -> Self {
        Self(identity)
    }
}

#[cfg(feature = "internal-api")]
impl From<cordis_core::RuntimeDomainIdentity> for ShutdownDomainIdentity {
    fn from(identity: cordis_core::RuntimeDomainIdentity) -> Self {
        Self(identity)
    }
}

/// Whether the roster claimed terminal ownership or joined an earlier claim.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShutdownClaim {
    /// This shutdown claimed the generation.
    Won,
    /// Another lifecycle operation already owned terminal cleanup.
    Joined,
}

/// One contained Effect failure observed during teardown.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ShutdownCleanupFailure {
    /// Failure classification.
    pub kind: cordis_core::effect::EffectFailureKind,
    /// Original failure diagnostic.
    pub diagnostic: String,
}

/// Result of attempting to retire one executor domain after member teardown.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ShutdownDomainReceipt {
    /// Exact opaque domain identity.
    pub identity: ShutdownDomainIdentity,
    /// Retained terminal outcome or outstanding membership.
    pub outcome: ShutdownDomainOutcome,
}

/// Outcome of one executor-domain retirement request.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ShutdownDomainOutcome {
    /// The executor completed domain shutdown.
    Shutdown,
    /// Members outside the consumed roster still lease this domain.
    Retained {
        /// Number of remaining leases.
        members: usize,
    },
    /// The executor returned a shutdown failure.
    Failed {
        /// Original failure diagnostic.
        diagnostic: String,
    },
    /// The executor panicked while shutting down.
    Panicked {
        /// Contained panic diagnostic.
        diagnostic: String,
    },
}
