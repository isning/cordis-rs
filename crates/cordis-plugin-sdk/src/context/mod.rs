//! Unified plugin [`Context`], [`CordisService`], [`ServicePublicationHandle`],
//! [`ServiceRealmHandle`], [`ScopeHandle`], and target-gated [`TaskHandle`].
//!
//! Works identically across:
//! - Static in-process plugins (`host-static` feature, non-`wasm32`)
//! - Native dynamic `cdylib` plugins (`stabby` v4 ABI, non-`wasm32`)
//! - Wasm Component plugins (`cordis:plugin@0.4.0` resource-based `WasmHostOps`)

use std::sync::Arc;
use std::sync::atomic::AtomicU64;

#[cfg(not(target_arch = "wasm32"))]
use cordis_plugin_abi::stabby_v1::AbiHostContext;
use cordis_plugin_abi::v1::{CodecMask, ContractFingerprint};

use crate::portable_codec::{PortableDispatch, PortableTransport};
#[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
use crate::wasm_host::{WasmContextResource, WasmPluginRuntime};

pub mod caller_tls;
mod handles;
mod native_abi;
#[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
mod static_core;
#[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
mod wasm_host;
#[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
mod wit_guest;

use handles::{
    DynamicServiceBackend, EventSubscriptionBackend, PublicationBackend, PublicationSlotState,
    RealmBackend, ScopeBackend, WireReplyHandler,
};
pub use handles::{
    DynamicServiceHandle, EventSubscription, PortableNext, ScopeHandle, ServicePublicationHandle,
    ServiceRealmHandle, TaskHandle,
};
#[cfg(not(target_arch = "wasm32"))]
use handles::{TaskCancel, listener_options_to_abi_flags, routing_to_stabby_target_scope};
#[cfg(not(target_arch = "wasm32"))]
use native_abi::unpublish_stabby_service;
#[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
use static_core::{
    StaticBridgePortableTransport, StaticPublicationSlot, build_static_provide_request,
    provide_static_slot,
};
#[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
use wasm_host::{
    listener_options_to_wasm_flags, publish_wasm_service, routing_to_wasm_target_scope,
};

// ---------------------------------------------------------------------------
// CordisService trait
// ---------------------------------------------------------------------------

/// Service contract implemented by facades generated via `#[cordis_service]`.
pub trait CordisService: Send + Sync + 'static {
    /// Canonical Cordis service name.
    const SERVICE_NAME: &'static str;

    /// Deterministic structural schema fingerprint.
    const CONTRACT_FINGERPRINT: ContractFingerprint;

    /// Supported portable wire codecs for cross-boundary calls.
    const PORTABLE_CODECS: CodecMask = CodecMask::ALL;

    /// Constructs a client facade backed by a [`PortableTransport`] (for
    /// `#[cordis_service(portable)]` traits).
    fn from_portable(_transport: Arc<dyn PortableTransport>) -> Option<Arc<Self>> {
        None
    }

    /// Returns a portable dispatcher if this service supports portable calls.
    fn as_portable_dispatch(&self) -> Option<&dyn PortableDispatch> {
        None
    }
}

// ---------------------------------------------------------------------------
// Unified Context
// ---------------------------------------------------------------------------

enum ContextBackend {
    #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
    Static(cordis_core::Context),
    #[cfg(not(target_arch = "wasm32"))]
    Stabby(AbiHostContext),
    #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
    Wasm {
        resource: WasmContextResource,
        runtime: Arc<WasmPluginRuntime>,
    },
}

impl Clone for ContextBackend {
    fn clone(&self) -> Self {
        match self {
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            Self::Static(c) => Self::Static(c.clone()),
            #[cfg(not(target_arch = "wasm32"))]
            Self::Stabby(h) => Self::Stabby(h.clone()),
            #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
            Self::Wasm { resource, runtime } => Self::Wasm {
                resource: resource.clone(),
                runtime: Arc::clone(runtime),
            },
        }
    }
}

/// Unified Cordis plugin execution context.
///
/// Provides services, typed events, lifecycle effects, background tasks,
/// service realms, event scopes, credit-flow-controlled streams, permissions,
/// container directories, and structured logging across Static, Stabby `cdylib`,
/// and Wasm Component targets.
#[derive(Clone)]
pub struct Context {
    backend: ContextBackend,
    container_dirs: Option<Arc<crate::permissions::ContainerDirs>>,
}

struct ContextCallerPermissionCheck(Context);

impl crate::permissions::CallerPermissionCheck for ContextCallerPermissionCheck {
    fn has_permission(&self, _caller_plugin_id: &str, permission_id: &str) -> bool {
        self.0.caller_has_permission_backend_only(permission_id)
    }
}

static ORIGIN_TAG_SEQ: AtomicU64 = AtomicU64::new(1);
