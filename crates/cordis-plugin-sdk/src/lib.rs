//! Cordis Plugin SDK (`cordis-plugin-sdk`).
//!
//! Provides a unified, target-clean plugin authoring experience across:
//! - Static in-process Rust plugins (`host-static` feature on non-`wasm32`)
//! - Native dynamic `cdylib` plugins (`stabby` v4 ABI on non-`wasm32`)
//! - Wasm Component plugins (`cordis:plugin@0.4.0` on `wasm32`, zero `tokio` /
//!   `cordis-core` / `parking_lot`)

#![deny(unsafe_op_in_unsafe_fn)]

use core::future::Future;
use core::pin::Pin;

pub mod config;
pub mod context;
pub mod entry;
pub mod error;
pub mod event;
pub mod ffi_transfer;
pub mod permissions;
pub mod portable_codec;
pub mod portable_value;
pub mod stream;
#[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
pub mod wasm_host;
#[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
pub mod wit_guest;

/// Heap-allocated `Send` future type alias used across SDK traits and macros.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

// ---------------------------------------------------------------------------
// Top-level re-exports
// ---------------------------------------------------------------------------

pub use config::{JsonSchemaType, PluginConfig};
pub use context::{
    Context, CordisService, DynamicServiceHandle, EventSubscription, PortableNext, ScopeHandle,
    ServicePublicationHandle, ServiceRealmHandle, TaskHandle,
};
pub use entry::CordisPluginEntry;
#[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
pub use entry::WasmGuestPlugin;
pub use error::{ConfigError, EventError, PluginError, PluginResult, ServiceError};
pub use event::{Event, ListenerOptions, QueryOutcome, Routing, select_event_codec};
pub use ffi_transfer::{AbiSlice, AbiStreamRxHandle, CordisFfiTransfer, ServiceReturn};
pub use permissions::{
    CallerContext, ContainerDirKind, ContainerDirs, PermissionDefinition, PermissionEntitlements,
    PermissionId, PermissionLevel, PermissionRequirement, ScopedTlsFuture,
    current_caller_has_permission, current_caller_plugin_id, current_container_dirs,
    ensure_caller_has_permission, validate_custom_permission_id, validate_plugin_id,
    validate_relative_locales_path, with_caller_context, with_container_dirs,
};
pub use portable_codec::{
    AbiBytesWriter, AlignedBytes, PortableDispatch, PortableRkyvSerializer, PortableTransport,
    PortableTransportExt, WireResult, decode_archived, decode_portable, decode_serde_portable,
    encode_portable, encode_serde_portable,
};
pub use stream::{CordisStreamRx, CordisStreamTx, DisarmEffectOnDrop};
#[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
pub use wasm_host::{
    MAX_WASM_GUEST_CALLBACKS, OpaqueSlotLease, TypedHandleSlab, WasmCloseReason,
    WasmContextResource, WasmEventRole, WasmExecutor, WasmHostOps, WasmListenerFlags,
    WasmPluginDescriptor, WasmPluginRuntime, WasmPortableServiceEntry, WasmRegistrationOps,
    WasmRegistrationResource, WasmScopeResource, WasmServiceRealmResource, WasmStreamRxOps,
    WasmStreamRxResource, WasmStreamTxOps, WasmStreamTxResource,
};

#[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
pub use event::{
    Listener, Next, around, mapper, mapper_sync, observer, observer_sync, responder, responder_sync,
};

#[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
pub use stream::NativeBoundedQueue;

pub use cordis_plugin_abi::bytes::{ABI_BYTES_ALIGN, AbiBytes, AbiStr, ArchivedView};
pub use cordis_plugin_abi::v1::{
    AbiContainerDirKind, AbiError, AbiHandleKind, AbiOutcome, AbiStatusCode, BoundaryLimits,
    CodecMask, ContractFingerprint, LogLevel, WireCodec,
};

pub use cordis_plugin_macros::{
    PluginConfig, PortableValue as PortableValueDerive, cordis_data, cordis_plugin,
    cordis_require_permission, cordis_service,
};
pub use portable_value::{
    ArchivedAlignedBytes, CordisSchemaHash, PortableArrayWire, PortableValue, PortableValueCodec,
    access_archived_aligned_bytes,
};

// ---------------------------------------------------------------------------
// Private macro support (`if_host_static!` & re-exports)
// ---------------------------------------------------------------------------

/// Internal helper macro gating `host-static` code cleanly from proc-macros
/// without leaking feature names into user crates.
#[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
#[doc(hidden)]
#[macro_export]
macro_rules! __cordis_if_host_static {
    ($($tt:tt)*) => {
        $($tt)*
    };
}

