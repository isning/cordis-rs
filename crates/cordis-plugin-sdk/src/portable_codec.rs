//! Multi-codec portable wire serialization (`rkyv`, `CBOR`, `JSON`, `postcard`),
//! single-pass bounded decoding (`BoundaryLimits`), and async-only
//! [`PortableTransport`].

use std::io::Read;

pub use cordis_plugin_abi::bytes::{
    ABI_BYTES_ALIGN, AbiBytes, AbiBytesWriter, AbiStr, ArchivedView,
};

/// `rkyv` high-level serializer writing directly into a 16-byte aligned
/// [`AbiBytesWriter`] RC slab (zero intermediate `AlignedVec` allocation or copy).
pub type PortableRkyvSerializer<'a> = rkyv::api::high::HighSerializer<
    AbiBytesWriter,
    rkyv::ser::allocator::ArenaHandle<'a>,
    rkyv::rancor::Error,
>;
pub use cordis_plugin_abi::v1::{
    AbiStatusCode, BoundaryLimits, CodecMask, ContractFingerprint, WireCodec,
};
use rkyv::{Archive, Deserialize as RkyvDeserialize, Serialize as RkyvSerialize};
use serde::{Deserialize, Serialize};

use crate::BoxFuture;
use crate::error::{PluginError, PluginResult};

/// Formal wire result envelope replacing ad-hoc sentinel strings across
/// portable RPC and event lanes.
#[derive(
    Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Archive, RkyvSerialize, RkyvDeserialize,
)]
pub enum WireResult<T, E = PluginError> {
    /// Successful return value.
    Ok(T),
    /// Structured error return value.
    Err(E),
}

/// Validates a CBOR byte stream in a single pass against [`BoundaryLimits`]
/// (max payload size and max nesting depth of 64) before deserializing.
fn validate_cbor_limits(bytes: &[u8], limits: BoundaryLimits) -> PluginResult<()> {
    if bytes.len() > limits.max_payload_bytes {
        return Err(PluginError::with_status(
            AbiStatusCode::QuotaExceeded,
            format!(
                "CBOR payload size {} exceeds limit {}",
                bytes.len(),
                limits.max_payload_bytes
            ),
        ));
    }
    let mut cursor = std::io::Cursor::new(bytes);
    let value: ciborium::Value = ciborium::de::from_reader_with_recursion_limit(
        &mut cursor,
        limits.max_nesting_depth,
    )
    .map_err(|e| {
        PluginError::with_status(AbiStatusCode::InvalidArg, format!("CBOR limit check failed: {e}"))
    })?;
    drop(value);
    Ok(())
}

/// Encodes `value` into a 16-byte aligned [`AbiBytes`] buffer using `codec`.
///
/// For `Rkyv`, `Cbor`, and `Json`, bytes are written directly into an
/// [`AbiBytesWriter`] RC slab without intermediate heap copies.
pub fn encode_portable<T>(codec: WireCodec, value: &T) -> PluginResult<AbiBytes>
where
    T: Serialize + for<'a> rkyv::Serialize<PortableRkyvSerializer<'a>>,
{
    let limits = BoundaryLimits::DEFAULT;
    let bytes = match codec {
        WireCodec::Rkyv => {
            let writer =
                rkyv::api::high::to_bytes_in::<_, rkyv::rancor::Error>(value, AbiBytesWriter::with_capacity(256))
                    .map_err(|e| {
                        PluginError::with_status(
                            AbiStatusCode::InvalidArg,
                            format!("rkyv encode failed: {e}"),
                        )
                    })?;
            writer.finish()
        }
        WireCodec::Cbor => {
            let mut writer = AbiBytesWriter::with_capacity(128);
            ciborium::ser::into_writer(value, &mut writer).map_err(|e| {
                PluginError::with_status(AbiStatusCode::InvalidArg, format!("CBOR encode failed: {e}"))
            })?;
            writer.finish()
        }
        WireCodec::Json => {
            let mut writer = AbiBytesWriter::with_capacity(128);
            serde_json::to_writer(&mut writer, value).map_err(|e| {
                PluginError::with_status(AbiStatusCode::InvalidArg, format!("JSON encode failed: {e}"))
            })?;
            writer.finish()
        }
        WireCodec::Postcard => {
            let buf = postcard::to_allocvec(value).map_err(|e| {
                PluginError::with_status(
                    AbiStatusCode::InvalidArg,
                    format!("postcard encode failed: {e}"),
                )
            })?;
            AbiBytes::from_vec(buf)
        }
    };

    if bytes.len() > limits.max_payload_bytes {
        return Err(PluginError::with_status(
            AbiStatusCode::QuotaExceeded,
            format!(
                "encoded payload size {} exceeds limit {}",
                bytes.len(),
                limits.max_payload_bytes
            ),
        ));
    }
    Ok(bytes)
}

