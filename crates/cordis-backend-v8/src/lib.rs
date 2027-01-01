//! V8 JavaScript compatibility backend for `cordis-rs`.
//!
//! Default features pull in only `deno_core`, `deno_error`, and `sourcemap`
//! (no `deno_runtime`, `deno_node`, `deno_fetch`, or `swc_*` graph).
//! Enable `node-compat` for the full Node.js / Web compatibility runtime.

use cordis_core::__internal::PortableCapabilityError;
use cordis_core::event::DispatchError;
use cordis_core::service::{
    PortableFailureReceipt, PortableServiceEndpoint, PortableServiceError,
    PortableServiceFailure, PortableServiceFuture, PortableServiceRef,
    ServiceName, ValuePacket,
};
use cordis_foreign::{PortableEventDispatchError, PortableWaterfallSuspensionError};
use cordis_js_wire::*;

pub use cordis_js_wire::{MAX_JS_FS_BYTES, MAX_JS_MANIFEST_BYTES};
use cordis_loader::{
    ArtifactProbe, BackendCapabilities, BackendLoadError, BackendLoadRequest, BoxFuture,
    RuntimeBackend, SandboxLevel,
};
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// JavaScript package sandbox configuration and permission enforcement.
pub mod permissions;

mod v8_host;
pub use v8_host::*;

/// `RuntimeBackend` adapter for the V8 JavaScript compatibility host.
#[derive(Clone, Debug, Default)]
pub struct V8Backend;

impl V8Backend {
    /// Construct a new V8 backend adapter.
    pub fn new() -> Self {
        Self
    }
}

impl RuntimeBackend for V8Backend {
    fn backend_id(&self) -> &'static str {
        "v8"
    }

    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities {
            sandboxing: SandboxLevel::JsIsolated,
            requires_staged_lease: false,
        }
    }

    fn supports_bundle_target(&self, target: &str, abi: &str) -> bool {
        matches!(target, "js" | "javascript" | "v8") && matches!(abi, "esm" | "cjs" | "js-exact")
    }

    fn matches(&self, probe: &ArtifactProbe<'_>) -> bool {
        if let Some((target, abi)) = probe.target_abi {
            return self.supports_bundle_target(target, abi);
        }
        matches!(probe.extension, Some("js" | "mjs" | "cjs"))
    }

    fn prepare<'a>(
        &'a self,
        req: BackendLoadRequest<'a>,
    ) -> BoxFuture<'a, Result<cordis_core::PreparedPlugin, BackendLoadError>> {
        Box::pin(async move {
            let Some(path) = req.display_path else {
                return Err(BackendLoadError::InvalidArtifact {
                    backend: self.backend_id(),
                    detail: format!(
                        "missing display path for JS plugin `{}`",
                        req.logical_key
                    ),
                });
            };
            if let Some((target, abi)) = req.target_abi
                && !self.supports_bundle_target(target, abi)
            {
                return Err(BackendLoadError::AbiMismatch {
                    backend: self.backend_id(),
                    detail: format!("unsupported bundle target ({target}, {abi})"),
                });
            }
            Err(BackendLoadError::InvalidArtifact {
                backend: self.backend_id(),
                detail: format!(
                    "dynamic V8 backend preparation requires an active V8 compatibility domain for `{}`",
                    path.display()
                ),
            })
        })
    }

    fn reclaim_idle(&self, _min_idle: Duration) -> BoxFuture<'_, usize> {
        Box::pin(async { 0 })
    }
}

#[cfg(all(test, not(miri)))]
#[path = "../../../tests/support/harness.rs"]
mod raw_test_harness;

#[cfg(all(test, not(miri)))]
pub(crate) mod test_harness {
    use std::sync::OnceLock;

    pub use super::raw_test_harness::*;

    #[cfg(feature = "node-compat")]
    macro_rules! cordis_local_v8_test {
        (
            $(
                $(#[$meta:meta])*
                $vis:vis async fn $name:ident() $body:block
            )+
        ) => {
            $(
                $(#[$meta])*
                #[test]
                $vis fn $name() {
                    let timeout = harness::resolve_watchdog_timeout(
                        harness::DEFAULT_WATCHDOG_TIMEOUT_MS,
                    );
                    harness::with_serialized_fd_guard(
                        stringify!($name),
                        || {
                            let rt = harness::aux_current_thread_runtime!();
                            rt.block_on(async {});
                            drop(rt);
                        },
                        || {
                            harness::run_watched_pass(
                                stringify!($name),
                                "current_thread",
                                timeout,
                                move || {
                                    let rt = crate::v8_host::actor::ActorRuntime::new(
                                        harness::aux_current_thread_runtime!(),
                                    );
                                    rt.block_on(async move $body);
                                    drop(rt);
                                },
                            );
                        },
                    );
                }
            )+
        };
    }

    #[cfg(feature = "node-compat")]
    pub(crate) use cordis_local_v8_test;

    fn warm_runtime_globals_once() {
        static GLOBALS_WARMED: OnceLock<()> = OnceLock::new();
        GLOBALS_WARMED.get_or_init(|| {
            let rt = super::raw_test_harness::aux_current_thread_runtime!();
            rt.block_on(async {
        {
            let exec = crate::V8ActorExecutor::start().expect("start warmup V8 actor");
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
