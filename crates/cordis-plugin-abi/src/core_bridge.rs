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
    AbiEnvelope, AbiNativeServiceLease, AbiOwnedPtr, AbiPortableServiceEntry, AbiTypeReport,
    EventCallbackFn, PortableDispatchFn, PortableServiceObserverFn, WirePrefixCallbackFn,
};
use crate::v1::{AbiError, AbiStatusCode, CodecMask, ContractFingerprint, WireCodec};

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

/// Maps a [`cordis_core::event::DispatchErrorKind`] to its canonical
/// [`AbiStatusCode`].
#[must_use]
pub fn dispatch_error_kind_to_status(kind: cordis_core::event::DispatchErrorKind) -> AbiStatusCode {
    use cordis_core::event::DispatchErrorKind;
    match kind {
        DispatchErrorKind::ContractMismatch => AbiStatusCode::AbiMismatch,
        DispatchErrorKind::InvalidPortablePacket
        | DispatchErrorKind::ForeignScope
        | DispatchErrorKind::IncompatibleRole => AbiStatusCode::InvalidArg,
        DispatchErrorKind::ReentryUnavailable => AbiStatusCode::Unavailable,
        DispatchErrorKind::WireCodecUnsupported => AbiStatusCode::CodecChanged,
        DispatchErrorKind::InvocationFailure | DispatchErrorKind::ParallelFailure => {
            AbiStatusCode::Internal
        }
        _ => AbiStatusCode::Internal,
    }
}

/// Maps a [`cordis_core::event::ListenerRegistrationErrorKind`] to its
/// canonical [`AbiStatusCode`].
#[must_use]
pub fn listener_registration_error_kind_to_status(
    kind: cordis_core::event::ListenerRegistrationErrorKind,
) -> AbiStatusCode {
    use cordis_core::event::ListenerRegistrationErrorKind;
    match kind {
        ListenerRegistrationErrorKind::InactiveContext => AbiStatusCode::Unavailable,
        ListenerRegistrationErrorKind::ContractMismatch => AbiStatusCode::AbiMismatch,
        ListenerRegistrationErrorKind::RoleMismatch => AbiStatusCode::InvalidArg,
        _ => AbiStatusCode::Internal,
    }
}

impl From<&cordis_core::event::DispatchError> for AbiError {
    fn from(err: &cordis_core::event::DispatchError) -> Self {
        let status = dispatch_error_kind_to_status(err.kind());
        Self::new(status, status.default_code(), err.to_string())
    }
}

impl From<cordis_core::event::DispatchError> for AbiError {
    fn from(err: cordis_core::event::DispatchError) -> Self {
        Self::from(&err)
    }
}

impl From<&cordis_core::event::ListenerRegistrationError> for AbiError {
    fn from(err: &cordis_core::event::ListenerRegistrationError) -> Self {
        let status = listener_registration_error_kind_to_status(err.kind());
        Self::new(status, status.default_code(), err.to_string())
    }
}

