//! Optional `cordis_core::Service` bridge shared by `cordis-executor` and
//! `cordis-plugin-sdk` so static Rust plugins and `stabby` `cdylib` plugins
//! share `NativeAbi` services, `Portable` services, Scoped Events, and Streams
//! inside one `Runtime` without coupling `cordis-core` to `cordis-plugin-abi`.

use std::any::{Any, TypeId};
use std::sync::Arc;

use stabby::option::Option as StabbyOption;

use crate::bytes::AbiBytes;
pub use crate::c_abi_v1::{
    LISTENER_FLAG_GLOBAL, LISTENER_FLAG_ONCE, LISTENER_FLAG_PREPEND, ROLE_AROUND, ROLE_MAPPER,
    ROLE_OBSERVER, ROLE_RESPONDER,
};
use crate::future::AbiFuture;
use crate::stabby_v1::{
    AbiEnvelope, AbiNativeServiceLease, AbiOwnedPtr, AbiTypeReport, EventCallbackFn,
    PortableDispatchFn,
};
use crate::v1::{AbiError, CodecMask, ContractFingerprint, WireCodec};

impl From<WireCodec> for cordis_core::event::WireCodecId {
    #[inline]
    fn from(codec: WireCodec) -> Self {
        cordis_core::event::WireCodecId::from_bit(codec.bit())
            .expect("WireCodec discriminants are valid single-bit masks")
    }
}

impl TryFrom<cordis_core::event::WireCodecId> for WireCodec {
    type Error = AbiError;

    #[inline]
    fn try_from(id: cordis_core::event::WireCodecId) -> Result<Self, Self::Error> {
        WireCodec::from_single_bit(u8::from(id)).ok_or_else(|| {
            AbiError::codec_unsupported(format!(
                "unsupported cordis-core wire codec bit: {:#04x}",
                u8::from(id)
            ))
        })
    }
}

impl From<CodecMask> for cordis_core::event::WireCodecMask {
    #[inline]
    fn from(mask: CodecMask) -> Self {
        cordis_core::event::WireCodecMask::from(mask.bits())
    }
}

impl TryFrom<cordis_core::event::WireCodecMask> for CodecMask {
    type Error = AbiError;

    #[inline]
    fn try_from(mask: cordis_core::event::WireCodecMask) -> Result<Self, Self::Error> {
        CodecMask::from_bits(u8::from(mask)).ok_or_else(|| {
            AbiError::codec_unsupported(format!(
                "unsupported cordis-core wire codec mask bits: {:#04x}",
                u8::from(mask)
            ))
        })
    }
}

/// Static in-process Rust service lane bundled into [`ProvideServiceRequest`].
pub struct StaticNativeLaneSpec {
    /// Concrete Rust `TypeId` of the static service type.
    pub type_id: TypeId,
    /// Type-erased `Arc<S>` service instance.
    pub value: Arc<dyn Any + Send + Sync>,
}

/// Zero-serialization `NativeAbi` lane bundled into [`ProvideServiceRequest`].
pub struct NativeLaneSpec {
    /// Structural layout and fingerprint report verified on lookup.
    pub abi_report: AbiTypeReport,
    /// RAII-owned native endpoint pointer.
    pub state: AbiOwnedPtr,
    /// Optional shared-library keepalive guard pinning code pages while leased.
    pub library_keepalive: Option<Arc<dyn Any + Send + Sync>>,
}

/// Codec-negotiated `Portable` lane bundled into [`ProvideServiceRequest`].
pub struct PortableLaneSpec {
    /// Supported portable wire codecs.
    pub codec_mask: CodecMask,
    /// RAII-owned dispatch state.
    pub state: AbiOwnedPtr,
    /// Portable dispatch entrypoint.
    pub dispatch: PortableDispatchFn,
}

