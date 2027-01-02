//! DSH product host library supporting optional V8 and embedded Bun backends.

#[cfg(all(feature = "bun-catalog", not(target_os = "linux")))]
compile_error!("the embedded Bun Host requires Linux");

#[cfg(feature = "v8")]
pub use cordis_backend_v8::{
    DshPtyAddonSpec, V8ActorError, V8ActorExecutor, V8ActorPhase, V8ActorSnapshot, V8ActorTerminal,
    V8CompatibilityDomainId, V8CompatibilityDomainOptions, V8EnvironmentProfile, V8GuestConfig,
    V8LoaderBuiltinEntry, V8LoaderCatalogEntry, V8ManagedLoaderBridge, V8ModuleLoadObserver,
    V8PackageConfigSourceAdapter, V8PackageModulePlugin,
};

#[cfg(all(feature = "bun-catalog", target_os = "linux"))]
pub use cordis_backend_bun::bun_runtime::{BunRuntime, bun_ffi_boundary};

#[cfg(feature = "v8")]
pub mod dsh_pty;

#[cfg(all(test, feature = "v8"))]
mod mixed_package_plan;

#[cfg(any(feature = "v8", all(feature = "bun-catalog", target_os = "linux")))]
mod dsh_web;

#[cfg(any(feature = "v8", all(feature = "bun-catalog", target_os = "linux")))]
pub use dsh_web::{DshManagedPlan, DshWebComposition, DshWebRow};

#[cfg(all(test, not(miri)))]
#[path = "../../../tests/support/harness.rs"]
mod raw_test_harness;

#[cfg(all(test, not(miri)))]
pub(crate) mod test_harness {
    use std::sync::OnceLock;

    pub use super::raw_test_harness::*;

    fn warm_runtime_globals_once() {
        static GLOBALS_WARMED: OnceLock<()> = OnceLock::new();
        GLOBALS_WARMED.get_or_init(|| {
            let rt = super::raw_test_harness::aux_current_thread_runtime!();
            rt.block_on(async {
                #[cfg(feature = "v8")]
                {
                    let exec =
                        cordis_backend_v8::V8ActorExecutor::start().expect("start warmup V8 actor");
                    exec.shutdown().await.expect("shutdown warmup V8 actor");
                }
            });
        });
    }

    pub fn with_serialized_fd_guard<F>(test_name: &'static str, warmup: impl FnOnce(), run: F)
    where
        F: FnOnce(),
    {
        super::raw_test_harness::with_serialized_fd_guard(
            test_name,
            || {
                warmup();
                warm_runtime_globals_once();
            },
            run,
        );
    }
}
