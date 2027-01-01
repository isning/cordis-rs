//! Embedded Bun JavaScript/TypeScript runtime backend for Cordis.

pub mod backend;
#[cfg(target_os = "linux")]
pub mod embedded_bun;
/// Embedded Bun runtime host and package activation facade.
#[cfg(target_os = "linux")]
pub mod bun_runtime;

pub use backend::BunBackend;
#[cfg(target_os = "linux")]
pub use backend::LazyEmbeddedBunExecutor;
#[cfg(target_os = "linux")]
pub use bun_runtime::{BunRuntime, bun_ffi_boundary};

/// Embedded `bridge_bun.mjs` host bridge module.
pub const BRIDGE_BUN_MJS: &str = include_str!("bridge_bun.mjs");
/// Embedded `bun_dsh_environment.mjs` module.
pub const BUN_DSH_ENVIRONMENT_MJS: &str = include_str!("bun_dsh_environment.mjs");
/// Embedded `bun_dsh_loader.mjs` module.
pub const BUN_DSH_LOADER_MJS: &str = include_str!("bun_dsh_loader.mjs");
/// Embedded `bun_host_modules.mjs` module.
pub const BUN_HOST_MODULES_MJS: &str = include_str!("bun_host_modules.mjs");
/// Embedded `bun_node_types.mjs` module.
pub const BUN_NODE_TYPES_MJS: &str = include_str!("bun_node_types.mjs");
/// Embedded `bun_package_activation.mjs` module.
pub const BUN_PACKAGE_ACTIVATION_MJS: &str = include_str!("bun_package_activation.mjs");
/// Embedded `bun_timer_ownership.mjs` module.
pub const BUN_TIMER_OWNERSHIP_MJS: &str = include_str!("bun_timer_ownership.mjs");
/// Embedded `bun_worker_controller.mjs` module.
pub const BUN_WORKER_CONTROLLER_MJS: &str = include_str!("bun_worker_controller.mjs");
/// Embedded `bun_worker_entry.mjs` module.
pub const BUN_WORKER_ENTRY_MJS: &str = include_str!("bun_worker_entry.mjs");
/// Embedded `bun_worker_host.mjs` module.
pub const BUN_WORKER_HOST_MJS: &str = include_str!("bun_worker_host.mjs");
/// Embedded `bun_worker_runtime.mjs` module.
pub const BUN_WORKER_RUNTIME_MJS: &str = include_str!("bun_worker_runtime.mjs");

#[cfg(all(test, not(miri)))]
#[path = "../../../tests/support/harness.rs"]
pub(crate) mod test_harness;
