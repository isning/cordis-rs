//! Unified plugin entrypoint trait ([`CordisPluginEntry`]), Wasm guest adapter
//! ([`WasmGuestPlugin`]), and single `export_plugin!(MyPlugin);` macro (`AP-23`).

use core::marker::PhantomData;
use std::sync::Arc;

use cordis_plugin_abi::bytes::AbiBytes;
use cordis_plugin_abi::v1::{AbiStatusCode, WireCodec};
use serde::de::DeserializeOwned;

use crate::BoxFuture;
use crate::config::PluginConfig;
use crate::context::Context;
use crate::error::{ConfigError, PluginError, PluginResult};
use crate::wasm_host::{
    WasmCloseReason, WasmContextResource, WasmExecutor, WasmPluginDescriptor, WasmPluginRuntime,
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
// Native `cdylib` (Stabby v3) entrypoint adapter
// ---------------------------------------------------------------------------

/// `stabby`-verified plugin entrypoint table returned by `cordis_stabby_plugin_entry_v1`.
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
    let permissions_json = if P::PERMISSIONS.is_empty() {
        String::new()
    } else {
        serde_json::to_string(P::PERMISSIONS).unwrap_or_default()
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
        permissions: AbiStr::from(permissions_json),
        locales: AbiStr::from(P::LOCALES.unwrap_or("")),
        flags,
    }
}

/// Runs [`CordisPluginEntry::prepare`] and [`CordisPluginEntry::apply`] over the
/// Stabby v3 ABI, returning an [`AbiFuture<()>`].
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

    extern "C" fn desc_trampoline<P: CordisPluginEntry>() -> AbiPluginDescriptor {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(
            stabby_plugin_descriptor::<P>,
        )) {
            Ok(desc) => desc,
            Err(payload) => {
                let msg = cordis_plugin_abi::future::normalize_and_drop_panic(payload);
                let _ = msg;
                AbiPluginDescriptor {
                    name: AbiStr::from_str_slice("<panicked>"),
                    version: AbiStr::from_str_slice("0.0.0"),
                    inject: stabby::vec::Vec::new(),
                    permissions: AbiStr::empty(),
                    locales: AbiStr::empty(),
                    flags: 0,
                }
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

/// Guest-side adapter turning any [`CordisPluginEntry`] into a Wasm Component
/// guest lifecycle controller backed by [`WasmPluginRuntime`] and [`WasmExecutor`].
pub struct WasmGuestPlugin<P: CordisPluginEntry> {
    runtime: Arc<WasmPluginRuntime>,
    last_config: crate::sync_lock::FastMutex<Option<(WireCodec, Vec<u8>)>>,
    _marker: PhantomData<fn() -> P>,
}

impl<P: CordisPluginEntry> Default for WasmGuestPlugin<P> {
    fn default() -> Self {
        Self::new()
    }
}

impl<P: CordisPluginEntry> WasmGuestPlugin<P> {
    /// Creates a new [`WasmGuestPlugin`] adapter.
    #[must_use]
    pub fn new() -> Self {
        Self {
            runtime: Arc::new(WasmPluginRuntime::new()),
            last_config: crate::sync_lock::FastMutex::new(None),
            _marker: PhantomData,
        }
    }

    /// Returns the plugin's [`WasmPluginDescriptor`].
    #[must_use]
    pub fn descriptor(&self) -> WasmPluginDescriptor {
        let permissions_json = if P::PERMISSIONS.is_empty() {
            String::new()
        } else {
            serde_json::to_string(P::PERMISSIONS).unwrap_or_default()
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
            locales: P::LOCALES.unwrap_or("").to_owned(),
        }
    }

    fn decode_and_prepare(
        config_codec: WireCodec,
        config_bytes: &[u8],
    ) -> PluginResult<P::Config>
    where
        P::Config: DeserializeOwned,
    {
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

    /// Initializes the guest plugin with `host_ctx`, wire `config_codec`, and `config_bytes`.
    pub fn init_with_codec(
        &self,
        host_ctx: WasmContextResource,
        config_codec: WireCodec,
        config_bytes: &[u8],
    ) -> PluginResult<()>
    where
        P::Config: DeserializeOwned,
    {
        let prepared = Self::decode_and_prepare(config_codec, config_bytes)?;
        *self.last_config.lock() = Some((config_codec, config_bytes.to_vec()));
        let ctx = Context::from_wasm(host_ctx, Arc::clone(&self.runtime));
        let exec = WasmExecutor::new();
        exec.block_on(P::apply(ctx, prepared))?
    }

    /// Initializes the guest plugin with `host_ctx` and JSON `config_json`.
    pub fn init(&self, host_ctx: WasmContextResource, config_json: &[u8]) -> PluginResult<()>
    where
        P::Config: DeserializeOwned,
    {
        self.init_with_codec(host_ctx, WireCodec::Json, config_json)
    }

    /// Rebuilds the guest's [`WasmPluginRuntime`] callback tables after
    /// hibernation Store re-instantiation (`#11`) with explicit `config_codec`.
    ///
    /// Decodes and validates the incoming configuration *before* resetting live
    /// runtime tables or overwriting `last_config` so invalid configs fail cleanly.
    pub fn rehydrate_with_codec(
        &self,
        host_ctx: WasmContextResource,
        config_codec: WireCodec,
        config_bytes: Option<&[u8]>,
    ) -> PluginResult<()>
    where
        P::Config: DeserializeOwned,
    {
        let (codec, stored) = match config_bytes {
            Some(bytes) => (config_codec, bytes.to_vec()),
            None => self
                .last_config
                .lock()
                .clone()
                .unwrap_or_else(|| (config_codec, Vec::new())),
        };
        let prepared = Self::decode_and_prepare(codec, &stored)?;
        *self.last_config.lock() = Some((codec, stored));
        self.runtime.reset_for_rehydrate();
        let ctx = Context::from_wasm(host_ctx, Arc::clone(&self.runtime));
        let exec = WasmExecutor::new();
        exec.block_on(P::apply(ctx, prepared))?
    }

    /// Rebuilds the guest's [`WasmPluginRuntime`] callback tables after
    /// hibernation Store re-instantiation (`#11`).
    pub fn rehydrate(
        &self,
        host_ctx: WasmContextResource,
        config_json: Option<&[u8]>,
    ) -> PluginResult<()>
    where
        P::Config: DeserializeOwned,
    {
        self.rehydrate_with_codec(host_ctx, WireCodec::Json, config_json)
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
    ) -> PluginResult<Option<(WireCodec, AbiBytes)>> {
        self.runtime
            .invoke_event(callback_id, event_name, codec, payload)
    }

    /// Drains cleanups in LIFO order and releases guest callback tables.
    pub fn dispose(&self, reason: WasmCloseReason) -> PluginResult<()> {
        self.runtime.dispose(reason)
    }
}

/// Unified single macro exporting a [`CordisPluginEntry`] for both native
/// `cdylib` (`cordis_stabby_plugin_entry_v1`) and `wasm32` (`WasmGuestPlugin`).
#[macro_export]
macro_rules! export_plugin {
    ($plugin:ty $(,)?) => {
        #[cfg(not(target_arch = "wasm32"))]
        const _: () = {
            use $crate::__private::cordis_plugin_abi::stabby_v1::stabby;

            #[stabby::export]
            pub extern "C" fn cordis_stabby_plugin_entry_v1(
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
