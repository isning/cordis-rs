//! Unified plugin entrypoint trait ([`CordisPluginEntry`]), Wasm guest adapter
//! ([`WasmGuestPlugin`]), and single `export_plugin!(MyPlugin);` macro (`AP-23`).

#[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
use core::marker::PhantomData;
#[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
use std::sync::Arc;

use cordis_plugin_abi::bytes::AbiBytes;
use cordis_plugin_abi::v1::AbiStatusCode;
#[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
use cordis_plugin_abi::v1::{BoundaryLimits, WireCodec};
use serde::de::DeserializeOwned;

use crate::BoxFuture;
use crate::config::PluginConfig;
use crate::context::Context;
#[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
use crate::error::PluginError;
use crate::error::{ConfigError, PluginResult};
#[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
use crate::wasm_host::{
    WasmCloseReason, WasmContextResource, WasmExecutor, WasmPluginDescriptor, WasmPluginRuntime,
    WasmPortableServiceEntry,
};

#[cfg(not(target_arch = "wasm32"))]
use cordis_plugin_abi::bytes::AbiStr;
#[cfg(not(target_arch = "wasm32"))]
use cordis_plugin_abi::future::AbiFuture;
#[cfg(not(target_arch = "wasm32"))]
use cordis_plugin_abi::stabby_v1::{
    ABI_FLAG_SAFE_UNLOAD, ABI_VERSION, AbiHostContext, AbiPluginDescriptor,
};
#[cfg(not(target_arch = "wasm32"))]
use cordis_plugin_abi::v1::{AbiError, AbiOutcome};

/// Single unified plugin entrypoint trait consumed by Static (`host-static`),
/// Stabby native `cdylib`, and Wasm Component exports (`AP-23`).
pub trait CordisPluginEntry: 'static {
    /// Plugin configuration type (defaults to `()`).
    type Config: PluginConfig;

    /// Canonical plugin identifier.
    const NAME: &'static str;
    /// Plugin SemVer version string.
    const VERSION: &'static str;
    /// Whether this plugin passed the zero-TLS-destructor safe-unload audit.
    const SAFE_UNLOAD: bool = false;
    /// Required injected service names.
    const INJECT: &'static [&'static str] = &[];
    /// Declared permission identifiers.
    const PERMISSIONS: &'static [&'static str] = &[];
    /// Optional relative locales directory path.
    const LOCALES: Option<&'static str> = None;

    /// Validates and prepares plugin configuration before activation.
    fn prepare(cfg: Self::Config) -> Result<Self::Config, ConfigError> {
        cfg.validate()?;
        Ok(cfg)
    }

    /// Activates the plugin on the provided [`Context`].
    fn apply(ctx: Context, cfg: Self::Config) -> BoxFuture<'static, PluginResult>;
}

// ---------------------------------------------------------------------------
// Native `cdylib` (Stabby v4) entrypoint adapter
// ---------------------------------------------------------------------------

/// `stabby`-verified plugin entrypoint table returned by `cordis_stabby_plugin_entry`.
#[cfg(not(target_arch = "wasm32"))]
pub use cordis_plugin_abi::stabby_v1::StabbyPluginEntry;

/// Builds an [`AbiPluginDescriptor`] from a [`CordisPluginEntry`] type.
#[cfg(not(target_arch = "wasm32"))]
#[must_use]
pub fn stabby_plugin_descriptor<P: CordisPluginEntry>() -> AbiPluginDescriptor {
    let mut inject = stabby::vec::Vec::new();
    for &dep in P::INJECT {
        inject.push(AbiStr::from(dep));
    }
    let permissions = if P::PERMISSIONS.is_empty() {
        stabby::option::Option::None()
    } else {
        let json = serde_json::to_string(P::PERMISSIONS)
            .expect("static permission slice JSON serialization is infallible");
        stabby::option::Option::Some(AbiStr::from(json))
    };
    let locales = match P::LOCALES {
        Some(loc) => stabby::option::Option::Some(AbiStr::from(loc)),
        None => stabby::option::Option::None(),
    };
    let flags = if P::SAFE_UNLOAD {
        ABI_FLAG_SAFE_UNLOAD
    } else {
        0
    };
    AbiPluginDescriptor {
        name: AbiStr::from(P::NAME),
        version: AbiStr::from(P::VERSION),
        inject,
        permissions,
        locales,
        flags,
    }
}

