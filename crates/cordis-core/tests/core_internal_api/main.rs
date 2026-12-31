//! Consolidated integration test suite `core_internal_api`.

#![cfg(feature = "internal-api")]

#[path = "../../../../tests/support/harness.rs"]
pub(crate) mod harness;
#[path = "../common/mod.rs"]
pub(crate) mod common;

#[path = "../support/race_barrier.rs"]
pub(crate) mod race_barrier;

mod runtime_binding;
mod spawn_outcomes;
mod generation_races;
mod foreign_context_derivation_invariants;
mod mixin_store;
