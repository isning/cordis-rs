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

/// Zero-VM asynchronous [`RuntimeBackend`] contract and registry for polyglot loading.
#[cfg(feature = "polyglot-routing")]
pub mod backend;
/// Versioned multi-target `cordis.bundle.json` parsing, SHA-256 verification, and target routing.
#[cfg(feature = "polyglot-routing")]
pub mod bundle_routing;
/// Safe dynamic plugin hot reload with versioned staging and generation draining.
#[cfg(feature = "polyglot-routing")]
pub mod hot_reload;
/// Complete per-entry execution outcomes and Loader failures.
pub mod outcome;
/// Immutable prepared-target catalog adapter for `cordis-package`.
#[cfg(feature = "package-catalog")]
pub mod package_catalog;
/// Host-side `cordis.toml` permission policy, lockfile persistence, and hot-reload upgrade gate.
#[cfg(feature = "polyglot-routing")]
pub mod permissions_host;
/// Immutable plan construction and serialized Loader source schema.
pub mod plan;
/// Synchronous target-specific resolution and typed JSON preparation.
pub mod resolver;
/// Unified polyglot artifact detection and executor routing.
#[cfg(feature = "polyglot-routing")]
pub mod routing;

#[cfg(feature = "polyglot-routing")]
pub use backend::{
    ArtifactProbe, BackendCapabilities, BackendLoadError, BackendLoadRequest, BackendRegistry,
    BoxFuture, RuntimeBackend, SandboxLevel,
};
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