/// No-op expansion of `__cordis_if_host_static!` when `host-static` is disabled
/// or targeting `wasm32`.
#[cfg(not(all(feature = "host-static", not(target_arch = "wasm32"))))]
#[doc(hidden)]
#[macro_export]
macro_rules! __cordis_if_host_static {
    ($($tt:tt)*) => {};
}

#[doc(hidden)]
pub mod __private {
    pub use crate::__cordis_if_host_static as if_host_static;
    pub use crate::permissions::with_optional_context_caller;
    pub use crate::portable_codec::{
        PortableReturnDecoder, PortableReturnDecoderFallback, PortableReturnEncoder,
        PortableReturnEncoderFallback, SerdeReturnDecoder, SerdeReturnDecoderFallback,
        SerdeReturnEncoder, SerdeReturnEncoderFallback,
    };
    #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
    pub use cordis_core;
    pub use cordis_plugin_abi;
    #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
    pub use parking_lot;
    pub use rkyv;
    pub use serde;
    pub use serde_json;

    /// Const-generic serde adapter for `Option<[T; N]>` of any array length `N`.
    pub mod serde_option_array {
        use core::fmt;
        use core::marker::PhantomData;

        use serde::de::{Deserializer, Visitor};
        use serde::ser::Serializer;
        use serde::{Deserialize, Serialize};

        struct ArrayWrapper<T, const N: usize>([T; N]);

        impl<T: Serialize, const N: usize> Serialize for ArrayWrapper<T, N> {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                super::serde_array::serialize(&self.0, serializer)
            }
        }

        impl<'de, T: Deserialize<'de>, const N: usize> Deserialize<'de> for ArrayWrapper<T, N> {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                super::serde_array::deserialize(deserializer).map(Self)
            }
        }

        pub fn serialize<S, T, const N: usize>(
            opt: &Option<[T; N]>,
            serializer: S,
        ) -> Result<S::Ok, S::Error>
        where
            S: Serializer,
            T: Serialize,
        {
            struct RefWrapper<'a, T, const N: usize>(&'a [T; N]);
            impl<T: Serialize, const N: usize> Serialize for RefWrapper<'_, T, N> {
                fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                    super::serde_array::serialize(self.0, serializer)
                }
            }
            match opt {
                Some(arr) => serializer.serialize_some(&RefWrapper(arr)),
                None => serializer.serialize_none(),
            }
        }

        pub fn deserialize<'de, D, T, const N: usize>(
            deserializer: D,
        ) -> Result<Option<[T; N]>, D::Error>
        where
            D: Deserializer<'de>,
            T: Deserialize<'de>,
        {
            struct OptVisitor<T, const N: usize>(PhantomData<T>);
            impl<'de, T: Deserialize<'de>, const N: usize> Visitor<'de> for OptVisitor<T, N> {
                type Value = Option<[T; N]>;
                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    write!(f, "an optional array of length {N}")
                }
                fn visit_none<E>(self) -> Result<Self::Value, E> {
                    Ok(None)
                }
                fn visit_unit<E>(self) -> Result<Self::Value, E> {
                    Ok(None)
                }
                fn visit_some<D2: Deserializer<'de>>(
                    self,
                    deserializer: D2,
                ) -> Result<Self::Value, D2::Error> {
                    ArrayWrapper::<T, N>::deserialize(deserializer).map(|w| Some(w.0))
                }
            }
            deserializer.deserialize_option(OptVisitor(PhantomData))
        }
    }

    /// Const-generic serde adapter for fixed-size arrays `[T; N]` of any length
    /// (including `N > 32` such as `[u8; 64]`).
    pub mod serde_array {
        use core::fmt;
        use core::marker::PhantomData;

        use serde::de::{self, SeqAccess, Visitor};
        use serde::ser::SerializeTuple;
        use serde::{Deserialize, Deserializer, Serialize, Serializer};

        pub fn serialize<S, T, const N: usize>(
            arr: &[T; N],
            serializer: S,
        ) -> Result<S::Ok, S::Error>
        where
            S: Serializer,
            T: Serialize,
        {
            let mut tup = serializer.serialize_tuple(N)?;
            for elem in arr {
                tup.serialize_element(elem)?;
            }
            tup.end()
        }

        pub fn deserialize<'de, D, T, const N: usize>(deserializer: D) -> Result<[T; N], D::Error>
        where
            D: Deserializer<'de>,
            T: Deserialize<'de>,
        {
            struct ArrayVisitor<T, const N: usize>(PhantomData<T>);

            impl<'de, T: Deserialize<'de>, const N: usize> Visitor<'de> for ArrayVisitor<T, N> {
                type Value = [T; N];

                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    write!(f, "an array of length {N}")
                }

                fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                    let mut vec = Vec::with_capacity(N);
                    for idx in 0..N {
                        let elem = seq
                            .next_element()?
                            .ok_or_else(|| de::Error::invalid_length(idx, &self))?;
                        vec.push(elem);
                    }
                    vec.try_into()
                        .map_err(|_| de::Error::custom(format!("expected array of length {N}")))
                }
            }

            deserializer.deserialize_tuple(N, ArrayVisitor::<T, N>(PhantomData))
        }
    }

    /// Autoref-specialized config acquisition helper for `#[cordis_plugin]`'s
    /// `host-static` `cordis_core::Plugin` adapter: clones when `T: Clone`, or
    /// takes once when `T: !Clone` without breaking Cargo feature unification.
    #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
    pub struct StaticConfigCloner<T>(core::marker::PhantomData<T>);

    #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
    impl<T> StaticConfigCloner<T> {
        #[inline]
        pub const fn new() -> Self {
            Self(core::marker::PhantomData)
        }
    }

    #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
    impl<T> Default for StaticConfigCloner<T> {
        fn default() -> Self {
            Self::new()
        }
    }

    #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
    impl<T: Clone> StaticConfigCloner<T> {
        #[inline]
        pub fn acquire(&self, cell: &parking_lot::Mutex<Option<T>>) -> crate::PluginResult<T> {
            cell.lock().as_ref().cloned().ok_or_else(|| {
                crate::PluginError::with_status(
                    cordis_plugin_abi::v1::AbiStatusCode::Unavailable,
                    "plugin config is no longer available",
                )
            })
        }
    }

    #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
    pub trait StaticConfigFallback<T> {
        fn acquire(&self, cell: &parking_lot::Mutex<Option<T>>) -> crate::PluginResult<T>;
    }

    #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
    impl<T> StaticConfigFallback<T> for StaticConfigCloner<T> {
        #[inline]
        fn acquire(&self, cell: &parking_lot::Mutex<Option<T>>) -> crate::PluginResult<T> {
            cell.lock().take().ok_or_else(|| {
                crate::PluginError::with_status(
                    cordis_plugin_abi::v1::AbiStatusCode::Unavailable,
                    "non-Clone plugin config can only be applied once; derive `Clone` on your config type to support static Fiber restarts",
                )
            })
        }
    }
}

