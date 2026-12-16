//! Declarative loading for Cordis.
//!
//! This crate exposes immutable validated Loader plans, the synchronous target-
//! resolution firewall, and partial execution with one complete ordered semantic
//! outcome per plan entry. Source declarations are frozen without exposing
//! backing topology; resolver adaptation ends raw JSON before lifecycle admission.
//! Per-execution realm interpretation and pre-delivery result handoff remain private
//! Loader protocol layers.

mod handoff;
#[cfg(feature = "internal-api")]
mod managed;
#[cfg(test)]
mod vocabulary_inventory;

/// Complete per-entry execution outcomes and Loader failures.
pub mod outcome;
/// Immutable plan construction and serialized Loader source schema.
pub mod plan;
/// Synchronous target-specific resolution and typed JSON preparation.
pub mod resolver;
/// Immutable prepared-target catalog adapter for `cordis-package`.
#[cfg(feature = "package-catalog")]
pub mod package_catalog;
/// Unified polyglot artifact detection and executor routing.
#[cfg(feature = "polyglot-routing")]
pub mod routing;
/// Safe dynamic plugin hot reload with versioned staging and generation draining.
#[cfg(feature = "polyglot-routing")]
pub mod hot_reload;
/// Host-side `cordis.toml` permission policy, lockfile persistence, and hot-reload upgrade gate.
#[cfg(feature = "polyglot-routing")]
pub mod permissions_host;
/// Versioned multi-target `cordis.bundle.json` parsing, SHA-256 verification, and target routing.
#[cfg(feature = "polyglot-routing")]
pub mod bundle_routing;

#[cfg(feature = "internal-api")]
pub use managed::{
    ManagedEntry, ManagedLiveUpdate, ManagedLoad, ManagedMutationError, ManagedStartupEntry,
    ManagedStartupState, RemovedEntry,
};
pub use outcome::{
    LoadOutcome, ShutdownClaim, ShutdownCleanupFailure, ShutdownDomainIdentity,
    ShutdownDomainOutcome, ShutdownDomainReceipt, ShutdownGeneration, ShutdownMemberReceipt,
    ShutdownReceipt,
};
pub use plan::{EntryGroup, EntryId, LoadPlan, LoadPlanBuilder, PluginEntry};
pub use resolver::PluginResolver;

#[cfg(feature = "polyglot-routing")]
pub use cordis_executor::{
    AbiHashInputs, GcReport, PreloadedRuntime, RuntimeArchive, RuntimeDeps, RuntimeStore,
    RuntimeStoreError, SdkMetaCrateEntry, SdkMetaManifest,
};
