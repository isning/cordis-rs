//! Consolidated integration test suite `timer_suite`.

#[path = "../../../../tests/support/harness.rs"]
pub(crate) mod harness;

mod compile_fail_ui;
mod generation_ownership;
mod sleep_interval;
mod sleep_registration;
mod timeout;