impl From<cordis_core::event::ListenerRegistrationError> for AbiError {
    fn from(err: cordis_core::event::ListenerRegistrationError) -> Self {
        Self::from(&err)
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
pub struct BridgedNativeAbiLaneSpec {
    /// Structural layout and fingerprint report verified on lookup.
    pub abi_report: AbiTypeReport,
    /// RAII-owned native endpoint pointer.
    pub state: AbiOwnedPtr,
    /// Optional shared-library keepalive guard pinning code pages while leased.
    pub library_keepalive: Option<Arc<dyn Any + Send + Sync>>,
}

/// Codec-negotiated `Portable` lane bundled into [`ProvideServiceRequest`].
pub struct PortableLaneSpec {
    /// Optional non-zero structural schema fingerprint (`None` for dynamic services).
    pub contract_fingerprint: Option<ContractFingerprint>,
    /// Supported portable wire codecs.
    pub codec_mask: CodecMask,
    /// RAII-owned dispatch state.
    pub state: AbiOwnedPtr,
    /// Portable dispatch entrypoint.
    pub dispatch: PortableDispatchFn,
}

/// Unified multi-lane service publication request consumed by
/// [`NativeBridgeOps::provide_service`] and [`BridgedPublicationOps::set`].
pub struct ProvideServiceRequest {
    /// Canonical service name.
    pub name: String,
    /// Optional static in-process Rust lane.
    pub static_native: Option<StaticNativeLaneSpec>,
    /// Optional zero-serialization `NativeAbi` lane.
    pub native_abi: Option<BridgedNativeAbiLaneSpec>,
    /// Optional codec-negotiated `Portable` lane.
    pub portable: Option<PortableLaneSpec>,
}

/// Operations on an active bridged multi-lane service publication, supporting
/// atomic in-place replacement (`set`) and withdrawal (`remove`) while
/// preserving `ServiceOccurrenceId`.
pub trait BridgedPublicationOps: Send + Sync + 'static {
    /// Atomically replaces all published lanes in place without a transient
    /// `None` visibility drop.
    fn set(&self, request: ProvideServiceRequest) -> Result<(), AbiError>;

    /// Atomically withdraws all published lanes for this occurrence.
    fn remove(&self) -> Result<(), AbiError>;
}

/// RAII-capable handle wrapping [`BridgedPublicationOps`] returned by
/// [`NativeBridgeOps::provide_service`].
#[derive(Clone)]
pub struct BridgedPublicationHandle {
    ops: Arc<dyn BridgedPublicationOps>,
}

impl BridgedPublicationHandle {
    /// Wraps a [`BridgedPublicationOps`] implementation.
    #[must_use]
    pub fn new(ops: Arc<dyn BridgedPublicationOps>) -> Self {
        Self { ops }
    }

    /// Atomically replaces the published lanes in place.
    pub fn set(&self, request: ProvideServiceRequest) -> Result<(), AbiError> {
        self.ops.set(request)
    }

    /// Withdraws all published lanes for this occurrence.
    pub fn remove(&self) -> Result<(), AbiError> {
        self.ops.remove()
    }
}

/// Bundled request parameters for [`NativeBridgeOps::call_portable`].
pub struct CallPortableRequest<'a> {
    /// Canonical target service name.
    pub name: &'a str,
    /// Optional non-zero schema fingerprint (`None` for dynamic callers).
    pub contract_fingerprint: Option<ContractFingerprint>,
    /// Negotiated wire codec.
    pub codec: WireCodec,
    /// Target service method identifier.
    pub method: &'a str,
    /// Request payload bytes.
    pub payload: AbiBytes,
}

/// Bundled request parameters for [`NativeBridgeOps::register_event`].
pub struct RegisterEventRequest<'a> {
    /// Target event name.
    pub event_name: &'a str,
    /// Listener role (`ROLE_OBSERVER`, `ROLE_RESPONDER`, `ROLE_MAPPER`, `ROLE_AROUND`).
    pub role: u8,
    /// Listener flags bitmask (`LISTENER_FLAG_*`).
    pub flags: u8,
    /// Supported wire codec bitmask.
    pub codec_mask: CodecMask,
    /// RAII-owned callback state.
    pub state: AbiOwnedPtr,
    /// Event listener callback entrypoint.
    pub callback: EventCallbackFn,
}

