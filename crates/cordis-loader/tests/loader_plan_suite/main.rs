//! Consolidated integration test suite `loader_plan_suite`.

#[path = "../../../../tests/support/harness.rs"]
pub(crate) mod harness;

mod handoff;
mod outcome;
mod plan;
mod realm_policy;
mod resolver;
mod shutdown;
mod source_schema_strict;