/// Convenient prelude for plugin authors.
pub mod prelude {
    pub use crate::{
        AbiBytes, AbiSlice, AbiStr, AlignedBytes, ArchivedView, BoxFuture, CodecMask, ConfigError,
        Context, ContractFingerprint, CordisFfiTransfer, CordisPluginEntry, CordisService,
        CordisStreamRx, CordisStreamTx, Event, EventError, JsonSchemaType, ListenerOptions,
        LogLevel, PluginConfig, PluginError, PluginResult, PortableNext, QueryOutcome, Routing,
        ScopeHandle, ServiceError, ServicePublicationHandle, ServiceRealmHandle, ServiceReturn,
        TaskHandle, WireCodec, cordis_data, cordis_plugin, cordis_require_permission,
        cordis_service, decode_serde_portable, encode_serde_portable, export_plugin,
    };

    #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
    pub use crate::{
        Listener, Next, around, mapper, mapper_sync, observer, observer_sync, responder,
        responder_sync,
    };
}

#[cfg(test)]
mod tests;

/// Internal mutex abstraction: uses `parking_lot::Mutex` when compiled with
/// `host-static` on non-wasm32 targets, and falls back to `std::sync::Mutex`
/// (with poison recovery) in minimal `--no-default-features` / `wasm32` builds
/// where `parking_lot` is intentionally excluded from the dependency graph.
pub(crate) mod sync_lock {
    #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
    pub(crate) use parking_lot::Mutex as FastMutex;

    #[cfg(not(all(feature = "host-static", not(target_arch = "wasm32"))))]
    #[derive(Debug, Default)]
    pub(crate) struct FastMutex<T> {
        #[allow(clippy::disallowed_types)]
        inner: std::sync::Mutex<T>,
    }

    #[cfg(not(all(feature = "host-static", not(target_arch = "wasm32"))))]
    impl<T> FastMutex<T> {
        #[inline]
        pub(crate) const fn new(value: T) -> Self {
            #[allow(clippy::disallowed_types)]
            Self {
                inner: std::sync::Mutex::new(value),
            }
        }

        #[inline]
        #[allow(clippy::disallowed_types)]
        pub(crate) fn lock(&self) -> std::sync::MutexGuard<'_, T> {
            self.inner.lock().unwrap_or_else(|e| e.into_inner())
        }
    }
}