/// Unified multi-lane service publication request consumed by
/// [`NativeBridgeOps::provide_service`].
pub struct ProvideServiceRequest {
    /// Canonical service name.
    pub name: String,
    /// Deterministic structural contract fingerprint.
    pub contract_fingerprint: ContractFingerprint,
    /// Optional static in-process Rust lane.
    pub static_native: Option<StaticNativeLaneSpec>,
    /// Optional zero-serialization `NativeAbi` lane.
    pub native_abi: Option<NativeLaneSpec>,
    /// Optional codec-negotiated `Portable` lane.
    pub portable: Option<PortableLaneSpec>,
}

/// Closure returned by [`NativeBridgeOps::provide_service`] to atomically
/// withdraw all published lanes for a single service occurrence.
pub type UnpublishFn = Box<dyn FnOnce() -> Result<(), AbiError> + Send + Sync>;

/// Type-erased wire stream receiver registered by a static Rust plugin into
/// the host stream registry so `Stabby`/`Wasm`/`Portable` consumers can read
/// directly from a native bounded credit queue with zero extra buffering.
pub trait WireStreamRxOps: Send + Sync + 'static {
    /// Receives the next frame encoded with `preferred_codec` (`None` = EOF).
    fn recv_wire(&self, preferred_codec: WireCodec) -> AbiFuture<StabbyOption<AbiEnvelope>>;
    /// Grants additional producer credit.
    fn grant(&self, credit: u32) -> Result<(), AbiError>;
    /// Closes the receiving half of the stream.
    fn close(&self) -> Result<(), AbiError>;
}