/// Runs [`CordisPluginEntry::prepare`] and [`CordisPluginEntry::apply`] over the
/// Stabby v4 ABI, returning an [`AbiFuture<()>`].
#[cfg(not(target_arch = "wasm32"))]
pub fn stabby_plugin_apply<P: CordisPluginEntry>(
    host: AbiHostContext,
    config_json: AbiBytes,
) -> AbiFuture<()>
where
    P::Config: DeserializeOwned,
{
    let cfg: P::Config = if config_json.is_empty() {
        match serde_json::from_str("null").or_else(|_| serde_json::from_str("{}")) {
            Ok(c) => c,
            Err(err) => {
                return AbiFuture::err(AbiError::invalid_arg(format!(
                    "failed to deserialize default config for `{}`: {err}",
                    P::NAME
                )));
            }
        }
    } else {
        match serde_json::from_slice(config_json.as_slice()) {
            Ok(c) => c,
            Err(err) => {
                return AbiFuture::err(AbiError::invalid_arg(format!(
                    "failed to deserialize config for `{}`: {err}",
                    P::NAME
                )));
            }
        }
    };

    let prepared = match P::prepare(cfg) {
        Ok(p) => p,
        Err(err) => {
            return AbiFuture::err(AbiError::invalid_arg(err.to_string()));
        }
    };

    let ctx = Context::from_stabby(host);
    AbiFuture::new(async move {
        match P::apply(ctx, prepared).await {
            Ok(()) => AbiOutcome::Ok(()),
            Err(err) => AbiOutcome::Err(err.to_abi_error()),
        }
    })
}

/// Constructs a [`StabbyPluginEntry`] for `P`, validating `requested_abi_version`.
#[cfg(not(target_arch = "wasm32"))]
pub fn make_stabby_entry<P: CordisPluginEntry>(
    requested_abi_version: u32,
) -> AbiOutcome<StabbyPluginEntry>
where
    P::Config: DeserializeOwned,
{
    if requested_abi_version != ABI_VERSION {
        return AbiOutcome::Err(AbiError::new(
            AbiStatusCode::AbiMismatch,
            "cordis/abi-mismatch",
            format!(
                "plugin `{}` implements ABI v{ABI_VERSION}, host requested v{requested_abi_version}",
                P::NAME
            ),
        ));
    }

    extern "C" fn desc_trampoline<P: CordisPluginEntry>() -> AbiOutcome<AbiPluginDescriptor> {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(stabby_plugin_descriptor::<P>))
        {
            Ok(desc) => AbiOutcome::Ok(desc),
            Err(payload) => {
                let msg = cordis_plugin_abi::future::normalize_and_drop_panic(payload);
                AbiOutcome::Err(AbiError::plugin_panicked(msg))
            }
        }
    }

    extern "C" fn apply_trampoline<P: CordisPluginEntry>(
        host: AbiHostContext,
        config_json: AbiBytes,
    ) -> AbiFuture<()>
    where
        P::Config: DeserializeOwned,
    {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            stabby_plugin_apply::<P>(host, config_json)
        })) {
            Ok(fut) => fut,
            Err(payload) => {
                let msg = cordis_plugin_abi::future::normalize_and_drop_panic(payload);
                AbiFuture::panicked(msg)
            }
        }
    }

    AbiOutcome::Ok(StabbyPluginEntry {
        abi_version: ABI_VERSION,
        descriptor: desc_trampoline::<P>,
        apply: apply_trampoline::<P>,
    })
}

// ---------------------------------------------------------------------------
// Wasm Component guest adapter (target-agnostic so testable natively too)
// ---------------------------------------------------------------------------

#[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GuestLifecycleState {
    Uninitialized,
    Active,
    Disposed,
}

/// Guest-side adapter turning any [`CordisPluginEntry`] into a Wasm Component
/// guest lifecycle controller (`cordis:plugin@0.4.0`) backed by
/// [`WasmPluginRuntime`] and [`WasmExecutor`].
#[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
pub struct WasmGuestPlugin<P: CordisPluginEntry> {
    runtime: Arc<WasmPluginRuntime>,
    lifecycle: crate::sync_lock::FastMutex<GuestLifecycleState>,
    _marker: PhantomData<fn() -> P>,
}