/// Decodes a value from an [`AbiBytes`] buffer using `codec`, enforcing
/// [`BoundaryLimits::DEFAULT`] on payload size and nesting depth.
pub fn decode_portable<T>(codec: WireCodec, bytes: &AbiBytes) -> PluginResult<T>
where
    T: for<'de> Deserialize<'de> + Archive,
    T::Archived: for<'a> rkyv::bytecheck::CheckBytes<
            rkyv::api::high::HighValidator<'a, rkyv::rancor::Error>,
        > + rkyv::Deserialize<T, rkyv::api::high::HighDeserializer<rkyv::rancor::Error>>,
{
    let limits = BoundaryLimits::DEFAULT;
    let slice = bytes.as_slice();
    if slice.len() > limits.max_payload_bytes {
        return Err(PluginError::with_status(
            AbiStatusCode::QuotaExceeded,
            format!(
                "payload size {} exceeds limit {}",
                slice.len(),
                limits.max_payload_bytes
            ),
        ));
    }

    match codec {
        WireCodec::Rkyv => {
            let view = ArchivedView::<T>::access(bytes.clone()).map_err(|e| {
                PluginError::with_status(
                    AbiStatusCode::InvalidArg,
                    format!("rkyv validation failed: {e}"),
                )
            })?;
            rkyv::deserialize::<T, rkyv::rancor::Error>(view.get()).map_err(|e| {
                PluginError::with_status(
                    AbiStatusCode::InvalidArg,
                    format!("rkyv deserialize failed: {e}"),
                )
            })
        }
        WireCodec::Cbor => {
            validate_cbor_limits(slice, limits)?;
            let mut limited = slice.take(limits.max_payload_bytes as u64);
            ciborium::de::from_reader_with_recursion_limit(
                &mut limited,
                limits.max_nesting_depth,
            )
            .map_err(|e| {
                PluginError::with_status(AbiStatusCode::InvalidArg, format!("CBOR decode failed: {e}"))
            })
        }
        WireCodec::Json => serde_json::from_slice(slice).map_err(|e| {
            PluginError::with_status(AbiStatusCode::InvalidArg, format!("JSON decode failed: {e}"))
        }),
        WireCodec::Postcard => postcard::from_bytes(slice).map_err(|e| {
            PluginError::with_status(
                AbiStatusCode::InvalidArg,
                format!("postcard decode failed: {e}"),
            )
        }),
    }
}


/// Validates an `rkyv`-encoded [`AbiBytes`] payload in place and returns a
/// zero-copy [`ArchivedView<T>`] without allocating or deserializing `T`.
pub fn decode_archived<T>(codec: WireCodec, bytes: &AbiBytes) -> PluginResult<ArchivedView<T>>
where
    T: Archive,
    T::Archived: rkyv::Portable
        + for<'a> rkyv::bytecheck::CheckBytes<
            rkyv::api::high::HighValidator<'a, rkyv::rancor::Error>,
        >,
{
    if codec != WireCodec::Rkyv {
        return Err(PluginError::with_status(
            AbiStatusCode::CodecUnsupported,
            format!("decode_archived requires WireCodec::Rkyv, got {codec:?}"),
        ));
    }
    let limits = BoundaryLimits::DEFAULT;
    if bytes.len() > limits.max_payload_bytes {
        return Err(PluginError::with_status(
            AbiStatusCode::QuotaExceeded,
            format!(
                "payload size {} exceeds limit {}",
                bytes.len(),
                limits.max_payload_bytes
            ),
        ));
    }
    ArchivedView::<T>::access(bytes.clone()).map_err(|e| {
        PluginError::with_status(
            AbiStatusCode::InvalidArg,
            format!("rkyv validation failed: {e}"),
        )
    })
}

