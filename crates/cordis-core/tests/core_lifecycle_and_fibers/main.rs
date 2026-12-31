//! Consolidated integration test suite `core_lifecycle_and_fibers`.

#[path = "../common/mod.rs"]
pub(crate) mod common;
#[path = "../../../../tests/support/harness.rs"]
pub(crate) mod harness;
#[path = "../support/race_barrier.rs"]
pub(crate) mod race_barrier;

mod effects;
mod era_input_drop_terminal;
mod era_raced_publication;
mod era_replacement;
mod era_unwind_and_recheck;
mod fiber_id;
mod generation_ownership;
mod held_caller_completion;
mod idle_origin_runtime;
mod lifecycle_barriers;
mod lifecycle_v3;
mod manual_dispose;
mod owner_panic_barriers;
mod race_barrier_harness;
mod realms;
mod residency;
mod settle_guard;
mod spawn;
mod update_control;
mod wait_state_publication_tie;
mod wait_state_waker_panic;