#[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
impl<P: CordisPluginEntry> Default for WasmGuestPlugin<P> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
impl<P: CordisPluginEntry> WasmGuestPlugin<P> {
    /// Creates a new [`WasmGuestPlugin`] adapter.
    #[must_use]
    pub fn new() -> Self {
        Self {
            runtime: Arc::new(WasmPluginRuntime::new()),
            lifecycle: crate::sync_lock::FastMutex::new(GuestLifecycleState::Uninitialized),
            _marker: PhantomData,
        }
    }

    /// Returns the plugin's [`WasmPluginDescriptor`].
    #[must_use]
    pub fn descriptor(&self) -> WasmPluginDescriptor {
        let permissions_json = if P::PERMISSIONS.is_empty() {
            None
        } else {
            Some(
                serde_json::to_string(P::PERMISSIONS)
                    .expect("static permission slice JSON serialization is infallible"),
            )
        };
        WasmPluginDescriptor {
            id: P::NAME.to_owned(),
            name: P::NAME.to_owned(),
            version: P::VERSION.to_owned(),
            codecs: vec![
                WireCodec::Rkyv,
                WireCodec::Postcard,
                WireCodec::Cbor,
                WireCodec::Json,
            ],
            inject: P::INJECT.iter().map(|s| (*s).to_owned()).collect(),
            permissions_json,
            locales: P::LOCALES.map(str::to_owned),
        }
    }

    fn decode_and_prepare(config_codec: WireCodec, config_bytes: &[u8]) -> PluginResult<P::Config>
    where
        P::Config: DeserializeOwned,
    {
        if config_bytes.len() > BoundaryLimits::DEFAULT.max_payload_bytes {
            return Err(PluginError::with_status(
                AbiStatusCode::QuotaExceeded,
                format!(
                    "config payload size {} exceeds max_payload_bytes ({})",
                    config_bytes.len(),
                    BoundaryLimits::DEFAULT.max_payload_bytes
                ),
            ));
        }
        if config_codec == WireCodec::Rkyv {
            return Err(PluginError::with_status(
                AbiStatusCode::CodecUnsupported,
                "rkyv config deserialization is not supported for serde PluginConfig",
            ));
        }
        let cfg: P::Config = if config_bytes.is_empty() {
            serde_json::from_str("null")
                .or_else(|_| serde_json::from_str("{}"))
                .map_err(|e| {
                    PluginError::with_status(
                        AbiStatusCode::InvalidArg,
                        format!("failed to deserialize default config: {e}"),
                    )
                })?
        } else {
            crate::portable_codec::decode_serde_config(config_codec, config_bytes)?
        };
        P::prepare(cfg)
            .map_err(|e| PluginError::with_status(AbiStatusCode::InvalidArg, e.to_string()))
    }

    /// Activates the guest plugin with `host_ctx`, wire `config_codec`, and
    /// `config_bytes` (`guest.activate`).
    ///
    /// Commits the `Active` state only after `P::apply` completes without error;
    /// on failure, drains any partial runtime state and remains `Uninitialized`.
    pub fn init(
        &self,
        host_ctx: WasmContextResource,
        config_codec: WireCodec,
        config_bytes: &[u8],
    ) -> PluginResult<()>
    where
        P::Config: DeserializeOwned,
    {
        match *self.lifecycle.lock() {
            GuestLifecycleState::Active => {
                return Err(PluginError::with_status(
                    AbiStatusCode::InvalidArg,
                    "Wasm guest plugin is already active",
                ));
            }
            GuestLifecycleState::Disposed => {
                return Err(PluginError::with_status(
                    AbiStatusCode::Unavailable,
                    "Wasm guest plugin has been disposed",
                ));
            }
            GuestLifecycleState::Uninitialized => {}
        }
        let prepared = Self::decode_and_prepare(config_codec, config_bytes)?;
        let ctx = Context::from_wasm(host_ctx, Arc::clone(&self.runtime));
        let exec = WasmExecutor::new();
        match exec.block_on(P::apply(ctx, prepared)) {
            Ok(Ok(())) => {
                *self.lifecycle.lock() = GuestLifecycleState::Active;
                Ok(())
            }
            Ok(Err(err)) | Err(err) => {
                let _ = self.runtime.reset_for_rehydrate();
                Err(err)
            }
        }
    }