/// Server-side dispatch interface implemented by `#[cordis_service(portable)]`
/// service facades.
pub trait PortableDispatch: Send + Sync + 'static {
    /// Returns the set of wire codecs supported by this portable service.
    fn codec_mask(&self) -> CodecMask;

    /// Dispatches a portable method invocation encoded in `codec`.
    fn dispatch_portable(
        &self,
        method: String,
        codec: WireCodec,
        payload: AbiBytes,
    ) -> BoxFuture<'static, PluginResult<AbiBytes>>;

    /// Dispatches a portable method invocation with an optional host [`crate::Context`]
    /// so `CordisFfiTransfer` return values (such as [`crate::CordisStreamRx<T>`])
    /// can be bridged to host stream handles automatically.
    fn dispatch_portable_with_ctx(
        &self,
        _ctx: Option<&crate::Context>,
        method: String,
        codec: WireCodec,
        payload: AbiBytes,
    ) -> BoxFuture<'static, PluginResult<AbiBytes>> {
        self.dispatch_portable(method, codec, payload)
    }
}

/// Client-side async-only portable service transport (`invoke_sync` removed per AP-65).
pub trait PortableTransport: Send + Sync + 'static {
    /// Returns the preferred wire codec negotiated with the target service.
    fn negotiate_codec(&self, service: &str, fingerprint: ContractFingerprint)
        -> PluginResult<WireCodec>;

    /// Invokes a remote portable service with raw codec-tagged [`AbiBytes`].
    fn invoke_raw_async(
        &self,
        service: &str,
        fingerprint: ContractFingerprint,
        codec: WireCodec,
        method: &str,
        payload: AbiBytes,
    ) -> BoxFuture<'static, PluginResult<(WireCodec, AbiBytes)>>;

    /// Returns the caller [`crate::Context`] bound to this transport when available,
    /// enabling automatic materialization of `CordisFfiTransfer` return values
    /// (such as [`crate::CordisStreamRx<T>`]).
    fn host_context(&self) -> Option<crate::Context> {
        None
    }
}

/// Extension methods on `dyn PortableTransport` for typed async invocation.
pub trait PortableTransportExt {
    /// Encodes `request` using the negotiated codec and invokes `method` asynchronously.
    fn invoke_async<Req>(
        &self,
        service: &str,
        fingerprint: ContractFingerprint,
        method: &str,
        request: &Req,
    ) -> BoxFuture<'static, PluginResult<(WireCodec, AbiBytes)>>
    where
        Req: Serialize
            + for<'a> rkyv::Serialize<PortableRkyvSerializer<'a>>;
}

impl<T: PortableTransport + ?Sized> PortableTransportExt for T {
    fn invoke_async<Req>(
        &self,
        service: &str,
        fingerprint: ContractFingerprint,
        method: &str,
        request: &Req,
    ) -> BoxFuture<'static, PluginResult<(WireCodec, AbiBytes)>>
    where
        Req: Serialize
            + for<'a> rkyv::Serialize<PortableRkyvSerializer<'a>>,
    {
        let codec = match self.negotiate_codec(service, fingerprint) {
            Ok(c) => c,
            Err(e) => return Box::pin(async move { Err(e) }),
        };
        let payload = match encode_portable(codec, request) {
            Ok(p) => p,
            Err(e) => return Box::pin(async move { Err(e) }),
        };
        self.invoke_raw_async(service, fingerprint, codec, method, payload)
    }
}


/// Autoref-specialized return-value encoder used by `#[cordis_service(portable)]`
/// so both standard serializable types and [`crate::CordisStreamRx<T>`] work
/// seamlessly without manual `AbiStreamRxHandle` boilerplate.
#[doc(hidden)]
pub struct PortableReturnEncoder<T>(core::marker::PhantomData<fn() -> T>);

impl<T> PortableReturnEncoder<T> {
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self(core::marker::PhantomData)
    }
}

