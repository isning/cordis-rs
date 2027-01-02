//! Bidirectional fallible FFI transfer (`CordisFfiTransfer`), `ServiceReturn`,
//! `AbiSlice<'a, T>`, and pure-data `AbiStreamRxHandle`.
//!
//! Deliberately omits `usize` and `isize` implementations (portable wire
//! contracts must use fixed-width `u32`/`u64`/`i32`/`i64`).

use core::marker::PhantomData;

use cordis_plugin_abi::bytes::{AbiBytes, AbiStr};
use cordis_plugin_abi::v1::{AbiOutcome, AbiStatusCode, WireCodec};
use rkyv::{Archive, Deserialize as RkyvDeserialize, Serialize as RkyvSerialize};
use serde::{Deserialize, Serialize};

use crate::Context;
use crate::error::{PluginError, PluginResult, ServiceError};

/// Synchronous borrowed slice passed across native FFI calls without copying.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct AbiSlice<'a, T> {
    /// Non-null pointer when `len > 0`.
    ptr: *const T,
    /// Number of elements.
    len: usize,
    _marker: PhantomData<&'a [T]>,
}

impl<'a, T> AbiSlice<'a, T> {
    /// Wraps a Rust slice into an [`AbiSlice`].
    #[must_use]
    pub const fn from_slice(slice: &'a [T]) -> Self {
        Self {
            ptr: slice.as_ptr(),
            len: slice.len(),
            _marker: PhantomData,
        }
    }

    /// Constructs an [`AbiSlice`] from a raw pointer and element count.
    ///
    /// # Safety
    /// When `len > 0`, `ptr` must be valid for reads of `len` initialized `T`
    /// elements for the entire lifetime `'a`, aligned to `align_of::<T>()`,
    /// within a single allocated object of at most `isize::MAX` bytes, and not
    /// mutated for the duration of `'a`.
    #[must_use]
    pub const unsafe fn from_raw_parts(ptr: *const T, len: usize) -> Self {
        Self {
            ptr,
            len,
            _marker: PhantomData,
        }
    }

    /// Returns the underlying raw pointer.
    #[must_use]
    pub const fn as_ptr(&self) -> *const T {
        self.ptr
    }

    /// Returns the number of elements in this slice.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.len
    }

    /// Returns `true` if this slice contains zero elements.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Reconstructs a borrowed Rust slice after validating non-nullness,
    /// alignment, `isize::MAX` byte bound, and address-space non-wraparound.
    pub fn as_slice(&self) -> PluginResult<&'a [T]> {
        if self.len == 0 {
            return Ok(&[]);
        }
        if self.ptr.is_null() {
            return Err(PluginError::with_status(
                AbiStatusCode::InvalidArg,
                "AbiSlice has null pointer with non-zero length",
            ));
        }
        if !(self.ptr as usize).is_multiple_of(core::mem::align_of::<T>()) {
            return Err(PluginError::with_status(
                AbiStatusCode::InvalidArg,
                "AbiSlice pointer is misaligned",
            ));
        }
        let Some(byte_len) = self.len.checked_mul(core::mem::size_of::<T>()) else {
            return Err(PluginError::with_status(
                AbiStatusCode::InvalidArg,
                "AbiSlice byte length overflows usize",
            ));
        };
        if byte_len > isize::MAX as usize || (self.ptr as usize).checked_add(byte_len).is_none() {
            return Err(PluginError::with_status(
                AbiStatusCode::InvalidArg,
                "AbiSlice byte range exceeds isize::MAX or wraps address space",
            ));
        }
        // SAFETY: Constructor upheld validity/lifetime `'a`; non-null, alignment,
        // `isize::MAX`, and non-wraparound are verified above.
        Ok(unsafe { core::slice::from_raw_parts(self.ptr, self.len) })
    }
}

/// Pure-data stream receiver handle transferred across FFI/portable boundaries
/// without TLS side-channels.
#[repr(C)]
#[cfg_attr(not(target_arch = "wasm32"), stabby::stabby)]
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    Archive,
    RkyvSerialize,
    RkyvDeserialize,
)]
pub struct AbiStreamRxHandle {
    /// Host-managed stream receiver handle ID.
    pub rx_handle: u64,
    /// Single-use in-transit claim token (`0` when locally attached without export).
    pub transfer_token: u64,
    /// Negotiated wire codec for frames on this stream.
    pub codec: u8,
}

impl AbiStreamRxHandle {
    /// Creates a new [`AbiStreamRxHandle`] without an in-transit transfer token.
    #[must_use]
    pub const fn new(rx_handle: u64, codec: WireCodec) -> Self {
        Self {
            rx_handle,
            transfer_token: 0,
            codec: codec.bit(),
        }
    }

    /// Creates a new [`AbiStreamRxHandle`] carrying an explicit single-use
    /// `transfer_token` returned by stream export.
    #[must_use]
    pub const fn with_token(rx_handle: u64, transfer_token: u64, codec: WireCodec) -> Self {
        Self {
            rx_handle,
            transfer_token,
            codec: codec.bit(),
        }
    }

    /// Parses the wire codec bit strictly.
    pub fn wire_codec(self) -> PluginResult<WireCodec> {
        WireCodec::from_single_bit(self.codec).ok_or_else(|| {
            PluginError::with_status(
                AbiStatusCode::CodecUnsupported,
                format!("invalid stream wire codec bit: {:#04x}", self.codec),
            )
        })
    }
}

/// Bidirectional fallible value conversion across Cordis FFI boundaries.
pub trait CordisFfiTransfer: Sized {
    /// Stable ABI representation of `Self`.
    type Abi;