    /// Rebuilds the guest's [`WasmPluginRuntime`] callback tables after
    /// hibernation Store re-instantiation (`guest.rehydrate`).
    ///
    /// Decodes and validates the incoming configuration *before* resetting live
    /// runtime tables so invalid configurations fail cleanly without clobbering
    /// active guest state.
    pub fn rehydrate(
        &self,
        host_ctx: WasmContextResource,
        config_codec: WireCodec,
        config_bytes: &[u8],
    ) -> PluginResult<()>
    where
        P::Config: DeserializeOwned,
    {
        if *self.lifecycle.lock() == GuestLifecycleState::Disposed {
            return Err(PluginError::with_status(
                AbiStatusCode::Unavailable,
                "cannot rehydrate a disposed Wasm guest plugin",
            ));
        }
        let prepared = Self::decode_and_prepare(config_codec, config_bytes)?;
        self.runtime.reset_for_rehydrate()?;
        let ctx = Context::from_wasm(host_ctx, Arc::clone(&self.runtime));
        let exec = WasmExecutor::new();
        match exec.block_on(P::apply(ctx, prepared)) {
            Ok(Ok(())) => {
                *self.lifecycle.lock() = GuestLifecycleState::Active;
                Ok(())
            }
            Ok(Err(err)) | Err(err) => {
                *self.lifecycle.lock() = GuestLifecycleState::Uninitialized;
                let _ = self.runtime.reset_for_rehydrate();
                Err(err)
            }
        }
    }

    /// Dispatches an inbound `guest.invoke-service` call.
    pub fn invoke_service(
        &self,
        callback_id: u32,
        method: String,
        codec: WireCodec,
        payload: AbiBytes,
    ) -> PluginResult<AbiBytes> {
        self.runtime
            .invoke_service(callback_id, method, codec, payload)
    }

    /// Dispatches an inbound `guest.invoke-event` call.
    pub fn invoke_event(
        &self,
        callback_id: u32,
        event_name: String,
        codec: WireCodec,
        payload: AbiBytes,
        origin_tag: Option<u64>,
    ) -> PluginResult<Option<(WireCodec, AbiBytes)>> {
        self.runtime
            .invoke_event(callback_id, event_name, codec, payload, origin_tag)
    }

    /// Dispatches an inbound `guest.on-portable-service-change` notification.
    pub fn on_portable_service_change(
        &self,
        callback_id: u32,
        service_name: String,
        entry: Option<WasmPortableServiceEntry>,
    ) -> PluginResult<()> {
        self.runtime
            .on_portable_service_change(callback_id, service_name, entry)
    }

    /// Drains cleanups in LIFO order, aggregates teardown failures, and marks
    /// this guest controller disposed.
    pub fn dispose(&self, reason: WasmCloseReason) -> PluginResult<()> {
        *self.lifecycle.lock() = GuestLifecycleState::Disposed;
        self.runtime.dispose(reason)
    }
}

/// Unified single macro exporting a [`CordisPluginEntry`] for both native
/// `cdylib` (`cordis_stabby_plugin_entry` + `cordis_stabby_plugin_entry_type_report`)
/// and `wasm32` (`WasmGuestPlugin`).
#[macro_export]
macro_rules! export_plugin {
    ($plugin:ty $(,)?) => {
        #[cfg(not(target_arch = "wasm32"))]
        const _: () = {
            #[unsafe(no_mangle)]
            pub extern "C" fn cordis_stabby_plugin_entry_type_report()
            -> &'static $crate::__private::cordis_plugin_abi::stabby_v1::stabby::abi::report::TypeReport
            {
                <$crate::__private::cordis_plugin_abi::stabby_v1::PluginEntryFn as $crate::__private::cordis_plugin_abi::stabby_v1::stabby::IStable>::REPORT
            }

            #[unsafe(no_mangle)]
            pub extern "C" fn cordis_stabby_plugin_entry(
                abi_version: u32,
            ) -> $crate::__private::cordis_plugin_abi::v1::AbiOutcome<
                $crate::entry::StabbyPluginEntry,
            > {
                $crate::entry::make_stabby_entry::<$plugin>(abi_version)
            }
        };

        #[cfg(target_arch = "wasm32")]
        $crate::export_wasm_component_guest!($plugin);
    };
}