/// Converged runtime bridge operations implemented by `cordis-executor` and
/// consumed transparently by `cordis-plugin-sdk`.
pub trait NativeBridgeOps: Send + Sync + 'static {
    /// Atomically publishes any combination of `StaticNative`, `NativeAbi`, and
    /// `Portable` lanes into one `ServiceSlot` under a single occurrence.
    fn provide_service(
        &self,
        ctx: &cordis_core::Context,
        request: ProvideServiceRequest,
    ) -> Result<UnpublishFn, AbiError>;

    /// Resolves a zero-serialization `NativeAbi` endpoint lease from the
    /// caller context's active `ServiceRealm`.
    fn lookup_native(
        &self,
        ctx: &cordis_core::Context,
        name: &str,
        abi_report: &AbiTypeReport,
    ) -> Result<AbiNativeServiceLease, AbiError>;

    /// Returns the O(1) supported [`CodecMask`] of a published portable service.
    fn portable_service_codec_mask(&self, _ctx: &cordis_core::Context, _name: &str) -> CodecMask {
        CodecMask::EMPTY
    }

    /// Calls a portable service in the caller context's active `ServiceRealm`.
    fn call_portable(
        &self,
        _ctx: &cordis_core::Context,
        _name: &str,
        _contract_fingerprint: ContractFingerprint,
        _codec: WireCodec,
        _method: &str,
        _payload: AbiBytes,
    ) -> AbiFuture<AbiEnvelope> {
        AbiFuture::err(AbiError::new(crate::v1::AbiStatusCode::NotFound, "cordis/portable-unavailable", "portable service bridge not implemented"))
    }

    /// Registers a bridged event listener tied to `ctx`'s generation and `Scope`.
    #[allow(clippy::too_many_arguments)]
    fn register_event(
        &self,
        ctx: &cordis_core::Context,
        event_name: &str,
        role: u8,
        flags: u8,
        codec_mask: CodecMask,
        state: AbiOwnedPtr,
        callback: EventCallbackFn,
    ) -> Result<u64, AbiError>;

    /// Unregisters a previously registered bridged event listener.
    fn unregister_event(
        &self,
        _ctx: &cordis_core::Context,
        _registration_id: u64,
    ) -> Result<(), AbiError> {
        Err(AbiError::new(
            crate::v1::AbiStatusCode::NotFound,
            "cordis/event-unregister-unsupported",
            "event unregistration bridge not implemented",
        ))
    }

    /// Reads `EventStore::wire_codec_mask` directly for `event_name`.
    fn event_codec_mask(&self, _ctx: &cordis_core::Context, _event_name: &str) -> CodecMask {
        CodecMask::ALL
    }

    /// Dispatches a bridged notification event (`Observer` listeners).
    fn emit_event(
        &self,
        ctx: &cordis_core::Context,
        event_name: &str,
        scoped: bool,
        codec: WireCodec,
        payload: AbiBytes,
        origin_tag: Option<u64>,
    ) -> AbiFuture<()>;

    /// Dispatches a bridged query event (`Responder` listeners).
    fn query_event(
        &self,
        ctx: &cordis_core::Context,
        event_name: &str,
        scoped: bool,
        codec: WireCodec,
        payload: AbiBytes,
        origin_tag: Option<u64>,
    ) -> AbiFuture<StabbyOption<AbiEnvelope>>;

    /// Dispatches a bridged waterfall pipeline (`Mapper` + `Around` listeners).
    fn waterfall_event(
        &self,
        ctx: &cordis_core::Context,
        event_name: &str,
        scoped: bool,
        codec: WireCodec,
        payload: AbiBytes,
        origin_tag: Option<u64>,
    ) -> AbiFuture<AbiEnvelope>;

    /// Anchors a static plugin's native stream to `ctx`'s Fiber generation
    /// so provider disposal/restart deterministically invokes `on_close`.
    fn anchor_native_stream(
        &self,
        _ctx: &cordis_core::Context,
        _initial_credit: u32,
        _on_close: Box<dyn FnOnce() + Send + Sync>,
    ) -> Result<Box<dyn Any + Send + Sync>, AbiError> {
        Err(AbiError::internal("native stream anchor not implemented"))
    }

    /// Registers a static plugin's [`WireStreamRxOps`] into the host stream
    /// registry bound to `ctx`'s Fiber generation, returning a transferable `rx_handle`.
    fn register_native_stream_rx(
        &self,
        _ctx: &cordis_core::Context,
        _rx: Arc<dyn WireStreamRxOps>,
        _preferred_codec: WireCodec,
    ) -> Result<u64, AbiError> {
        Err(AbiError::internal(
            "native stream registration not implemented",
        ))
    }

    /// Receives a frame from a host-managed `rx_handle`.
    fn stream_recv(
        &self,
        _ctx: &cordis_core::Context,
        _rx_handle: u64,
    ) -> AbiFuture<StabbyOption<AbiEnvelope>> {
        AbiFuture::err(AbiError::new(crate::v1::AbiStatusCode::NotFound, "cordis/stream-unavailable", "host stream bridge not implemented"))
    }

    /// Grants credit to a host-managed `rx_handle`.
    fn stream_grant(
        &self,
        _ctx: &cordis_core::Context,
        _rx_handle: u64,
        _credit: u32,
    ) -> Result<(), AbiError> {
        Err(AbiError::new(crate::v1::AbiStatusCode::NotFound, "cordis/stream-unavailable", "host stream bridge not implemented"))
    }

    /// Closes a host-managed stream handle (`tx_handle` or `rx_handle`).
    fn stream_close(&self, _ctx: &cordis_core::Context, _handle: u64) -> Result<(), AbiError> {
        Err(AbiError::new(crate::v1::AbiStatusCode::NotFound, "cordis/stream-unavailable", "host stream bridge not implemented"))
    }
}

/// Core `Service` installed on a `cordis_core::Context` root by
/// `cordis-executor` to unify static and `cdylib` plugins in one `Runtime`.
#[derive(Clone)]
pub struct NativeBridgeService {
    ops: Arc<dyn NativeBridgeOps>,
}

impl NativeBridgeService {
    /// Wraps a [`NativeBridgeOps`] implementation into a `cordis_core::Service`.
    #[must_use]
    pub fn new(ops: Arc<dyn NativeBridgeOps>) -> Self {
        Self { ops }
    }

    /// Returns the underlying bridge operations.
    #[must_use]
    pub fn ops(&self) -> &Arc<dyn NativeBridgeOps> {
        &self.ops
    }
}

impl cordis_core::Service for NativeBridgeService {
    const NAME: &'static str = "__cordis/native_bridge";
}
