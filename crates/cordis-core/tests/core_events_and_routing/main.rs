//! Consolidated integration test suite `core_events_and_routing`.

#[path = "../common/mod.rs"]
pub(crate) mod common;
#[path = "../../../../tests/support/harness.rs"]
pub(crate) mod harness;

mod event_dispatch;
mod event_dual_dispatch;
mod event_early_return;
mod event_occurrences;
mod event_roles;
mod event_waterfall;
mod event_waterfall_uncalled_chain;