    /// Compile-time structural layout identifier used for ABI verification.
    const ABI_LAYOUT_TAG: &'static str;

    /// Converts `self` into its ABI representation (fallible).
    fn into_abi(self) -> PluginResult<Self::Abi>;

    /// Reconstructs `Self` from its ABI representation using `ctx` (fallible).
    fn from_abi(abi: Self::Abi, ctx: &Context) -> PluginResult<Self>;
}

macro_rules! impl_primitive_transfer {
    ($($ty:ty => $tag:literal),* $(,)?) => {
        $(
            impl CordisFfiTransfer for $ty {
                type Abi = $ty;
                const ABI_LAYOUT_TAG: &'static str = $tag;

                #[inline]
                fn into_abi(self) -> PluginResult<Self::Abi> {
                    Ok(self)
                }

                #[inline]
                fn from_abi(abi: Self::Abi, _ctx: &Context) -> PluginResult<Self> {
                    Ok(abi)
                }
            }
        )*
    };
}

impl_primitive_transfer!(
    () => "unit",
    bool => "bool",
    i8 => "i8",
    i16 => "i16",
    i32 => "i32",
    i64 => "i64",
    u8 => "u8",
    u16 => "u16",
    u32 => "u32",
    u64 => "u64",
    f32 => "f32",
    f64 => "f64",
);

impl CordisFfiTransfer for AbiBytes {
    type Abi = AbiBytes;
    const ABI_LAYOUT_TAG: &'static str = "AbiBytes";

    fn into_abi(self) -> PluginResult<Self::Abi> {
        Ok(self)
    }

    fn from_abi(abi: Self::Abi, _ctx: &Context) -> PluginResult<Self> {
        Ok(abi)
    }
}

impl CordisFfiTransfer for AbiStr {
    type Abi = AbiStr;
    const ABI_LAYOUT_TAG: &'static str = "AbiStr";

    fn into_abi(self) -> PluginResult<Self::Abi> {
        Ok(self)
    }

    fn from_abi(abi: Self::Abi, _ctx: &Context) -> PluginResult<Self> {
        Ok(abi)
    }
}

impl CordisFfiTransfer for String {
    type Abi = AbiStr;
    const ABI_LAYOUT_TAG: &'static str = "String:AbiStr";

    fn into_abi(self) -> PluginResult<Self::Abi> {
        Ok(AbiStr::from_string(self))
    }

    fn from_abi(abi: Self::Abi, _ctx: &Context) -> PluginResult<Self> {
        Ok(abi.as_str().to_owned())
    }
}

impl CordisFfiTransfer for Vec<u8> {
    type Abi = AbiBytes;
    const ABI_LAYOUT_TAG: &'static str = "Vec<u8>:AbiBytes";

    fn into_abi(self) -> PluginResult<Self::Abi> {
        Ok(AbiBytes::from_vec(self))
    }

    fn from_abi(abi: Self::Abi, _ctx: &Context) -> PluginResult<Self> {
        Ok(abi.to_vec())
    }
}

impl<T: CordisFfiTransfer> CordisFfiTransfer for PluginResult<T> {
    type Abi = AbiOutcome<T::Abi>;
    const ABI_LAYOUT_TAG: &'static str = "Result<T,PluginError>:AbiOutcome";

    fn into_abi(self) -> PluginResult<Self::Abi> {
        match self {
            Ok(v) => Ok(AbiOutcome::Ok(v.into_abi()?)),
            Err(e) => Ok(AbiOutcome::Err(e.to_abi_error())),
        }
    }

    fn from_abi(abi: Self::Abi, ctx: &Context) -> PluginResult<Self> {
        match abi {
            AbiOutcome::Ok(v) => Ok(Ok(T::from_abi(v, ctx)?)),
            AbiOutcome::Err(e) => Ok(Err(PluginError::from(e))),
            AbiOutcome::Panicked(diag) => Ok(Err(PluginError::with_status(
                AbiStatusCode::Internal,
                format!("remote plugin panicked: {}", diag.as_str()),
            ))),
        }
    }
}

/// Type-system abstraction unifying fallible `PluginResult<T>` /
/// `Result<T, ServiceError>` service method return types without macro AST
/// string matching.
pub trait ServiceReturn: Sized {
    /// Success payload type transmitted over the wire.
    type Ok;

    /// Converts a method return value into `PluginResult<Self::Ok>`.
    fn into_result(self) -> PluginResult<<Self as ServiceReturn>::Ok>;

    /// Reconstructs `Self` from a decoded success value.
    fn from_ok(ok: <Self as ServiceReturn>::Ok) -> Self;

    /// Reconstructs `Self` from a transport/remote error.
    fn from_err(err: PluginError) -> Self;
}

impl<T> ServiceReturn for PluginResult<T> {
    type Ok = T;

    #[inline]
    fn into_result(self) -> PluginResult<<Self as ServiceReturn>::Ok> {
        self
    }

    #[inline]
    fn from_ok(ok: <Self as ServiceReturn>::Ok) -> Self {
        Ok(ok)
    }

    #[inline]
    fn from_err(err: PluginError) -> Self {
        Err(err)
    }
}

impl<T> ServiceReturn for Result<T, ServiceError> {
    type Ok = T;

    #[inline]
    fn into_result(self) -> PluginResult<<Self as ServiceReturn>::Ok> {
        self.map_err(PluginError::from)
    }

    #[inline]
    fn from_ok(ok: <Self as ServiceReturn>::Ok) -> Self {
        Ok(ok)
    }

    #[inline]
    fn from_err(err: PluginError) -> Self {
        Err(ServiceError::from(err))
    }
}