impl<T> Default for PortableReturnEncoder<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> PortableReturnEncoder<crate::CordisStreamRx<T>>
where
    T: Send + 'static + Serialize + for<'a> rkyv::Serialize<PortableRkyvSerializer<'a>>,
{
    pub fn encode_return(
        &self,
        ctx: Option<&crate::Context>,
        codec: WireCodec,
        result: PluginResult<crate::CordisStreamRx<T>>,
    ) -> PluginResult<AbiBytes> {
        let wire: WireResult<crate::AbiStreamRxHandle, PluginError> = match result {
            Ok(rx) => WireResult::Ok(rx.into_abi_with_ctx(ctx, codec)?),
            Err(err) => WireResult::Err(err),
        };
        encode_portable(codec, &wire)
    }
}

/// Fallback trait for [`PortableReturnEncoder`] covering all ordinary portable types.
#[doc(hidden)]
pub trait PortableReturnEncoderFallback<T> {
    fn encode_return(
        &self,
        ctx: Option<&crate::Context>,
        codec: WireCodec,
        result: PluginResult<T>,
    ) -> PluginResult<AbiBytes>;
}

impl<T> PortableReturnEncoderFallback<T> for &PortableReturnEncoder<T>
where
    T: Serialize + for<'a> rkyv::Serialize<PortableRkyvSerializer<'a>>,
{
    fn encode_return(
        &self,
        _ctx: Option<&crate::Context>,
        codec: WireCodec,
        result: PluginResult<T>,
    ) -> PluginResult<AbiBytes> {
        let wire: WireResult<T, PluginError> = match result {
            Ok(v) => WireResult::Ok(v),
            Err(e) => WireResult::Err(e),
        };
        encode_portable(codec, &wire)
    }
}

/// Autoref-specialized return-value decoder used by `#[cordis_service(portable)]`
/// client proxies to materialize [`crate::CordisStreamRx<T>`] via
/// [`crate::CordisFfiTransfer::from_abi`] or decode standard portable values.
#[doc(hidden)]
pub struct PortableReturnDecoder<T>(core::marker::PhantomData<fn() -> T>);

impl<T> PortableReturnDecoder<T> {
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self(core::marker::PhantomData)
    }
}

impl<T> Default for PortableReturnDecoder<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: 'static> PortableReturnDecoder<crate::CordisStreamRx<T>> {
    pub fn decode_return(
        &self,
        ctx: Option<&crate::Context>,
        codec: WireCodec,
        bytes: &AbiBytes,
    ) -> PluginResult<WireResult<crate::CordisStreamRx<T>, PluginError>> {
        match decode_portable::<WireResult<crate::AbiStreamRxHandle, PluginError>>(codec, bytes)? {
            WireResult::Ok(handle) => {
                let ctx = ctx.ok_or_else(|| {
                    PluginError::with_status(
                        AbiStatusCode::Unavailable,
                        "cannot materialize CordisStreamRx without an active Context on PortableTransport",
                    )
                })?;
                let rx = <crate::CordisStreamRx<T> as crate::CordisFfiTransfer>::from_abi(handle, ctx)?;
                Ok(WireResult::Ok(rx))
            }
            WireResult::Err(err) => Ok(WireResult::Err(err)),
        }
    }
}

/// Fallback trait for [`PortableReturnDecoder`] covering all ordinary portable types.
#[doc(hidden)]
pub trait PortableReturnDecoderFallback<T> {
    fn decode_return(
        &self,
        ctx: Option<&crate::Context>,
        codec: WireCodec,
        bytes: &AbiBytes,
    ) -> PluginResult<WireResult<T, PluginError>>;
}

impl<T> PortableReturnDecoderFallback<T> for &PortableReturnDecoder<T>
where
    T: for<'de> Deserialize<'de> + Archive,
    T::Archived: for<'a> rkyv::bytecheck::CheckBytes<
            rkyv::api::high::HighValidator<'a, rkyv::rancor::Error>,
        > + rkyv::Deserialize<T, rkyv::api::high::HighDeserializer<rkyv::rancor::Error>>,
{
    fn decode_return(
        &self,
        _ctx: Option<&crate::Context>,
        codec: WireCodec,
        bytes: &AbiBytes,
    ) -> PluginResult<WireResult<T, PluginError>> {
        decode_portable::<WireResult<T, PluginError>>(codec, bytes)
    }
}