/// Bundled request parameters for [`NativeBridgeOps::on_wire_prefix`].
pub struct RegisterWirePrefixRequest<'a> {
    /// Event name prefix (`""` matches all wire events).
    pub prefix: &'a str,
    /// Listener flags bitmask (`LISTENER_FLAG_*`).
    pub flags: u8,
    /// Supported wire codec bitmask.
    pub codec_mask: CodecMask,
    /// RAII-owned callback state.
    pub state: AbiOwnedPtr,
    /// Prefix observer callback entrypoint.
    pub callback: WirePrefixCallbackFn,
}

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
///
/// Every default method fails closed (returning `Err(AbiError::unavailable)`
/// or [`CodecMask::EMPTY`]) rather than silently succeeding or widening masks.
pub trait NativeBridgeOps: Send + Sync + 'static {
    /// Atomically publishes any combination of `StaticNative`, `NativeAbi`, and
    /// `Portable` lanes into one `ServiceSlot` under a single occurrence.
    fn provide_service(
        &self,
        ctx: &cordis_core::Context,
        request: ProvideServiceRequest,
    ) -> Result<BridgedPublicationHandle, AbiError>;

    /// Resolves a zero-serialization `NativeAbi` endpoint lease from the
    /// caller context's active `ServiceRealm`.
    fn lookup_native(
        &self,
        ctx: &cordis_core::Context,
        name: &str,
        abi_report: &AbiTypeReport,
    ) -> Result<AbiNativeServiceLease, AbiError>;

    /// Returns the O(1) supported [`CodecMask`] of a published portable service.
    fn portable_service_codec_mask(
        &self,
        _ctx: &cordis_core::Context,
        _name: &str,
    ) -> Result<CodecMask, AbiError> {
        Err(AbiError::unavailable(
            "portable service bridge not implemented",
        ))
    }

    /// Calls a portable service in the caller context's active `ServiceRealm`.
    fn call_portable(
        &self,
        _ctx: &cordis_core::Context,
        _request: CallPortableRequest<'_>,
    ) -> AbiFuture<AbiEnvelope> {
        AbiFuture::err(AbiError::unavailable(
            "portable service bridge not implemented",
        ))
    }

    /// Lists currently visible portable services in `ctx`'s effective `ServiceRealm`.
    fn list_portable_services(
        &self,
        _ctx: &cordis_core::Context,
    ) -> Result<Vec<AbiPortableServiceEntry>, AbiError> {
        Err(AbiError::unavailable(
            "portable service catalog bridge not implemented",
        ))
    }

    /// Subscribes to portable service visibility changes in `ctx`'s effective `ServiceRealm`.
    fn observe_portable_services(
        &self,
        _ctx: &cordis_core::Context,
        _state: AbiOwnedPtr,
        _callback: PortableServiceObserverFn,
    ) -> Result<u64, AbiError> {
        Err(AbiError::unavailable(
            "portable service observer bridge not implemented",
        ))
    }

    /// Unregisters a portable service observer owned by `ctx`'s Fiber generation.
    fn unregister_portable_observer(
        &self,
        _ctx: &cordis_core::Context,
        _observer_id: u64,
    ) -> Result<(), AbiError> {
        Err(AbiError::not_found(
            "portable service observer bridge not implemented",
        ))
    }

    /// Registers a bridged event listener tied to `ctx`'s generation and `Scope`.
    fn register_event(
        &self,
        ctx: &cordis_core::Context,
        request: RegisterEventRequest<'_>,
    ) -> Result<u64, AbiError>;

    /// Registers a prefix-matched wire event observer tied to `ctx`'s generation.
    fn on_wire_prefix(
        &self,
        _ctx: &cordis_core::Context,
        _request: RegisterWirePrefixRequest<'_>,
    ) -> Result<u64, AbiError> {
        Err(AbiError::unavailable(
            "wire prefix observer bridge not implemented",
        ))
    }

    /// Unregisters a previously registered bridged event listener owned by `ctx`.
    fn unregister_event(
        &self,
        _ctx: &cordis_core::Context,
        _registration_id: u64,
    ) -> Result<(), AbiError> {
        Err(AbiError::not_found(
            "event unregistration bridge not implemented",
        ))
    }

    /// Reads `EventStore::wire_codec_mask` for `event_name` under `routing`,
    /// returning [`CodecMask::EMPTY`] fail-closed when unsupported or inactive.
    fn event_codec_mask(
        &self,
        _ctx: &cordis_core::Context,
        _event_name: &str,
        _routing: &cordis_core::event::Routing,
    ) -> CodecMask {
        CodecMask::EMPTY
    }

    /// Dispatches a bridged notification event (`Observer` listeners).
    fn emit_event(
        &self,
        ctx: &cordis_core::Context,
        event_name: &str,
        routing: cordis_core::event::Routing,
        codec: WireCodec,
        payload: AbiBytes,
        origin_tag: Option<u64>,
    ) -> AbiFuture<()>;

    /// Dispatches a bridged query event (`Responder` listeners).
    fn query_event(
        &self,
        ctx: &cordis_core::Context,
        event_name: &str,
        routing: cordis_core::event::Routing,
        codec: WireCodec,
        payload: AbiBytes,
        origin_tag: Option<u64>,
    ) -> AbiFuture<StabbyOption<AbiEnvelope>>;

    /// Dispatches a bridged waterfall pipeline (`Mapper` + `Around` listeners).
    fn waterfall_event(
        &self,
        ctx: &cordis_core::Context,
        event_name: &str,
        routing: cordis_core::event::Routing,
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
        Err(AbiError::unavailable(
            "native stream anchor not implemented",
        ))
    }

    /// Registers a static plugin's [`WireStreamRxOps`] into the host stream
    /// registry bound to `ctx`'s Fiber generation, returning a `rx_handle`.
    fn register_native_stream_rx(
        &self,
        _ctx: &cordis_core::Context,
        _rx: Arc<dyn WireStreamRxOps>,
        _preferred_codec: WireCodec,
    ) -> Result<u64, AbiError> {
        Err(AbiError::unavailable(
            "native stream registration not implemented",
        ))
    }

    /// Receives a frame from a host-managed `rx_handle`.
    fn stream_recv(
        &self,
        _ctx: &cordis_core::Context,
        _rx_handle: u64,
    ) -> AbiFuture<StabbyOption<AbiEnvelope>> {
        AbiFuture::err(AbiError::not_found("host stream bridge not implemented"))
    }

    /// Grants credit to a host-managed `rx_handle`.
    fn stream_grant(
        &self,
        _ctx: &cordis_core::Context,
        _rx_handle: u64,
        _credit: u32,
    ) -> Result<(), AbiError> {
        Err(AbiError::not_found("host stream bridge not implemented"))
    }

    /// Closes a host-managed stream handle (`tx_handle` or `rx_handle`).
    fn stream_close(&self, _ctx: &cordis_core::Context, _handle: u64) -> Result<(), AbiError> {
        Err(AbiError::not_found("host stream bridge not implemented"))
    }

    /// Rotates `rx_handle` into `InTransit`, returning a single-use `transfer_token`.
    fn stream_prepare_export_rx(
        &self,
        _ctx: &cordis_core::Context,
        _rx_handle: u64,
    ) -> Result<u64, AbiError> {
        Err(AbiError::unavailable(
            "stream export transfer not implemented",
        ))
    }

    /// Claims an `InTransit` `rx_handle` matching `transfer_token` into `ctx`'s Fiber.
    fn stream_claim_rx(
        &self,
        _ctx: &cordis_core::Context,
        _rx_handle: u64,
        _transfer_token: u64,
    ) -> Result<(), AbiError> {
        Err(AbiError::unavailable(
            "stream claim transfer not implemented",
        ))
    }

    /// Rolls back and closes an unclaimed `InTransit` `rx_handle` matching `transfer_token`.
    fn stream_close_if_unclaimed(
        &self,
        _ctx: &cordis_core::Context,
        _rx_handle: u64,
        _transfer_token: u64,
    ) -> Result<(), AbiError> {
        Err(AbiError::unavailable(
            "stream rollback transfer not implemented",
        ))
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

#[cfg(test)]
mod tests {
    use super::*;
    use core::ffi::c_void;
    use core::future::Future;
    use core::pin::Pin;
    use core::task::{Context as TaskContext, Poll, Waker};
    use std::sync::atomic::{AtomicUsize, Ordering};

    use crate::bytes::AbiStr;
    use crate::stabby_v1::AbiAroundNext;
    use crate::v1::AbiOutcome;

    // =========================================================================
    // 1. Runner & Rig
    // =========================================================================

    fn poll_ready<T: Send + 'static>(mut fut: AbiFuture<T>) -> AbiOutcome<T> {
        let mut cx = TaskContext::from_waker(Waker::noop());
        match Pin::new(&mut fut).poll(&mut cx) {
            Poll::Ready(out) => out,
            Poll::Pending => panic!("expected immediate Poll::Ready"),
        }
    }

    struct MinimalFailClosedBridge;

    impl NativeBridgeOps for MinimalFailClosedBridge {
        fn provide_service(
            &self,
            _ctx: &cordis_core::Context,
            _request: ProvideServiceRequest,
        ) -> Result<BridgedPublicationHandle, AbiError> {
            Err(AbiError::unavailable("unimplemented"))
        }

        fn lookup_native(
            &self,
            _ctx: &cordis_core::Context,
            _name: &str,
            _abi_report: &AbiTypeReport,
        ) -> Result<AbiNativeServiceLease, AbiError> {
            Err(AbiError::not_found("unimplemented"))
        }

        fn register_event(
            &self,
            _ctx: &cordis_core::Context,
            _request: RegisterEventRequest<'_>,
        ) -> Result<u64, AbiError> {
            Err(AbiError::unavailable("unimplemented"))
        }

        fn emit_event(
            &self,
            _ctx: &cordis_core::Context,
            _event_name: &str,
            _routing: cordis_core::event::Routing,
            _codec: WireCodec,
            _payload: AbiBytes,
            _origin_tag: Option<u64>,
        ) -> AbiFuture<()> {
            AbiFuture::err(AbiError::unavailable("unimplemented"))
        }

        fn query_event(
            &self,
            _ctx: &cordis_core::Context,
            _event_name: &str,
            _routing: cordis_core::event::Routing,
            _codec: WireCodec,
            _payload: AbiBytes,
            _origin_tag: Option<u64>,
        ) -> AbiFuture<StabbyOption<AbiEnvelope>> {
            AbiFuture::err(AbiError::unavailable("unimplemented"))
        }

        fn waterfall_event(
            &self,
            _ctx: &cordis_core::Context,
            _event_name: &str,
            _routing: cordis_core::event::Routing,
            _codec: WireCodec,
            _payload: AbiBytes,
            _origin_tag: Option<u64>,
        ) -> AbiFuture<AbiEnvelope> {
            AbiFuture::err(AbiError::unavailable("unimplemented"))
        }
    }

    // =========================================================================
    // 2. Positive & Single-Field Perturbation Table
    // =========================================================================

    #[test]
    fn exhaustive_0_to_255_wire_codec_and_mask_bijection_table() {
        let mut failures = Vec::new();
        for byte in 0u8..=255u8 {
            let core_mask = cordis_core::event::WireCodecMask::from(byte);
            let abi_mask = CodecMask::try_from(core_mask);
            if byte <= CodecMask::ALL_BITS {
                match abi_mask {
                    Ok(m) if m.bits() == byte => {
                        let back = cordis_core::event::WireCodecMask::from(m);
                        if u8::from(back) != byte {
                            failures.push(format!("mask roundtrip mismatch for {byte:#04x}"));
                        }
                    }
                    other => failures.push(format!(
                        "expected valid mask for {byte:#04x}, got {other:?}"
                    )),
                }
            } else if !matches!(abi_mask, Err(ref e) if e.status == AbiStatusCode::CodecUnsupported)
            {
                failures.push(format!(
                    "expected CodecUnsupported for {byte:#04x}, got {abi_mask:?}"
                ));
            }

            if byte.count_ones() == 1 {
                let core_id = cordis_core::event::WireCodecId::from_bit(byte).expect("single bit");
                let abi_codec = WireCodec::try_from(core_id);
                if byte <= 0x08 {
                    match abi_codec {
                        Ok(c) if u8::from(cordis_core::event::WireCodecId::from(c)) == byte => {}
                        other => failures.push(format!(
                            "expected valid WireCodec for {byte:#04x}, got {other:?}"
                        )),
                    }
                } else if !matches!(abi_codec, Err(ref e) if e.status == AbiStatusCode::CodecUnsupported)
                {
                    failures.push(format!(
                        "expected CodecUnsupported for bit {byte:#04x}, got {abi_codec:?}"
                    ));
                }
            }
        }
        assert!(
            failures.is_empty(),
            "0..=255 codec mask bijection failures:\n{}",
            failures.join("\n")
        );
    }

    #[test]
    fn core_dispatch_and_registration_error_kinds_map_exhaustively() {
        use cordis_core::event::{DispatchErrorKind, ListenerRegistrationErrorKind};

        let dispatch_cases = [
            (
                DispatchErrorKind::ContractMismatch,
                AbiStatusCode::AbiMismatch,
            ),
            (
                DispatchErrorKind::InvalidPortablePacket,
                AbiStatusCode::InvalidArg,
            ),
            (
                DispatchErrorKind::ReentryUnavailable,
                AbiStatusCode::Unavailable,
            ),
            (DispatchErrorKind::ForeignScope, AbiStatusCode::InvalidArg),
            (
                DispatchErrorKind::IncompatibleRole,
                AbiStatusCode::InvalidArg,
            ),
            (
                DispatchErrorKind::WireCodecUnsupported,
                AbiStatusCode::CodecChanged,
            ),
            (
                DispatchErrorKind::InvocationFailure,
                AbiStatusCode::Internal,
            ),
            (DispatchErrorKind::ParallelFailure, AbiStatusCode::Internal),
        ];
        for (kind, expected) in dispatch_cases {
            assert_eq!(
                dispatch_error_kind_to_status(kind),
                expected,
                "kind={kind:?}"
            );
        }

        let reg_cases = [
            (
                ListenerRegistrationErrorKind::InactiveContext,
                AbiStatusCode::Unavailable,
            ),
            (
                ListenerRegistrationErrorKind::ContractMismatch,
                AbiStatusCode::AbiMismatch,
            ),
            (
                ListenerRegistrationErrorKind::RoleMismatch,
                AbiStatusCode::InvalidArg,
            ),
        ];
        for (kind, expected) in reg_cases {
            assert_eq!(
                listener_registration_error_kind_to_status(kind),
                expected,
                "kind={kind:?}"
            );
        }
    }

    // =========================================================================
    // 3. Boundary & Fail-Closed Table
    // =========================================================================

    #[test]
    fn default_native_bridge_ops_methods_fail_closed() {
        extern "C" fn noop_observer(
            _: *mut c_void,
            _: AbiStr,
            _: StabbyOption<AbiPortableServiceEntry>,
        ) -> AbiFuture<()> {
            AbiFuture::ok(())
        }
        extern "C" fn noop_prefix(
            _: *mut c_void,
            _: AbiStr,
            _: WireCodec,
            _: AbiBytes,
            _: StabbyOption<u64>,
        ) -> AbiFuture<StabbyOption<AbiEnvelope>> {
            AbiFuture::ok(StabbyOption::None())
        }

        let svc = NativeBridgeService::new(Arc::new(MinimalFailClosedBridge));
        let ops = svc.ops();
        let ctx = cordis_core::Context::new();

        assert_eq!(
            ops.event_codec_mask(&ctx, "ev", &cordis_core::event::Routing::Unscoped),
            CodecMask::EMPTY,
            "default event_codec_mask must fail closed to EMPTY (never ALL)"
        );
        assert!(ops.portable_service_codec_mask(&ctx, "svc").is_err());
        assert!(ops.list_portable_services(&ctx).is_err());
        assert!(
            ops.observe_portable_services(&ctx, AbiOwnedPtr::null(), noop_observer)
                .is_err()
        );
        assert!(matches!(
            poll_ready(noop_observer(
                core::ptr::null_mut(),
                AbiStr::from("svc"),
                StabbyOption::None(),
            )),
            AbiOutcome::Ok(())
        ));
        assert!(matches!(
            poll_ready(noop_prefix(
                core::ptr::null_mut(),
                AbiStr::from("ns/ev"),
                WireCodec::Json,
                AbiBytes::EMPTY,
                StabbyOption::None(),
            )),
            AbiOutcome::Ok(_)
        ));
        // Exercise `From<DispatchError>` and `From<ListenerRegistrationError>` on real failure cases.
        struct TypedEvU32;
        impl cordis_core::event::Event for TypedEvU32 {
            const NAME: &'static str = "typed.ev";
            type Args = u32;
            type Output = ();
        }
        struct TypedEvStr;
        impl cordis_core::event::Event for TypedEvStr {
            const NAME: &'static str = "typed.ev";
            type Args = String;
            type Output = ();
        }
        let _first_typed = ctx
            .on::<TypedEvU32, _>(cordis_core::event::observer(|_ctx, _val: u32| async {
                Ok::<(), core::convert::Infallible>(())
            }))
            .expect("first typed u32 listener succeeds");
        let reg_err = ctx
            .on::<TypedEvStr, _>(cordis_core::event::observer(|_ctx, _val: String| async {
                Ok::<(), core::convert::Infallible>(())
            }))
            .err()
            .expect("mismatched typed listener fails with ContractMismatch");
        let abi_from_reg = AbiError::from(reg_err);
        assert_ne!(abi_from_reg.code.as_str(), "");
        let _fail_obs = ctx
            .on_wire_with(
                "fail.ev",
                cordis_core::event::WireCodecMask::from(CodecMask::POLYGLOT),
                cordis_core::event::observer(|_ctx, _wire| async {
                    Err::<(), std::io::Error>(std::io::Error::other("boom"))
                }),
                cordis_core::event::ListenerOptions::default(),
            )
            .expect("register failing observer");
        let ctx_for_disp = ctx.clone();
        let disp_err = poll_ready(AbiFuture::new(async move {
            match ctx_for_disp
                .emit_wire(
                    "fail.ev",
                    cordis_core::event::Routing::Unscoped,
                    cordis_core::event::OpaqueWirePayload {
                        codec: cordis_core::event::WireCodecId::from(WireCodec::Json),
                        bytes: cordis_core::event::WireBytes::Shared(Arc::from(&[][..])),
                        origin_tag: None,
                    },
                )
                .await
            {
                Ok(()) => AbiOutcome::Ok(()),
                Err(e) => AbiOutcome::Err(AbiError::from(e)),
            }
        }));
        assert!(matches!(disp_err, AbiOutcome::Err(_)));
        assert_eq!(
            ops.unregister_portable_observer(&ctx, 1)
                .unwrap_err()
                .status,
            AbiStatusCode::NotFound
        );
        assert!(
            ops.on_wire_prefix(
                &ctx,
                RegisterWirePrefixRequest {
                    prefix: "ns/",
                    flags: 0,
                    codec_mask: CodecMask::POLYGLOT,
                    state: AbiOwnedPtr::null(),
                    callback: noop_prefix,
                },
            )
            .is_err()
        );
        assert_eq!(
            ops.unregister_event(&ctx, 1).unwrap_err().status,
            AbiStatusCode::NotFound
        );
        assert!(ops.anchor_native_stream(&ctx, 8, Box::new(|| {})).is_err());
        assert_eq!(
            ops.stream_grant(&ctx, 1, 1).unwrap_err().status,
            AbiStatusCode::NotFound
        );
        assert_eq!(
            ops.stream_close(&ctx, 1).unwrap_err().status,
            AbiStatusCode::NotFound
        );
        assert!(ops.stream_prepare_export_rx(&ctx, 1).is_err());
        assert!(ops.stream_claim_rx(&ctx, 1, 2).is_err());
        assert!(ops.stream_close_if_unclaimed(&ctx, 1, 2).is_err());

        assert!(matches!(
            poll_ready(ops.call_portable(
                &ctx,
                CallPortableRequest {
                    name: "svc",
                    contract_fingerprint: None,
                    codec: WireCodec::Json,
                    method: "ping",
                    payload: AbiBytes::EMPTY,
                },
            )),
            AbiOutcome::Err(_)
        ));
        assert!(matches!(
            poll_ready(ops.stream_recv(&ctx, 1)),
            AbiOutcome::Err(_)
        ));
        assert!(
            ops.provide_service(
                &ctx,
                ProvideServiceRequest {
                    name: "s".into(),
                    static_native: None,
                    native_abi: None,
                    portable: None,
                },
            )
            .is_err()
        );
        assert!(
            ops.lookup_native(
                &ctx,
                "s",
                &AbiTypeReport {
                    type_name: crate::bytes::AbiStr::from("u64"),
                    fingerprint: ContractFingerprint::from_nonzero(
                        core::num::NonZeroU64::new(1).unwrap()
                    ),
                    size: 8,
                    align: 8,
                },
            )
            .is_err()
        );
        extern "C" fn noop_ev(
            _: *mut c_void,
            _: WireCodec,
            _: AbiBytes,
            _: AbiAroundNext,
        ) -> AbiFuture<StabbyOption<AbiEnvelope>> {
            AbiFuture::ok(StabbyOption::None())
        }
        assert!(
            ops.register_event(
                &ctx,
                RegisterEventRequest {
                    event_name: "ev",
                    role: 0,
                    flags: 0,
                    codec_mask: CodecMask::POLYGLOT,
                    state: AbiOwnedPtr::null(),
                    callback: noop_ev,
                },
            )
            .is_err()
        );
        assert!(matches!(
            poll_ready(ops.emit_event(
                &ctx,
                "ev",
                cordis_core::event::Routing::Unscoped,
                WireCodec::Json,
                AbiBytes::EMPTY,
                None,
            )),
            AbiOutcome::Err(_)
        ));
        assert!(matches!(
            poll_ready(ops.query_event(
                &ctx,
                "ev",
                cordis_core::event::Routing::Unscoped,
                WireCodec::Json,
                AbiBytes::EMPTY,
                None,
            )),
            AbiOutcome::Err(_)
        ));
        assert!(matches!(
            poll_ready(ops.waterfall_event(
                &ctx,
                "ev",
                cordis_core::event::Routing::Unscoped,
                WireCodec::Json,
                AbiBytes::EMPTY,
                None,
            )),
            AbiOutcome::Err(_)
        ));
        let _ = AbiAroundNext::empty();
    }

    // =========================================================================
    // 4. Concurrency / Resource / Complexity Probes
    // =========================================================================

    #[test]
    fn bridged_publication_handle_forwards_in_place_set_and_remove_counts() {
        struct CountingPub {
            sets: AtomicUsize,
            removes: AtomicUsize,
        }
        impl BridgedPublicationOps for CountingPub {
            fn set(&self, _request: ProvideServiceRequest) -> Result<(), AbiError> {
                self.sets.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
            fn remove(&self) -> Result<(), AbiError> {
                self.removes.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }

        let inner = Arc::new(CountingPub {
            sets: AtomicUsize::new(0),
            removes: AtomicUsize::new(0),
        });
        let handle =
            BridgedPublicationHandle::new(Arc::clone(&inner) as Arc<dyn BridgedPublicationOps>);
        handle
            .set(ProvideServiceRequest {
                name: "demo.svc".to_owned(),
                static_native: None,
                native_abi: None,
                portable: None,
            })
            .expect("in-place set");
        assert_eq!(inner.sets.load(Ordering::SeqCst), 1);
        assert_eq!(inner.removes.load(Ordering::SeqCst), 0);

        handle.remove().expect("remove");
        assert_eq!(inner.sets.load(Ordering::SeqCst), 1);
        assert_eq!(inner.removes.load(Ordering::SeqCst), 1);
    }
}
