//! Multi-codec Portable transport (`rkyv`, `CBOR`, `JSON`) and Wasm Component
//! guest backend targeting the fixed `cordis:plugin@0.2.0` WIT world.
//!
//! Enables unmodified Rust plugin crates (`#[cordis_data]`, `#[cordis_service]`,
//! `#[cordis_plugin]`) to negotiate `rkyv` zero-copy-read with Rust hosts/peers
//! and automatically fall back to universal `CBOR`/`JSON` with non-Rust peers.

use std::future::Future;
use std::ops::Deref;
use std::pin::Pin;
use std::sync::Arc;

use crate::{Context, PluginError};

/// Wire codec supported by the Cordis `Portable` lane (`cordis:plugin@0.2.0`).
/// Maximum allowed payload size (16 MiB) for untrusted portable wire decoding.
pub const MAX_PORTABLE_PAYLOAD_BYTES: usize = 16 * 1024 * 1024;
/// Maximum allowed container nesting depth for CBOR decoding.
const MAX_CBOR_DEPTH: usize = 64;
/// Maximum allowed nesting depth for postcard decoding.
const MAX_POSTCARD_DEPTH: usize = 64;

pub(crate) fn check_payload_size(bytes: &[u8]) -> Result<(), PluginError> {
    if bytes.len() > MAX_PORTABLE_PAYLOAD_BYTES {
        return Err(PluginError::with_code(
            "cordis/payload-too-large",
            format!(
                "portable payload of {} bytes exceeds limit of {MAX_PORTABLE_PAYLOAD_BYTES} bytes",
                bytes.len()
            ),
        ));
    }
    Ok(())
}

fn read_cbor_uint(bytes: &[u8], pos: &mut usize, ai: u8) -> Result<u64, PluginError> {
    let err = |msg: &str| PluginError::with_code("cordis/cbor-decode", msg);
    match ai {
        0..=23 => Ok(u64::from(ai)),
        24 => {
            let b = *bytes.get(*pos).ok_or_else(|| err("truncated CBOR u8"))?;
            *pos += 1;
            Ok(u64::from(b))
        }
        25 => {
            let end = pos.checked_add(2).ok_or_else(|| err("CBOR offset overflow"))?;
            let slice = bytes.get(*pos..end).ok_or_else(|| err("truncated CBOR u16"))?;
            *pos = end;
            Ok(u64::from(u16::from_be_bytes([slice[0], slice[1]])))
        }
        26 => {
            let end = pos.checked_add(4).ok_or_else(|| err("CBOR offset overflow"))?;
            let slice = bytes.get(*pos..end).ok_or_else(|| err("truncated CBOR u32"))?;
            *pos = end;
            Ok(u64::from(u32::from_be_bytes([
                slice[0], slice[1], slice[2], slice[3],
            ])))
        }
        27 => {
            let end = pos.checked_add(8).ok_or_else(|| err("CBOR offset overflow"))?;
            let slice = bytes.get(*pos..end).ok_or_else(|| err("truncated CBOR u64"))?;
            *pos = end;
            Ok(u64::from_be_bytes([
                slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
            ]))
        }
        _ => Err(err("invalid CBOR additional info")),
    }
}

/// Zero-dependency iterative RFC 8949 CBOR depth & well-formedness pre-validator.
///
/// Runs in O(bytes.len()) time and O(max_depth) heap space with zero recursion,
/// preventing stack-overflow DoS from deeply nested untrusted CBOR payloads
/// before invoking `ciborium::from_reader`.
fn validate_cbor_depth_iterative(bytes: &[u8], max_depth: usize) -> Result<(), PluginError> {
    enum Frame {
        Definite(u64),
        IndefiniteArray,
        IndefiniteMap { expecting_value: bool },
        Tag,
    }

    let err = |msg: &str| PluginError::with_code("cordis/cbor-decode", msg);
    if bytes.is_empty() {
        return Err(err("empty CBOR payload"));
    }

    let mut pos = 0usize;
    let mut stack: Vec<Frame> = Vec::new();
    let mut top_done = false;

    let complete_item = |stack: &mut Vec<Frame>, top_done: &mut bool| {
        loop {
            match stack.last_mut() {
                None => {
                    *top_done = true;
                    break;
                }
                Some(Frame::Tag) => {
                    stack.pop();
                }
                Some(Frame::Definite(rem)) => {
                    *rem -= 1;
                    if *rem == 0 {
                        stack.pop();
                    } else {
                        break;
                    }
                }
                Some(Frame::IndefiniteArray) => break,
                Some(Frame::IndefiniteMap { expecting_value }) => {
                    *expecting_value = !*expecting_value;
                    break;
                }
            }
        }
    };

    while !top_done {
        let initial = *bytes
            .get(pos)
            .ok_or_else(|| err("truncated CBOR payload"))?;
        pos += 1;

        if initial == 0xff {
            match stack.last() {
                Some(Frame::IndefiniteArray)
                | Some(Frame::IndefiniteMap {
                    expecting_value: false,
                }) => {
                    stack.pop();
                    complete_item(&mut stack, &mut top_done);
                    continue;
                }
                _ => return Err(err("unexpected CBOR break code")),
            }
        }

        let major = initial >> 5;
        let ai = initial & 0x1f;

        match major {
            0 | 1 => {
                if ai == 31 {
                    return Err(err("indefinite length not allowed for CBOR integer"));
                }
                let _ = read_cbor_uint(bytes, &mut pos, ai)?;
                complete_item(&mut stack, &mut top_done);
            }
            2 | 3 => {
                if ai == 31 {
                    loop {
                        let b = *bytes
                            .get(pos)
                            .ok_or_else(|| err("unterminated indefinite CBOR string"))?;
                        pos += 1;
                        if b == 0xff {
                            break;
                        }
                        let chunk_major = b >> 5;
                        let chunk_ai = b & 0x1f;
                        if chunk_major != major || chunk_ai == 31 {
                            return Err(err("invalid chunk in indefinite CBOR string"));
                        }
                        let len = read_cbor_uint(bytes, &mut pos, chunk_ai)?;
                        let len = usize::try_from(len)
                            .map_err(|_| err("CBOR string chunk length overflow"))?;
                        pos = pos
                            .checked_add(len)
                            .filter(|&end| end <= bytes.len())
                            .ok_or_else(|| err("truncated CBOR string chunk"))?;
                    }
                } else {
                    let len = read_cbor_uint(bytes, &mut pos, ai)?;
                    let len =
                        usize::try_from(len).map_err(|_| err("CBOR string length overflow"))?;
                    pos = pos
                        .checked_add(len)
                        .filter(|&end| end <= bytes.len())
                        .ok_or_else(|| err("truncated CBOR string"))?;
                }
                complete_item(&mut stack, &mut top_done);
            }
            4 => {
                if ai == 31 {
                    if stack.len() >= max_depth {
                        return Err(PluginError::with_code(
                            "cordis/cbor-decode",
                            format!("CBOR nesting depth exceeds limit of {max_depth}"),
                        ));
                    }
                    stack.push(Frame::IndefiniteArray);
                } else {
                    let len = read_cbor_uint(bytes, &mut pos, ai)?;
                    if stack.len() >= max_depth {
                        return Err(PluginError::with_code(
                            "cordis/cbor-decode",
                            format!("CBOR nesting depth exceeds limit of {max_depth}"),
                        ));
                    }
                    if len == 0 {
                        complete_item(&mut stack, &mut top_done);
                    } else {
                        stack.push(Frame::Definite(len));
                    }
                }
            }
            5 => {
                if ai == 31 {
                    if stack.len() >= max_depth {
                        return Err(PluginError::with_code(
                            "cordis/cbor-decode",
                            format!("CBOR nesting depth exceeds limit of {max_depth}"),
                        ));
                    }
                    stack.push(Frame::IndefiniteMap {
                        expecting_value: false,
                    });
                } else {
                    let pairs = read_cbor_uint(bytes, &mut pos, ai)?;
                    if stack.len() >= max_depth {
                        return Err(PluginError::with_code(
                            "cordis/cbor-decode",
                            format!("CBOR nesting depth exceeds limit of {max_depth}"),
                        ));
                    }
                    if pairs == 0 {
                        complete_item(&mut stack, &mut top_done);
                    } else {
                        let items = pairs
                            .checked_mul(2)
                            .ok_or_else(|| err("CBOR map length overflow"))?;
                        stack.push(Frame::Definite(items));
                    }
                }
            }
            6 => {
                if ai == 31 {
                    return Err(err("indefinite length not allowed for CBOR tag"));
                }
                let _ = read_cbor_uint(bytes, &mut pos, ai)?;
                if stack.len() >= max_depth {
                    return Err(PluginError::with_code(
                        "cordis/cbor-decode",
                        format!("CBOR nesting depth exceeds limit of {max_depth}"),
                    ));
                }
                stack.push(Frame::Tag);
            }
            7 => {
                match ai {
                    0..=23 => {}
                    24 => {
                        let simple = *bytes
                            .get(pos)
                            .ok_or_else(|| err("truncated CBOR simple value"))?;
                        pos += 1;
                        // RFC 8949 §3.3: simple values 0..=31 MUST NOT use the
                        // 1-byte form (0xf8 0x00..=0x1f).
                        if simple < 32 {
                            return Err(err("invalid CBOR 1-byte simple value (< 32)"));
                        }
                    }
                    25 => {
                        pos = pos
                            .checked_add(2)
                            .filter(|&end| end <= bytes.len())
                            .ok_or_else(|| err("truncated CBOR f16"))?;
                    }
                    26 => {
                        pos = pos
                            .checked_add(4)
                            .filter(|&end| end <= bytes.len())
                            .ok_or_else(|| err("truncated CBOR f32"))?;
                    }
                    27 => {
                        pos = pos
                            .checked_add(8)
                            .filter(|&end| end <= bytes.len())
                            .ok_or_else(|| err("truncated CBOR f64"))?;
                    }
                    _ => return Err(err("invalid CBOR simple/float additional info")),
                }
                complete_item(&mut stack, &mut top_done);
            }
            _ => unreachable!("3-bit CBOR major type"),
        }
    }

    if pos != bytes.len() {
        return Err(err("unexpected trailing bytes in CBOR payload"));
    }
    Ok(())
}

/// Negotiated portable wire codec used for cross-language and Wasm calls.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WireCodec {
    /// Zero-copy-deserialization Rust-to-Rust format (`rkyv` + `bytecheck`).
    Rkyv,
    /// Universal compact binary format (`CBOR`).
    Cbor,
    /// Universal self-describing text format (`JSON`).
    Json,
    /// Compact Rust-friendly binary format (`postcard`).
    Postcard,
}

impl WireCodec {
    /// Canonical codec string identifier matching `cordis-executor::CodecId`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Rkyv => "rkyv",
            Self::Cbor => "cbor",
            Self::Json => "json",
            Self::Postcard => "postcard",
        }
    }

    /// Parse a canonical codec identifier.
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "rkyv" => Some(Self::Rkyv),
            "cbor" => Some(Self::Cbor),
            "json" => Some(Self::Json),
            "postcard" => Some(Self::Postcard),
            _ => None,
        }
    }

    /// Converts a `c_abi_v1::CODEC_*` tag byte into a [`WireCodec`].
    #[must_use]
    pub const fn from_abi_tag(tag: u8) -> Option<Self> {
        use cordis_plugin_abi::c_abi_v1;
        match tag {
            c_abi_v1::CODEC_RKYV => Some(Self::Rkyv),
            c_abi_v1::CODEC_CBOR => Some(Self::Cbor),
            c_abi_v1::CODEC_JSON => Some(Self::Json),
            c_abi_v1::CODEC_POSTCARD => Some(Self::Postcard),
            _ => None,
        }
    }

    /// Returns the `c_abi_v1::CODEC_*` tag byte for this codec.
    #[must_use]
    pub const fn to_abi_tag(self) -> u8 {
        use cordis_plugin_abi::c_abi_v1;
        match self {
            Self::Rkyv => c_abi_v1::CODEC_RKYV,
            Self::Cbor => c_abi_v1::CODEC_CBOR,
            Self::Json => c_abi_v1::CODEC_JSON,
            Self::Postcard => c_abi_v1::CODEC_POSTCARD,
        }
    }

    /// Returns the `c_abi_v1::CODEC_BIT_*` single-bit capability mask for this codec.
    #[must_use]
    pub const fn to_bit(self) -> u8 {
        use cordis_plugin_abi::c_abi_v1;
        match self {
            Self::Rkyv => c_abi_v1::CODEC_BIT_RKYV,
            Self::Cbor => c_abi_v1::CODEC_BIT_CBOR,
            Self::Json => c_abi_v1::CODEC_BIT_JSON,
            Self::Postcard => c_abi_v1::CODEC_BIT_POSTCARD,
        }
    }

    /// Selects the highest-priority codec present in `mask`
    /// (`Rkyv -> Postcard -> Cbor -> Json`).
    #[must_use]
    pub const fn select_from_mask(mask: u8) -> Option<Self> {
        use cordis_plugin_abi::c_abi_v1;
        if mask & c_abi_v1::CODEC_BIT_RKYV != 0 {
            Some(Self::Rkyv)
        } else if mask & c_abi_v1::CODEC_BIT_POSTCARD != 0 {
            Some(Self::Postcard)
        } else if mask & c_abi_v1::CODEC_BIT_CBOR != 0 {
            Some(Self::Cbor)
        } else if mask & c_abi_v1::CODEC_BIT_JSON != 0 {
            Some(Self::Json)
        } else {
            None
        }
    }
}

/// `#[repr(C)]` ABI-stable 16-byte-aligned byte buffer with `O(1)` pointer
/// ownership transfer and allocator-affine drop function across `cdylib`
/// boundaries.
#[repr(C)]
pub struct AbiAlignedBytes16 {
    pub(crate) ptr: *const u8,
    pub(crate) len: usize,
    pub(crate) owner: *const core::ffi::c_void,
    pub(crate) drop_fn: Option<extern "C" fn(*const core::ffi::c_void)>,
}

// SAFETY: `AbiAlignedBytes16` uniquely owns a reference-counted immutable byte
// buffer paired with its originating allocator's `drop_fn`.
unsafe impl Send for AbiAlignedBytes16 {}
// SAFETY: `AbiAlignedBytes16` exposes only immutable `&[u8]` access.
unsafe impl Sync for AbiAlignedBytes16 {}

impl AbiAlignedBytes16 {
    /// Returns the immutable byte slice referenced by this ABI handle.
    #[inline]
    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        if self.len == 0 || self.ptr.is_null() || self.len > isize::MAX as usize {
            &[]
        } else {
            // SAFETY: Non-null pointer valid for `self.len` immutable bytes until `Drop`.
            unsafe { core::slice::from_raw_parts(self.ptr, self.len) }
        }
    }
}

impl Drop for AbiAlignedBytes16 {
    fn drop(&mut self) {
        if let Some(drop_fn) = self.drop_fn.take()
            && !self.owner.is_null()
        {
            let owner = core::mem::replace(&mut self.owner, core::ptr::null());
            self.ptr = core::ptr::null();
            self.len = 0;
            drop_fn(owner);
        }
    }
}

enum AlignedBytes16Backing {
    AlignedVec(rkyv::util::AlignedVec<16>),
    OwnedVec(Vec<u8>),
    #[cfg(feature = "host-static")]
    SharedSlice(Arc<[u8]>),
    #[cfg(not(target_arch = "wasm32"))]
    AbiOwned(cordis_plugin_abi::stabby_v1::AbiOwnedBytes),
    Ffi(AbiAlignedBytes16),
    /// Erased external `WireBytes::Owned` buffer whose `AsRef<[u8]>` impl is
    /// not guaranteed pointer-stable/immutable by the type system.
    #[cfg(feature = "host-static")]
    ErasedShared(Arc<dyn AsRef<[u8]> + Send + Sync>),
}

impl AlignedBytes16Backing {
    #[inline]
    fn as_slice(&self) -> &[u8] {
        match self {
            Self::AlignedVec(vec) => vec.as_slice(),
            Self::OwnedVec(vec) => vec.as_slice(),
            #[cfg(feature = "host-static")]
            Self::SharedSlice(slice) => slice.as_ref(),
            #[cfg(not(target_arch = "wasm32"))]
            Self::AbiOwned(bytes) => bytes.as_slice(),
            Self::Ffi(abi) => abi.as_slice(),
            #[cfg(feature = "host-static")]
            Self::ErasedShared(shared) => (**shared).as_ref(),
        }
    }

    #[inline]
    fn is_trusted_immutable(&self) -> bool {
        #[cfg(feature = "host-static")]
        {
            !matches!(self, Self::ErasedShared(_))
        }
        #[cfg(not(feature = "host-static"))]
        {
            true
        }
    }
}

impl AsRef<[u8]> for AlignedBytes16Backing {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl core::fmt::Debug for AlignedBytes16Backing {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let slice = self.as_slice();
        f.debug_struct("AlignedBytes16")
            .field("len", &slice.len())
            .field(
                "aligned_16",
                &(slice.is_empty() || (slice.as_ptr() as usize).is_multiple_of(16)),
            )
            .finish()
    }
}

extern "C" fn drop_aligned_bytes16_owner(owner: *const core::ffi::c_void) {
    if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if !owner.is_null() {
            // SAFETY: `owner` was created by `Arc::into_raw` on `Arc<AlignedBytes16Backing>`
            // in this same allocator/crate instance.
            unsafe {
                drop(Arc::from_raw(owner as *const AlignedBytes16Backing));
            }
        }
    })) {
        crate::__private::drop_panic_payload(payload);
    }
}

#[cfg(not(target_arch = "wasm32"))]
extern "C" fn drop_aligned_vec_16_abi(ptr: *mut u8, len: usize, cap: usize, align: usize) {
    if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if align == 16
            && cap > 0
            && len <= cap
            && let Some(nn) = core::ptr::NonNull::new(ptr)
        {
            // SAFETY: Allocated by `rkyv::util::AlignedVec::<16>` in this allocator
            // and decomposed via `AlignedVec::into_parts`.
            unsafe {
                drop(rkyv::util::AlignedVec::<16>::from_parts(nn, len, cap));
            }
        }
    })) {
        crate::__private::drop_panic_payload(payload);
    }
}

/// 16-byte-aligned shared byte buffer preserving alignment for zero-copy
/// `rkyv::access` validation across `PortableTransport`, `AbiOwnedBytes`,
/// `CordisFfiTransfer`, and `cordis_core::event::WireBytes::Owned`.
#[derive(Clone, Debug)]
pub struct AlignedBytes16(Arc<AlignedBytes16Backing>);

impl AlignedBytes16 {
    /// Creates an empty zero-allocation [`AlignedBytes16`].
    #[must_use]
    pub fn empty() -> Self {
        static EMPTY: std::sync::OnceLock<Arc<AlignedBytes16Backing>> = std::sync::OnceLock::new();
        Self(Arc::clone(EMPTY.get_or_init(|| {
            Arc::new(AlignedBytes16Backing::AlignedVec(
                rkyv::util::AlignedVec::<16>::new(),
            ))
        })))
    }

    /// Wraps an already-aligned `rkyv::util::AlignedVec<16>` with zero copy.
    #[must_use]
    pub fn from_aligned_vec(vec: rkyv::util::AlignedVec<16>) -> Self {
        Self(Arc::new(AlignedBytes16Backing::AlignedVec(vec)))
    }

    /// Wraps a `Vec<u8>` with zero copy if its buffer is already 16-byte
    /// aligned (or empty); otherwise copies into a 16-byte-aligned buffer.
    #[must_use]
    pub fn from_vec(vec: Vec<u8>) -> Self {
        if vec.is_empty() {
            Self::empty()
        } else if (vec.as_ptr() as usize).is_multiple_of(16) {
            Self(Arc::new(AlignedBytes16Backing::OwnedVec(vec)))
        } else {
            Self::from_slice(&vec)
        }
    }

    /// Copies `slice` into a newly allocated 16-byte-aligned buffer.
    #[must_use]
    pub fn from_slice(slice: &[u8]) -> Self {
        let mut vec = rkyv::util::AlignedVec::<16>::with_capacity(slice.len());
        vec.extend_from_slice(slice);
        Self::from_aligned_vec(vec)
    }

    /// Adopts an [`AbiOwnedBytes`](cordis_plugin_abi::stabby_v1::AbiOwnedBytes)
    /// with zero copy when already 16-byte aligned (or empty); otherwise copies
    /// into a newly aligned buffer.
    #[cfg(not(target_arch = "wasm32"))]
    #[must_use]
    pub fn from_abi_owned_bytes(bytes: cordis_plugin_abi::stabby_v1::AbiOwnedBytes) -> Self {
        if bytes.is_empty() {
            Self::empty()
        } else if bytes.is_aligned_16() {
            Self(Arc::new(AlignedBytes16Backing::AbiOwned(bytes)))
        } else {
            Self::from_slice(bytes.as_slice())
        }
    }

    /// Adopts a `cordis_core::event::WireBytes` with zero copy when its
    /// underlying buffer is already 16-byte aligned (or empty); otherwise copies
    /// into a newly aligned buffer.
    #[cfg(feature = "host-static")]
    #[must_use]
    pub fn from_wire_bytes(bytes: cordis_core::event::WireBytes) -> Self {
        match bytes {
            cordis_core::event::WireBytes::Owned(arc) => {
                let slice = (*arc).as_ref();
                if slice.is_empty() {
                    Self::empty()
                } else if (slice.as_ptr() as usize).is_multiple_of(16) {
                    Self(Arc::new(AlignedBytes16Backing::ErasedShared(arc)))
                } else {
                    Self::from_slice(slice)
                }
            }
            cordis_core::event::WireBytes::Shared(arc) => {
                if arc.is_empty() {
                    Self::empty()
                } else if (arc.as_ptr() as usize).is_multiple_of(16) {
                    Self(Arc::new(AlignedBytes16Backing::SharedSlice(arc)))
                } else {
                    Self::from_slice(&arc)
                }
            }
        }
    }

    /// Returns the underlying immutable byte slice.
    #[inline]
    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        self.0.as_slice()
    }

    /// Returns the byte length of the buffer.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.as_slice().len()
    }

    /// Returns `true` if the buffer is empty.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.as_slice().is_empty()
    }

    /// Returns `true` if the buffer pointer is 16-byte aligned (or empty).
    #[inline]
    #[must_use]
    pub fn is_aligned_16(&self) -> bool {
        let slice = self.as_slice();
        slice.is_empty() || (slice.as_ptr() as usize).is_multiple_of(16)
    }

    /// Converts into an erased `Arc<dyn AsRef<[u8]> + Send + Sync>` suitable for
    /// `cordis_core::event::WireBytes::Owned` with zero copy.
    #[must_use]
    pub fn into_erased_arc(self) -> Arc<dyn AsRef<[u8]> + Send + Sync> {
        self.0
    }

    /// Converts directly into `cordis_core::event::WireBytes::Owned` with zero
    /// copy and zero realignment allocation.
    #[cfg(feature = "host-static")]
    #[must_use]
    pub fn into_wire_bytes(self) -> cordis_core::event::WireBytes {
        cordis_core::event::WireBytes::Owned(self.into_erased_arc())
    }

    /// Copies into a 16-byte-aligned `AbiOwnedBytes` for cross-FFI transfer.
    #[cfg(not(target_arch = "wasm32"))]
    #[must_use]
    pub fn to_abi_owned_bytes(&self) -> cordis_plugin_abi::stabby_v1::AbiOwnedBytes {
        cordis_plugin_abi::stabby_v1::AbiOwnedBytes::from_slice_aligned_16(self.as_slice())
    }

    /// Moves ownership into a 16-byte-aligned `AbiOwnedBytes` in `O(1)` with
    /// zero copy when uniquely owned (`AlignedVec<16>`, 16-byte-aligned
    /// `OwnedVec`, or `AbiOwnedBytes`); falls back to a 16-byte-aligned copy
    /// when shared.
    #[cfg(not(target_arch = "wasm32"))]
    #[must_use]
    pub fn into_abi_owned_bytes(self) -> cordis_plugin_abi::stabby_v1::AbiOwnedBytes {
        use cordis_plugin_abi::stabby_v1::AbiOwnedBytes;
        match Arc::try_unwrap(self.0) {
            Ok(AlignedBytes16Backing::AbiOwned(owned)) => owned,
            Ok(AlignedBytes16Backing::OwnedVec(vec)) => AbiOwnedBytes::from_vec(vec),
            Ok(AlignedBytes16Backing::AlignedVec(vec)) => {
                if vec.capacity() == 0 {
                    AbiOwnedBytes::EMPTY
                } else {
                    let (ptr, len, cap) = vec.into_parts();
                    // SAFETY: `ptr` comes from `AlignedVec::<16>::into_parts` (16-byte aligned,
                    // valid for `len` initialized bytes within `cap`), and `drop_aligned_vec_16_abi`
                    // reconstructs `AlignedVec::<16>::from_parts` in this allocator on drop.
                    unsafe {
                        AbiOwnedBytes::from_raw_parts(
                            ptr.as_ptr(),
                            len,
                            cap,
                            16,
                            Some(drop_aligned_vec_16_abi),
                        )
                    }
                }
            }
            Ok(other) => AbiOwnedBytes::from_slice_aligned_16(other.as_slice()),
            Err(arc) => AbiOwnedBytes::from_slice_aligned_16(arc.as_slice()),
        }
    }

    pub(crate) fn into_ffi_abi(self) -> AbiAlignedBytes16 {
        if !self.0.is_trusted_immutable() {
            return Self::from_slice(self.as_slice()).into_ffi_abi();
        }
        let slice = self.as_slice();
        let ptr = slice.as_ptr();
        let len = slice.len();
        if len == 0 {
            return AbiAlignedBytes16 {
                ptr: core::ptr::null(),
                len: 0,
                owner: core::ptr::null(),
                drop_fn: None,
            };
        }
        let owner = Arc::into_raw(self.0) as *const core::ffi::c_void;
        AbiAlignedBytes16 {
            ptr,
            len,
            owner,
            drop_fn: Some(drop_aligned_bytes16_owner),
        }
    }

    pub(crate) fn from_ffi_abi(abi: AbiAlignedBytes16) -> Self {
        if abi.len == 0 || abi.ptr.is_null() || abi.len > isize::MAX as usize {
            drop(abi);
            return Self::empty();
        }
        if (abi.ptr as usize).is_multiple_of(16) {
            Self(Arc::new(AlignedBytes16Backing::Ffi(abi)))
        } else {
            let copied = Self::from_slice(abi.as_slice());
            drop(abi);
            copied
        }
    }
}

impl PartialEq for AlignedBytes16 {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl Eq for AlignedBytes16 {}

impl AsRef<[u8]> for AlignedBytes16 {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl Deref for AlignedBytes16 {
    type Target = [u8];

    #[inline]
    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

impl From<rkyv::util::AlignedVec<16>> for AlignedBytes16 {
    fn from(value: rkyv::util::AlignedVec<16>) -> Self {
        Self::from_aligned_vec(value)
    }
}

impl From<Vec<u8>> for AlignedBytes16 {
    fn from(value: Vec<u8>) -> Self {
        Self::from_vec(value)
    }
}

/// Zero-copy, bytecheck-validated view over an `rkyv`-archived value backed by
/// a 16-byte-aligned [`AlignedBytes16`] buffer.
pub struct ArchivedView<T: rkyv::Archive> {
    backing: AlignedBytes16,
    _marker: core::marker::PhantomData<T>,
}

impl<T: rkyv::Archive> Clone for ArchivedView<T> {
    fn clone(&self) -> Self {
        Self {
            backing: self.backing.clone(),
            _marker: core::marker::PhantomData,
        }
    }
}

impl<T: rkyv::Archive> core::fmt::Debug for ArchivedView<T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ArchivedView")
            .field("type", &core::any::type_name::<T>())
            .field("len", &self.backing.len())
            .finish()
    }
}

impl<T> ArchivedView<T>
where
    T: rkyv::Archive,
    T::Archived: for<'a> rkyv::bytecheck::CheckBytes<
        rkyv::api::high::HighValidator<'a, rkyv::rancor::Error>,
    >,
{
    /// Validates `backing` with `rkyv::access` and payload size bounds,
    /// returning a zero-copy [`ArchivedView<T>`] without copying payload bytes.
    pub fn access(backing: AlignedBytes16) -> Result<Self, PluginError> {
        check_payload_size(backing.as_slice())?;
        if !backing.is_aligned_16() {
            return Err(PluginError::with_code(
                "cordis/rkyv-unaligned",
                "ArchivedView requires a 16-byte-aligned backing buffer",
            ));
        }
        let _ = rkyv::access::<T::Archived, rkyv::rancor::Error>(backing.as_slice())
            .map_err(|e| PluginError::with_code("cordis/rkyv-validate", e.to_string()))?;
        Ok(Self {
            backing,
            _marker: core::marker::PhantomData,
        })
    }

    /// Borrows the validated archived root directly from the 16-byte-aligned
    /// backing buffer with zero deserialization.
    #[inline]
    #[must_use]
    pub fn get(&self) -> &T::Archived {
        if self.backing.0.is_trusted_immutable() {
            // SAFETY: `backing` is a concrete immutable, pointer-stable, 16-byte-aligned
            // buffer validated in `Self::access`.
            unsafe { rkyv::access_unchecked::<T::Archived>(self.backing.as_slice()) }
        } else {
            // `ErasedShared` wraps an arbitrary `dyn AsRef<[u8]>` whose `as_ref()` cannot
            // be trusted to return the same slice across calls; re-validate safely without
            // `unsafe` while preserving zero-copy pointer access for honest buffers.
            rkyv::access::<T::Archived, rkyv::rancor::Error>(self.backing.as_slice())
                .expect("erased WireBytes::Owned backing became invalid after ArchivedView::access")
        }
    }

    /// Returns a reference to the underlying 16-byte-aligned backing buffer.
    #[inline]
    #[must_use]
    pub fn backing(&self) -> &AlignedBytes16 {
        &self.backing
    }

    /// Consumes the view and returns the underlying [`AlignedBytes16`] buffer.
    #[inline]
    #[must_use]
    pub fn into_backing(self) -> AlignedBytes16 {
        self.backing
    }

    /// Returns the raw validated archived byte slice.
    #[inline]
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        self.backing.as_slice()
    }
}

impl<T> ArchivedView<T>
where
    T: rkyv::Archive,
    T::Archived: for<'a> rkyv::bytecheck::CheckBytes<
            rkyv::api::high::HighValidator<'a, rkyv::rancor::Error>,
        > + rkyv::Deserialize<T, rkyv::api::high::HighDeserializer<rkyv::rancor::Error>>,
{
    /// Materializes an owned `T` from the validated archived view on demand.
    pub fn deserialize(&self) -> Result<T, PluginError> {
        rkyv::deserialize::<T, rkyv::rancor::Error>(self.get())
            .map_err(|e| PluginError::with_code("cordis/rkyv-decode", e.to_string()))
    }
}

/// Default codec preference order for Rust Wasm Component plugins:
/// prefers `rkyv` then `postcard` with Rust peers and falls back to `CBOR` then `JSON`.
pub const RUST_WASM_CODECS: &[WireCodec] = &[
    WireCodec::Rkyv,
    WireCodec::Postcard,
    WireCodec::Cbor,
    WireCodec::Json,
];

/// Supported codec preference order for `activate_portable` plugin config payloads.
pub const CONFIG_CODECS: &[WireCodec] = &[WireCodec::Cbor, WireCodec::Postcard, WireCodec::Json];

/// Universal polyglot codec preference order for non-Rust peers.
pub const POLYGLOT_CODECS: &[WireCodec] = &[WireCodec::Cbor, WireCodec::Json];

/// Negotiate the highest-priority codec present in both `consumer` and
/// `provider` preference lists.
pub fn negotiate_codec(consumer: &[WireCodec], provider: &[WireCodec]) -> Option<WireCodec> {
    consumer
        .iter()
        .copied()
        .find(|codec| provider.contains(codec))
}

/// Multi-codec wire serialization implemented automatically for all
/// `#[cordis_data]` types and standard Rust primitives/containers.
pub trait CordisPortableCodec: Sized {
    /// Encode `self` using the negotiated [`WireCodec`].
    fn encode_wire(&self, codec: WireCodec) -> Result<AlignedBytes16, PluginError>;

    /// Decode `Self` from bytes encoded with the negotiated [`WireCodec`].
    fn decode_wire(codec: WireCodec, bytes: &[u8]) -> Result<Self, PluginError>;

    /// Decode `Self` from an owned 16-byte-aligned [`AlignedBytes16`] buffer,
    /// enabling zero-copy adoption for aligned byte types on [`WireCodec::Rkyv`].
    fn decode_wire_aligned(codec: WireCodec, bytes: AlignedBytes16) -> Result<Self, PluginError> {
        Self::decode_wire(codec, &bytes)
    }
}

/// Encode any `rkyv`-serializable value into a 16-byte-aligned [`AlignedBytes16`]
/// using a stack-local [`rkyv::ser::allocator::Arena`] (zero `THREAD_ARENA` TLS).
pub fn encode_rkyv_aligned<T>(value: &T) -> Result<AlignedBytes16, PluginError>
where
    T: for<'a> rkyv::Serialize<
            rkyv::api::high::HighSerializer<
                rkyv::util::AlignedVec,
                rkyv::ser::allocator::ArenaHandle<'a>,
                rkyv::rancor::Error,
            >,
        >,
{
    let mut arena = rkyv::ser::allocator::Arena::new();
    rkyv::api::high::to_bytes_with_alloc::<_, rkyv::rancor::Error>(value, arena.acquire())
        .map(AlignedBytes16::from_aligned_vec)
        .map_err(|e| PluginError::with_code("cordis/rkyv-encode", e.to_string()))
}

/// Encode any `rkyv`-serializable value using a stack-local
/// [`rkyv::ser::allocator::Arena`] (zero `THREAD_ARENA` TLS).
pub fn encode_rkyv<T>(value: &T) -> Result<Vec<u8>, PluginError>
where
    T: for<'a> rkyv::Serialize<
            rkyv::api::high::HighSerializer<
                rkyv::util::AlignedVec,
                rkyv::ser::allocator::ArenaHandle<'a>,
                rkyv::rancor::Error,
            >,
        >,
{
    let mut arena = rkyv::ser::allocator::Arena::new();
    rkyv::api::high::to_bytes_with_alloc::<_, rkyv::rancor::Error>(value, arena.acquire())
        .map(|aligned| aligned.to_vec())
        .map_err(|e| PluginError::with_code("cordis/rkyv-encode", e.to_string()))
}

/// Decode and bytecheck-validate any `rkyv`-archived value.
pub fn decode_rkyv<T>(bytes: &[u8]) -> Result<T, PluginError>
where
    T: rkyv::Archive,
    T::Archived: for<'a> rkyv::bytecheck::CheckBytes<
            rkyv::api::high::HighValidator<'a, rkyv::rancor::Error>,
        > + rkyv::Deserialize<T, rkyv::api::high::HighDeserializer<rkyv::rancor::Error>>,
{
    check_payload_size(bytes)?;
    if (bytes.as_ptr() as usize).is_multiple_of(16) {
        return rkyv::from_bytes::<T, rkyv::rancor::Error>(bytes)
            .map_err(|e| PluginError::with_code("cordis/rkyv-decode", e.to_string()));
    }
    let mut aligned = rkyv::util::AlignedVec::<16>::with_capacity(bytes.len());
    aligned.extend_from_slice(bytes);
    rkyv::from_bytes::<T, rkyv::rancor::Error>(&aligned)
        .map_err(|e| PluginError::with_code("cordis/rkyv-decode", e.to_string()))
}

/// Encode any `serde::Serialize` value to CBOR.
pub fn encode_cbor<T: serde::Serialize>(value: &T) -> Result<Vec<u8>, PluginError> {
    let mut out = Vec::new();
    ciborium::into_writer(value, &mut out)
        .map_err(|e| PluginError::with_code("cordis/cbor-encode", e.to_string()))?;
    Ok(out)
}

/// Decode any `serde::de::DeserializeOwned` value from CBOR with size,
/// nesting-depth, and trailing-byte validation.
pub fn decode_cbor<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<T, PluginError> {
    check_payload_size(bytes)?;
    validate_cbor_depth_iterative(bytes, MAX_CBOR_DEPTH)?;
    let mut cursor = std::io::Cursor::new(bytes);
    let val: T = ciborium::from_reader(&mut cursor)
        .map_err(|e| PluginError::with_code("cordis/cbor-decode", e.to_string()))?;
    if cursor.position() as usize != bytes.len() {
        return Err(PluginError::with_code(
            "cordis/cbor-decode",
            "unexpected trailing bytes in CBOR payload",
        ));
    }
    Ok(val)
}

/// Encode any `serde::Serialize` value to JSON.
pub fn encode_json<T: serde::Serialize>(value: &T) -> Result<Vec<u8>, PluginError> {
    serde_json::to_vec(value)
        .map_err(|e| PluginError::with_code("cordis/json-encode", e.to_string()))
}

/// Decode any `serde::de::DeserializeOwned` value from JSON.
pub fn decode_json<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<T, PluginError> {
    check_payload_size(bytes)?;
    serde_json::from_slice(bytes)
        .map_err(|e| PluginError::with_code("cordis/json-decode", e.to_string()))
}

/// Encode any `serde::Serialize` value to postcard.
pub fn encode_postcard<T: serde::Serialize>(value: &T) -> Result<Vec<u8>, PluginError> {
    postcard::to_allocvec(value)
        .map_err(|e| PluginError::with_code("cordis/postcard-encode", e.to_string()))
}

/// Shared recursion-depth and element-count limits for `postcard` decoding.
struct PostcardLimits {
    depth_exceeded: core::cell::Cell<bool>,
    items_remaining: core::cell::Cell<usize>,
    items_exceeded: core::cell::Cell<bool>,
}

impl PostcardLimits {
    fn new(item_budget: usize) -> Self {
        Self {
            depth_exceeded: core::cell::Cell::new(false),
            items_remaining: core::cell::Cell::new(item_budget),
            items_exceeded: core::cell::Cell::new(false),
        }
    }

    fn consume_item<E: serde::de::Error>(&self) -> Result<(), E> {
        let remaining = self.items_remaining.get();
        if remaining == 0 {
            self.items_exceeded.set(true);
            return Err(E::custom("postcard element count exceeds payload budget"));
        }
        self.items_remaining.set(remaining - 1);
        Ok(())
    }
}

struct DepthLimitedDeserializer<'a, D> {
    inner: D,
    remaining: usize,
    exceeded: &'a PostcardLimits,
}

impl<'a, D> DepthLimitedDeserializer<'a, D> {
    fn new(inner: D, remaining: usize, exceeded: &'a PostcardLimits) -> Self {
        Self {
            inner,
            remaining,
            exceeded,
        }
    }

    fn next_depth<E: serde::de::Error>(&self) -> Result<usize, E> {
        self.remaining.checked_sub(1).ok_or_else(|| {
            self.exceeded.depth_exceeded.set(true);
            E::custom(format!(
                "postcard nesting depth exceeds limit of {MAX_POSTCARD_DEPTH}"
            ))
        })
    }
}

struct DepthLimitedVisitor<'a, V> {
    inner: V,
    remaining: usize,
    exceeded: &'a PostcardLimits,
}

struct DepthLimitedSeed<'a, T> {
    inner: T,
    remaining: usize,
    exceeded: &'a PostcardLimits,
}

impl<'de, T: serde::de::DeserializeSeed<'de>> serde::de::DeserializeSeed<'de>
    for DepthLimitedSeed<'_, T>
{
    type Value = T::Value;

    fn deserialize<D: serde::Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        self.inner.deserialize(DepthLimitedDeserializer::new(
            deserializer,
            self.remaining,
            self.exceeded,
        ))
    }
}

struct DepthLimitedSeqAccess<'a, A> {
    inner: A,
    remaining: usize,
    exceeded: &'a PostcardLimits,
}

impl<'de, A: serde::de::SeqAccess<'de>> serde::de::SeqAccess<'de> for DepthLimitedSeqAccess<'_, A> {
    type Error = A::Error;

    fn next_element_seed<T: serde::de::DeserializeSeed<'de>>(
        &mut self,
        seed: T,
    ) -> Result<Option<T::Value>, Self::Error> {
        if self.exceeded.items_remaining.get() == 0 {
            self.exceeded.items_exceeded.set(true);
            return Err(serde::de::Error::custom(
                "postcard element count exceeds payload budget",
            ));
        }
        let item = self.inner.next_element_seed(DepthLimitedSeed {
            inner: seed,
            remaining: self.remaining,
            exceeded: self.exceeded,
        })?;
        if item.is_some() {
            self.exceeded.consume_item::<Self::Error>()?;
        }
        Ok(item)
    }

    fn size_hint(&self) -> Option<usize> {
        self.inner
            .size_hint()
            .map(|hint| hint.min(self.exceeded.items_remaining.get()))
    }
}

struct DepthLimitedMapAccess<'a, A> {
    inner: A,
    remaining: usize,
    exceeded: &'a PostcardLimits,
}

impl<'de, A: serde::de::MapAccess<'de>> serde::de::MapAccess<'de> for DepthLimitedMapAccess<'_, A> {
    type Error = A::Error;

    fn next_key_seed<K: serde::de::DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> Result<Option<K::Value>, Self::Error> {
        if self.exceeded.items_remaining.get() == 0 {
            self.exceeded.items_exceeded.set(true);
            return Err(serde::de::Error::custom(
                "postcard element count exceeds payload budget",
            ));
        }
        let key = self.inner.next_key_seed(DepthLimitedSeed {
            inner: seed,
            remaining: self.remaining,
            exceeded: self.exceeded,
        })?;
        if key.is_some() {
            self.exceeded.consume_item::<Self::Error>()?;
        }
        Ok(key)
    }

    fn next_value_seed<V: serde::de::DeserializeSeed<'de>>(
        &mut self,
        seed: V,
    ) -> Result<V::Value, Self::Error> {
        self.inner.next_value_seed(DepthLimitedSeed {
            inner: seed,
            remaining: self.remaining,
            exceeded: self.exceeded,
        })
    }

    fn size_hint(&self) -> Option<usize> {
        self.inner
            .size_hint()
            .map(|hint| hint.min(self.exceeded.items_remaining.get()))
    }
}

struct DepthLimitedEnumAccess<'a, A> {
    inner: A,
    remaining: usize,
    exceeded: &'a PostcardLimits,
}

impl<'de, 'a, A: serde::de::EnumAccess<'de>> serde::de::EnumAccess<'de>
    for DepthLimitedEnumAccess<'a, A>
{
    type Error = A::Error;
    type Variant = DepthLimitedVariantAccess<'a, A::Variant>;

    fn variant_seed<V: serde::de::DeserializeSeed<'de>>(
        self,
        seed: V,
    ) -> Result<(V::Value, Self::Variant), Self::Error> {
        let (val, variant) = self.inner.variant_seed(DepthLimitedSeed {
            inner: seed,
            remaining: self.remaining,
            exceeded: self.exceeded,
        })?;
        Ok((
            val,
            DepthLimitedVariantAccess {
                inner: variant,
                remaining: self.remaining,
                exceeded: self.exceeded,
            },
        ))
    }
}

struct DepthLimitedVariantAccess<'a, A> {
    inner: A,
    remaining: usize,
    exceeded: &'a PostcardLimits,
}

impl<'de, A: serde::de::VariantAccess<'de>> serde::de::VariantAccess<'de>
    for DepthLimitedVariantAccess<'_, A>
{
    type Error = A::Error;

    fn unit_variant(self) -> Result<(), Self::Error> {
        self.inner.unit_variant()
    }

    fn newtype_variant_seed<T: serde::de::DeserializeSeed<'de>>(
        self,
        seed: T,
    ) -> Result<T::Value, Self::Error> {
        self.inner.newtype_variant_seed(DepthLimitedSeed {
            inner: seed,
            remaining: self.remaining,
            exceeded: self.exceeded,
        })
    }

    fn tuple_variant<V: serde::de::Visitor<'de>>(
        self,
        len: usize,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.inner.tuple_variant(
            len,
            DepthLimitedVisitor {
                inner: visitor,
                remaining: self.remaining,
                exceeded: self.exceeded,
            },
        )
    }

    fn struct_variant<V: serde::de::Visitor<'de>>(
        self,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.inner.struct_variant(
            fields,
            DepthLimitedVisitor {
                inner: visitor,
                remaining: self.remaining,
                exceeded: self.exceeded,
            },
        )
    }
}

impl<'de, V: serde::de::Visitor<'de>> serde::de::Visitor<'de> for DepthLimitedVisitor<'_, V> {
    type Value = V::Value;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.inner.expecting(formatter)
    }

    fn visit_bool<E: serde::de::Error>(self, v: bool) -> Result<Self::Value, E> {
        self.inner.visit_bool(v)
    }
    fn visit_i8<E: serde::de::Error>(self, v: i8) -> Result<Self::Value, E> {
        self.inner.visit_i8(v)
    }
    fn visit_i16<E: serde::de::Error>(self, v: i16) -> Result<Self::Value, E> {
        self.inner.visit_i16(v)
    }
    fn visit_i32<E: serde::de::Error>(self, v: i32) -> Result<Self::Value, E> {
        self.inner.visit_i32(v)
    }
    fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Self::Value, E> {
        self.inner.visit_i64(v)
    }
    fn visit_i128<E: serde::de::Error>(self, v: i128) -> Result<Self::Value, E> {
        self.inner.visit_i128(v)
    }
    fn visit_u8<E: serde::de::Error>(self, v: u8) -> Result<Self::Value, E> {
        self.inner.visit_u8(v)
    }
    fn visit_u16<E: serde::de::Error>(self, v: u16) -> Result<Self::Value, E> {
        self.inner.visit_u16(v)
    }
    fn visit_u32<E: serde::de::Error>(self, v: u32) -> Result<Self::Value, E> {
        self.inner.visit_u32(v)
    }
    fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Self::Value, E> {
        self.inner.visit_u64(v)
    }
    fn visit_u128<E: serde::de::Error>(self, v: u128) -> Result<Self::Value, E> {
        self.inner.visit_u128(v)
    }
    fn visit_f32<E: serde::de::Error>(self, v: f32) -> Result<Self::Value, E> {
        self.inner.visit_f32(v)
    }
    fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<Self::Value, E> {
        self.inner.visit_f64(v)
    }
    fn visit_char<E: serde::de::Error>(self, v: char) -> Result<Self::Value, E> {
        self.inner.visit_char(v)
    }
    fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
        self.inner.visit_str(v)
    }
    fn visit_borrowed_str<E: serde::de::Error>(self, v: &'de str) -> Result<Self::Value, E> {
        self.inner.visit_borrowed_str(v)
    }
    fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
        self.inner.visit_string(v)
    }
    fn visit_bytes<E: serde::de::Error>(self, v: &[u8]) -> Result<Self::Value, E> {
        self.inner.visit_bytes(v)
    }
    fn visit_borrowed_bytes<E: serde::de::Error>(self, v: &'de [u8]) -> Result<Self::Value, E> {
        self.inner.visit_borrowed_bytes(v)
    }
    fn visit_byte_buf<E: serde::de::Error>(self, v: Vec<u8>) -> Result<Self::Value, E> {
        self.inner.visit_byte_buf(v)
    }
    fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
        self.inner.visit_none()
    }
    fn visit_some<D: serde::Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        self.inner.visit_some(DepthLimitedDeserializer::new(
            deserializer,
            self.remaining,
            self.exceeded,
        ))
    }
    fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
        self.inner.visit_unit()
    }
    fn visit_newtype_struct<D: serde::Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> Result<Self::Value, D::Error> {
        self.inner
            .visit_newtype_struct(DepthLimitedDeserializer::new(
                deserializer,
                self.remaining,
                self.exceeded,
            ))
    }
    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, seq: A) -> Result<Self::Value, A::Error> {
        self.inner.visit_seq(DepthLimitedSeqAccess {
            inner: seq,
            remaining: self.remaining,
            exceeded: self.exceeded,
        })
    }
    fn visit_map<A: serde::de::MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
        self.inner.visit_map(DepthLimitedMapAccess {
            inner: map,
            remaining: self.remaining,
            exceeded: self.exceeded,
        })
    }
    fn visit_enum<A: serde::de::EnumAccess<'de>>(self, data: A) -> Result<Self::Value, A::Error> {
        self.inner.visit_enum(DepthLimitedEnumAccess {
            inner: data,
            remaining: self.remaining,
            exceeded: self.exceeded,
        })
    }
}

impl<'de, D: serde::Deserializer<'de>> serde::Deserializer<'de>
    for DepthLimitedDeserializer<'_, D>
{
    type Error = D::Error;

    fn is_human_readable(&self) -> bool {
        self.inner.is_human_readable()
    }

    fn deserialize_bool<V: serde::de::Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_bool(visitor)
    }
    fn deserialize_i8<V: serde::de::Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_i8(visitor)
    }
    fn deserialize_i16<V: serde::de::Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_i16(visitor)
    }
    fn deserialize_i32<V: serde::de::Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_i32(visitor)
    }
    fn deserialize_i64<V: serde::de::Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_i64(visitor)
    }
    fn deserialize_i128<V: serde::de::Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_i128(visitor)
    }
    fn deserialize_u8<V: serde::de::Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_u8(visitor)
    }
    fn deserialize_u16<V: serde::de::Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_u16(visitor)
    }
    fn deserialize_u32<V: serde::de::Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_u32(visitor)
    }
    fn deserialize_u64<V: serde::de::Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_u64(visitor)
    }
    fn deserialize_u128<V: serde::de::Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_u128(visitor)
    }
    fn deserialize_f32<V: serde::de::Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_f32(visitor)
    }
    fn deserialize_f64<V: serde::de::Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_f64(visitor)
    }
    fn deserialize_char<V: serde::de::Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_char(visitor)
    }
    fn deserialize_str<V: serde::de::Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_str(visitor)
    }
    fn deserialize_string<V: serde::de::Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_string(visitor)
    }
    fn deserialize_bytes<V: serde::de::Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_bytes(visitor)
    }
    fn deserialize_byte_buf<V: serde::de::Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_byte_buf(visitor)
    }
    fn deserialize_unit<V: serde::de::Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_unit(visitor)
    }
    fn deserialize_unit_struct<V: serde::de::Visitor<'de>>(
        self,
        name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_unit_struct(name, visitor)
    }
    fn deserialize_identifier<V: serde::de::Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_identifier(visitor)
    }
    fn deserialize_ignored_any<V: serde::de::Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_ignored_any(visitor)
    }

    fn deserialize_any<V: serde::de::Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        let next = self.next_depth()?;
        self.inner.deserialize_any(DepthLimitedVisitor {
            inner: visitor,
            remaining: next,
            exceeded: self.exceeded,
        })
    }

    fn deserialize_option<V: serde::de::Visitor<'de>>(
        self,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        let next = self.next_depth()?;
        self.inner.deserialize_option(DepthLimitedVisitor {
            inner: visitor,
            remaining: next,
            exceeded: self.exceeded,
        })
    }

    fn deserialize_newtype_struct<V: serde::de::Visitor<'de>>(
        self,
        name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        let next = self.next_depth()?;
        self.inner.deserialize_newtype_struct(
            name,
            DepthLimitedVisitor {
                inner: visitor,
                remaining: next,
                exceeded: self.exceeded,
            },
        )
    }

    fn deserialize_seq<V: serde::de::Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        let next = self.next_depth()?;
        self.inner.deserialize_seq(DepthLimitedVisitor {
            inner: visitor,
            remaining: next,
            exceeded: self.exceeded,
        })
    }

    fn deserialize_tuple<V: serde::de::Visitor<'de>>(
        self,
        len: usize,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        let next = self.next_depth()?;
        self.inner.deserialize_tuple(
            len,
            DepthLimitedVisitor {
                inner: visitor,
                remaining: next,
                exceeded: self.exceeded,
            },
        )
    }

    fn deserialize_tuple_struct<V: serde::de::Visitor<'de>>(
        self,
        name: &'static str,
        len: usize,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        let next = self.next_depth()?;
        self.inner.deserialize_tuple_struct(
            name,
            len,
            DepthLimitedVisitor {
                inner: visitor,
                remaining: next,
                exceeded: self.exceeded,
            },
        )
    }

    fn deserialize_map<V: serde::de::Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        let next = self.next_depth()?;
        self.inner.deserialize_map(DepthLimitedVisitor {
            inner: visitor,
            remaining: next,
            exceeded: self.exceeded,
        })
    }

    fn deserialize_struct<V: serde::de::Visitor<'de>>(
        self,
        name: &'static str,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        let next = self.next_depth()?;
        self.inner.deserialize_struct(
            name,
            fields,
            DepthLimitedVisitor {
                inner: visitor,
                remaining: next,
                exceeded: self.exceeded,
            },
        )
    }

    fn deserialize_enum<V: serde::de::Visitor<'de>>(
        self,
        name: &'static str,
        variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        let next = self.next_depth()?;
        self.inner.deserialize_enum(
            name,
            variants,
            DepthLimitedVisitor {
                inner: visitor,
                remaining: next,
                exceeded: self.exceeded,
            },
        )
    }
}

/// Decode any `serde::de::DeserializeOwned` value from postcard with size,
/// recursion-depth, and trailing-byte validation.
pub fn decode_postcard<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<T, PluginError> {
    check_payload_size(bytes)?;
    let limits = PostcardLimits::new(bytes.len().saturating_add(1024));
    let mut de = postcard::Deserializer::from_bytes(bytes);
    let value = T::deserialize(DepthLimitedDeserializer::new(
        &mut de,
        MAX_POSTCARD_DEPTH,
        &limits,
    ))
    .map_err(|e| {
        if limits.depth_exceeded.get() {
            PluginError::with_code(
                "cordis/postcard-decode",
                format!("postcard nesting depth exceeds limit of {MAX_POSTCARD_DEPTH}"),
            )
        } else if limits.items_exceeded.get() {
            PluginError::with_code(
                "cordis/postcard-decode",
                "postcard element count exceeds payload budget",
            )
        } else {
            PluginError::with_code("cordis/postcard-decode", e.to_string())
        }
    })?;
    let trailing = de
        .finalize()
        .map_err(|e| PluginError::with_code("cordis/postcard-decode", e.to_string()))?;
    if !trailing.is_empty() {
        return Err(PluginError::with_code(
            "cordis/postcard-decode",
            format!(
                "unexpected {} trailing byte(s) in postcard payload",
                trailing.len()
            ),
        ));
    }
    Ok(value)
}

/// Blanket helper for types implementing both `rkyv` and `serde`.
pub fn encode_multi<T>(value: &T, codec: WireCodec) -> Result<AlignedBytes16, PluginError>
where
    T: serde::Serialize
        + for<'a> rkyv::Serialize<
            rkyv::api::high::HighSerializer<
                rkyv::util::AlignedVec,
                rkyv::ser::allocator::ArenaHandle<'a>,
                rkyv::rancor::Error,
            >,
        >,
{
    match codec {
        WireCodec::Rkyv => encode_rkyv_aligned(value),
        WireCodec::Cbor => encode_cbor(value).map(AlignedBytes16::from_vec),
        WireCodec::Json => encode_json(value).map(AlignedBytes16::from_vec),
        WireCodec::Postcard => encode_postcard(value).map(AlignedBytes16::from_vec),
    }
}

/// Blanket helper decoding types implementing both `rkyv` and `serde`.
pub fn decode_multi<T>(codec: WireCodec, bytes: &[u8]) -> Result<T, PluginError>
where
    T: serde::de::DeserializeOwned + rkyv::Archive,
    T::Archived: for<'a> rkyv::bytecheck::CheckBytes<
            rkyv::api::high::HighValidator<'a, rkyv::rancor::Error>,
        > + rkyv::Deserialize<T, rkyv::api::high::HighDeserializer<rkyv::rancor::Error>>,
{
    match codec {
        WireCodec::Rkyv => decode_rkyv(bytes),
        WireCodec::Cbor => decode_cbor(bytes),
        WireCodec::Json => decode_json(bytes),
        WireCodec::Postcard => decode_postcard(bytes),
    }
}

macro_rules! impl_portable_codec_for_primitives {
    ($($ty:ty),* $(,)?) => {
        $(
            impl CordisPortableCodec for $ty {
                fn encode_wire(&self, codec: WireCodec) -> Result<AlignedBytes16, PluginError> {
                    encode_multi(self, codec)
                }

                fn decode_wire(codec: WireCodec, bytes: &[u8]) -> Result<Self, PluginError> {
                    decode_multi(codec, bytes)
                }
            }
        )*
    };
}

impl_portable_codec_for_primitives!(
    (),
    bool,
    i8,
    i16,
    i32,
    i64,
    u8,
    u16,
    u32,
    u64,
    f32,
    f64,
    String,
);

/// Encodes standalone `usize` values as fixed-width `u64` on the wire.
///
/// Composite portable containers (`Vec<T>`, `Option<T>`, `Result<T, PluginError>`,
/// and multi-parameter tuples) require `rkyv::Archive`, which is intentionally not
/// implemented for pointer-width `usize`/`isize`; use `u64`/`i64` inside composite types.
impl CordisPortableCodec for usize {
    fn encode_wire(&self, codec: WireCodec) -> Result<AlignedBytes16, PluginError> {
        let wide = *self as u64;
        encode_multi(&wide, codec)
    }

    fn decode_wire(codec: WireCodec, bytes: &[u8]) -> Result<Self, PluginError> {
        let wide: u64 = decode_multi(codec, bytes)?;
        usize::try_from(wide)
            .map_err(|e| PluginError::with_code("cordis/usize-overflow", e.to_string()))
    }
}

impl CordisPortableCodec for isize {
    fn encode_wire(&self, codec: WireCodec) -> Result<AlignedBytes16, PluginError> {
        let wide = *self as i64;
        encode_multi(&wide, codec)
    }

    fn decode_wire(codec: WireCodec, bytes: &[u8]) -> Result<Self, PluginError> {
        let wide: i64 = decode_multi(codec, bytes)?;
        isize::try_from(wide)
            .map_err(|e| PluginError::with_code("cordis/isize-overflow", e.to_string()))
    }
}

impl<T> CordisPortableCodec for Vec<T>
where
    T: serde::Serialize
        + serde::de::DeserializeOwned
        + rkyv::Archive
        + for<'a> rkyv::Serialize<
            rkyv::api::high::HighSerializer<
                rkyv::util::AlignedVec,
                rkyv::ser::allocator::ArenaHandle<'a>,
                rkyv::rancor::Error,
            >,
        >,
    T::Archived: for<'a> rkyv::bytecheck::CheckBytes<
            rkyv::api::high::HighValidator<'a, rkyv::rancor::Error>,
        > + rkyv::Deserialize<T, rkyv::api::high::HighDeserializer<rkyv::rancor::Error>>,
{
    fn encode_wire(&self, codec: WireCodec) -> Result<AlignedBytes16, PluginError> {
        encode_multi(self, codec)
    }

    fn decode_wire(codec: WireCodec, bytes: &[u8]) -> Result<Self, PluginError> {
        decode_multi(codec, bytes)
    }
}

impl<T> CordisPortableCodec for Option<T>
where
    T: serde::Serialize
        + serde::de::DeserializeOwned
        + rkyv::Archive
        + for<'a> rkyv::Serialize<
            rkyv::api::high::HighSerializer<
                rkyv::util::AlignedVec,
                rkyv::ser::allocator::ArenaHandle<'a>,
                rkyv::rancor::Error,
            >,
        >,
    T::Archived: for<'a> rkyv::bytecheck::CheckBytes<
            rkyv::api::high::HighValidator<'a, rkyv::rancor::Error>,
        > + rkyv::Deserialize<T, rkyv::api::high::HighDeserializer<rkyv::rancor::Error>>,
{
    fn encode_wire(&self, codec: WireCodec) -> Result<AlignedBytes16, PluginError> {
        encode_multi(self, codec)
    }

    fn decode_wire(codec: WireCodec, bytes: &[u8]) -> Result<Self, PluginError> {
        decode_multi(codec, bytes)
    }
}

#[derive(serde::Serialize, serde::Deserialize, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
struct WirePluginError {
    code: Option<String>,
    message: String,
}

impl From<&PluginError> for WirePluginError {
    fn from(err: &PluginError) -> Self {
        Self {
            code: err.code.clone(),
            message: err.message.clone(),
        }
    }
}

impl From<WirePluginError> for PluginError {
    fn from(wire: WirePluginError) -> Self {
        Self {
            code: wire.code,
            message: wire.message,
        }
    }
}

impl CordisPortableCodec for AlignedBytes16 {
    fn encode_wire(&self, codec: WireCodec) -> Result<AlignedBytes16, PluginError> {
        match codec {
            WireCodec::Rkyv => Ok(self.clone()),
            WireCodec::Cbor => encode_cbor(&self.as_slice()).map(AlignedBytes16::from_vec),
            WireCodec::Json => encode_json(&self.as_slice()).map(AlignedBytes16::from_vec),
            WireCodec::Postcard => encode_postcard(&self.as_slice()).map(AlignedBytes16::from_vec),
        }
    }

    fn decode_wire(codec: WireCodec, bytes: &[u8]) -> Result<Self, PluginError> {
        check_payload_size(bytes)?;
        match codec {
            WireCodec::Rkyv => Ok(AlignedBytes16::from_slice(bytes)),
            WireCodec::Cbor => decode_cbor::<Vec<u8>>(bytes).map(AlignedBytes16::from_vec),
            WireCodec::Json => decode_json::<Vec<u8>>(bytes).map(AlignedBytes16::from_vec),
            WireCodec::Postcard => decode_postcard::<Vec<u8>>(bytes).map(AlignedBytes16::from_vec),
        }
    }

    fn decode_wire_aligned(codec: WireCodec, bytes: AlignedBytes16) -> Result<Self, PluginError> {
        check_payload_size(&bytes)?;
        match codec {
            WireCodec::Rkyv => Ok(bytes),
            _ => Self::decode_wire(codec, &bytes),
        }
    }
}

impl CordisPortableCodec for PluginError {
    fn encode_wire(&self, codec: WireCodec) -> Result<AlignedBytes16, PluginError> {
        let wire = WirePluginError::from(self);
        encode_multi(&wire, codec)
    }

    fn decode_wire(codec: WireCodec, bytes: &[u8]) -> Result<Self, PluginError> {
        let wire: WirePluginError = decode_multi(codec, bytes)?;
        Ok(wire.into())
    }
}

#[derive(serde::Serialize)]
enum WireResultSer<'a, T> {
    Ok(&'a T),
    Err(WirePluginError),
}

#[derive(serde::Deserialize)]
enum WireResultOwned<T> {
    Ok(T),
    Err(WirePluginError),
}

impl<T> CordisPortableCodec for Result<T, PluginError>
where
    T: serde::Serialize
        + serde::de::DeserializeOwned
        + rkyv::Archive
        + for<'a> rkyv::Serialize<
            rkyv::api::high::HighSerializer<
                rkyv::util::AlignedVec,
                rkyv::ser::allocator::ArenaHandle<'a>,
                rkyv::rancor::Error,
            >,
        >,
    T::Archived: for<'a> rkyv::bytecheck::CheckBytes<
            rkyv::api::high::HighValidator<'a, rkyv::rancor::Error>,
        > + rkyv::Deserialize<T, rkyv::api::high::HighDeserializer<rkyv::rancor::Error>>,
{
    fn encode_wire(&self, codec: WireCodec) -> Result<AlignedBytes16, PluginError> {
        match codec {
            WireCodec::Rkyv => {
                // Single-pass rkyv envelope without cloning `T`: rkyv payload
                // followed by a trailing 1-byte discriminant (0 = Ok, 1 = Err)
                // appended directly onto the same `AlignedVec<16>` so the base
                // address preserves 16-byte alignment with zero secondary `Vec` copy.
                match self {
                    Ok(val) => {
                        let mut arena = rkyv::ser::allocator::Arena::new();
                        let mut bytes =
                            rkyv::api::high::to_bytes_with_alloc::<_, rkyv::rancor::Error>(
                                val,
                                arena.acquire(),
                            )
                            .map_err(|e| {
                                PluginError::with_code(
                                    "cordis/portable-encode",
                                    format!("rkyv encode failed: {e}"),
                                )
                            })?;
                        bytes.push(0u8);
                        Ok(AlignedBytes16::from_aligned_vec(bytes))
                    }
                    Err(err) => {
                        let wire_err = WirePluginError::from(err);
                        let mut arena = rkyv::ser::allocator::Arena::new();
                        let mut bytes =
                            rkyv::api::high::to_bytes_with_alloc::<_, rkyv::rancor::Error>(
                                &wire_err,
                                arena.acquire(),
                            )
                            .map_err(|e| {
                                PluginError::with_code(
                                    "cordis/portable-encode",
                                    format!("rkyv encode failed: {e}"),
                                )
                            })?;
                        bytes.push(1u8);
                        Ok(AlignedBytes16::from_aligned_vec(bytes))
                    }
                }
            }
            WireCodec::Cbor => {
                let wire = match self {
                    Ok(val) => WireResultSer::Ok(val),
                    Err(err) => WireResultSer::Err(WirePluginError::from(err)),
                };
                let mut buf = Vec::new();
                ciborium::into_writer(&wire, &mut buf).map_err(|e| {
                    PluginError::with_code(
                        "cordis/portable-encode",
                        format!("cbor encode failed: {e}"),
                    )
                })?;
                Ok(AlignedBytes16::from_vec(buf))
            }
            WireCodec::Json => {
                let wire = match self {
                    Ok(val) => WireResultSer::Ok(val),
                    Err(err) => WireResultSer::Err(WirePluginError::from(err)),
                };
                serde_json::to_vec(&wire)
                    .map(AlignedBytes16::from_vec)
                    .map_err(|e| {
                        PluginError::with_code(
                            "cordis/portable-encode",
                            format!("json encode failed: {e}"),
                        )
                    })
            }
            WireCodec::Postcard => {
                let wire = match self {
                    Ok(val) => WireResultSer::Ok(val),
                    Err(err) => WireResultSer::Err(WirePluginError::from(err)),
                };
                encode_postcard(&wire).map(AlignedBytes16::from_vec)
            }
        }
    }

    fn decode_wire(codec: WireCodec, bytes: &[u8]) -> Result<Self, PluginError> {
        check_payload_size(bytes)?;
        match codec {
            WireCodec::Rkyv => {
                let (&tag, payload) = bytes.split_last().ok_or_else(|| {
                    PluginError::with_code(
                        "cordis/portable-decode",
                        "empty rkyv Result payload",
                    )
                })?;
                match tag {
                    0 => Ok(Ok(decode_rkyv::<T>(payload)?)),
                    1 => Ok(Err(decode_rkyv::<WirePluginError>(payload)?.into())),
                    other => Err(PluginError::with_code(
                        "cordis/portable-decode",
                        format!("invalid rkyv Result discriminant: {other}"),
                    )),
                }
            }
            WireCodec::Cbor => {
                let wire: WireResultOwned<T> = decode_cbor(bytes)?;
                Ok(match wire {
                    WireResultOwned::Ok(v) => Ok(v),
                    WireResultOwned::Err(e) => Err(e.into()),
                })
            }
            WireCodec::Json => {
                let wire: WireResultOwned<T> = decode_json(bytes)?;
                Ok(match wire {
                    WireResultOwned::Ok(v) => Ok(v),
                    WireResultOwned::Err(e) => Err(e.into()),
                })
            }
            WireCodec::Postcard => {
                let wire: WireResultOwned<T> = decode_postcard(bytes)?;
                Ok(match wire {
                    WireResultOwned::Ok(v) => Ok(v),
                    WireResultOwned::Err(e) => Err(e.into()),
                })
            }
        }
    }
}

macro_rules! impl_portable_tuple {
    ($($T:ident),+ $(,)?) => {
        impl<$($T),+> CordisPortableCodec for ($($T,)+)
        where
            $(
                $T: serde::Serialize
                    + serde::de::DeserializeOwned
                    + rkyv::Archive
                    + for<'a> rkyv::Serialize<
                        rkyv::api::high::HighSerializer<
                            rkyv::util::AlignedVec,
                            rkyv::ser::allocator::ArenaHandle<'a>,
                            rkyv::rancor::Error,
                        >,
                    >,
                $T::Archived: for<'a> rkyv::bytecheck::CheckBytes<
                        rkyv::api::high::HighValidator<'a, rkyv::rancor::Error>,
                    > + rkyv::Deserialize<$T, rkyv::api::high::HighDeserializer<rkyv::rancor::Error>>,
            )+
        {
            fn encode_wire(&self, codec: WireCodec) -> Result<AlignedBytes16, PluginError> {
                encode_multi(self, codec)
            }

            fn decode_wire(codec: WireCodec, bytes: &[u8]) -> Result<Self, PluginError> {
                decode_multi(codec, bytes)
            }
        }
    };
}

impl_portable_tuple!(A, B);
impl_portable_tuple!(A, B, C);
impl_portable_tuple!(A, B, C, D);
impl_portable_tuple!(A, B, C, D, E);
impl_portable_tuple!(A, B, C, D, E, F);
impl_portable_tuple!(A, B, C, D, E, F, G);
impl_portable_tuple!(A, B, C, D, E, F, G, H);

/// Abstract multi-codec transport used by macro-generated Portable Service
/// clients targeting `cordis:plugin@0.2.0`.
pub trait PortableTransport: Send + Sync {
    /// Negotiated wire codec for this bound Service client.
    fn codec(&self) -> WireCodec;

    /// Invoke `method` synchronously with a pre-encoded 16-byte-aligned request
    /// payload and return the encoded response payload.
    fn invoke_sync(
        &self,
        method: &str,
        payload: AlignedBytes16,
    ) -> Result<AlignedBytes16, PluginError>;

    /// Invoke `method` asynchronously with a pre-encoded 16-byte-aligned request
    /// payload and return the encoded response payload.
    fn invoke<'a>(
        &'a self,
        method: &'a str,
        payload: AlignedBytes16,
    ) -> Pin<Box<dyn Future<Output = Result<AlignedBytes16, PluginError>> + Send + 'a>>;

    /// Optional consumer [`Context`] associated with this transport for binding
    /// transferred [`crate::CordisStreamRx`] handles to the caller's generation.
    fn stream_context(&self) -> Option<Context> {
        None
    }
}

/// Static descriptor emitted by `#[cordis_plugin]` for Wasm Component hosts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WasmGuestDescriptor {
    /// Logical plugin identifier.
    pub id: String,
    /// Human-readable plugin name.
    pub name: String,
    /// SemVer version string matching WIT `plugin-descriptor.version`.
    pub version: &'static str,
    /// Fixed WIT world coordinate (`cordis:plugin@0.2.0`).
    pub world: &'static str,
    /// Supported service/event wire codecs in preference order.
    pub codecs: Vec<WireCodec>,
    /// Supported `activate_portable` config codecs in preference order.
    pub config_codecs: Vec<WireCodec>,
    /// Declared required capabilities/permissions matching WIT `required-capabilities`.
    pub required_capabilities: Vec<String>,
    /// Declared `cordis-core` Service injection dependencies.
    pub inject: Vec<String>,
}

/// Trait implemented automatically by `#[cordis_plugin]` so unmodified Rust
/// plugin crates target the fixed `cordis:plugin@0.2.0` Wasm Component world.
pub trait WasmGuestPlugin: Send + Sync + 'static {
    /// Return the plugin's static Wasm Component descriptor.
    fn descriptor() -> WasmGuestDescriptor;

    /// Activate the plugin from encoded config bytes in the negotiated codec.
    fn activate_portable(
        ctx: Context,
        config_codec: WireCodec,
        config_bytes: &[u8],
    ) -> Pin<Box<dyn Future<Output = Result<(), PluginError>> + Send>>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rkyv_decodes_aligned_and_unaligned_slices() {
        let original = ("hello".to_owned(), 42u64, vec![1u32, 2, 3]);
        let encoded = encode_rkyv(&original).expect("encode_rkyv");

        // Aligned buffer via AlignedVec<16>
        let mut aligned = rkyv::util::AlignedVec::<16>::with_capacity(encoded.len());
        aligned.extend_from_slice(&encoded);
        assert_eq!(aligned.as_ptr() as usize % 16, 0);
        let decoded_aligned: (String, u64, Vec<u32>) =
            decode_rkyv(&aligned).expect("aligned decode_rkyv");
        assert_eq!(decoded_aligned, original);

        // Deliberately unaligned slice (offset by 1 byte)
        let mut unaligned = Vec::with_capacity(encoded.len() + 1);
        unaligned.push(0xAAu8);
        unaligned.extend_from_slice(&encoded);
        let slice = &unaligned[1..];
        let decoded_unaligned: (String, u64, Vec<u32>) =
            decode_rkyv(slice).expect("unaligned decode_rkyv");
        assert_eq!(decoded_unaligned, original);
    }

    #[test]
    fn cbor_rejects_depth_bomb_without_stack_overflow() {
        // 10,000 nested 1-element CBOR arrays (0x81 repeated) followed by 0x00.
        let mut bomb = vec![0x81u8; 10_000];
        bomb.push(0x00);
        let err = decode_cbor::<serde_json::Value>(&bomb).unwrap_err();
        assert_eq!(err.code.as_deref(), Some("cordis/cbor-decode"));

        // Indefinite-length array bomb (0x9f repeated + 0xff).
        let mut indef_bomb = vec![0x9fu8; 200];
        indef_bomb.extend(std::iter::repeat_n(0xffu8, 200));
        let err = decode_cbor::<serde_json::Value>(&indef_bomb).unwrap_err();
        assert_eq!(err.code.as_deref(), Some("cordis/cbor-decode"));
    }

    #[test]
    fn cbor_accepts_valid_nesting_and_rejects_trailing_and_oversized() {
        // Nesting at depth == MAX_CBOR_DEPTH succeeds.
        let mut valid = vec![0x81u8; MAX_CBOR_DEPTH];
        valid.push(0x01);
        assert!(decode_cbor::<serde_json::Value>(&valid).is_ok());

        // Trailing bytes rejected.
        let mut with_trailing = encode_cbor(&123u32).expect("encode_cbor");
        with_trailing.push(0x00);
        let err = decode_cbor::<u32>(&with_trailing).unwrap_err();
        assert_eq!(err.code.as_deref(), Some("cordis/cbor-decode"));

        // Oversized payload rejected.
        let oversized = vec![0u8; MAX_PORTABLE_PAYLOAD_BYTES + 1];
        let err = decode_cbor::<u32>(&oversized).unwrap_err();
        assert_eq!(err.code.as_deref(), Some("cordis/payload-too-large"));

        // Indefinite-length array and string round-trip well-formedness check.
        let indef_arr = [0x9fu8, 0x01, 0x02, 0xff];
        assert_eq!(decode_cbor::<Vec<u32>>(&indef_arr).unwrap(), vec![1, 2]);
    }

    #[test]
    fn postcard_rejects_trailing_bytes() {
        let mut bytes = encode_postcard(&42u32).expect("encode_postcard");
        assert_eq!(decode_postcard::<u32>(&bytes).unwrap(), 42);
        bytes.push(0x99);
        let err = decode_postcard::<u32>(&bytes).unwrap_err();
        assert_eq!(err.code.as_deref(), Some("cordis/postcard-decode"));
    }

    #[test]
    fn result_round_trips_across_all_codecs() {
        let ok_val: Result<String, PluginError> = Ok("payload".to_owned());
        let err_val: Result<String, PluginError> =
            Err(PluginError::with_code("test/code", "boom"));

        for codec in [
            WireCodec::Rkyv,
            WireCodec::Cbor,
            WireCodec::Json,
            WireCodec::Postcard,
        ] {
            let enc_ok = ok_val.encode_wire(codec).expect("encode ok");
            let dec_ok =
                Result::<String, PluginError>::decode_wire(codec, &enc_ok).expect("decode ok");
            assert_eq!(dec_ok, ok_val);

            let enc_err = err_val.encode_wire(codec).expect("encode err");
            let dec_err =
                Result::<String, PluginError>::decode_wire(codec, &enc_err).expect("decode err");
            assert_eq!(dec_err, err_val);
        }

        // Verify trailing discriminant byte for Rkyv preserves leading alignment.
        let enc_ok = ok_val.encode_wire(WireCodec::Rkyv).expect("rkyv ok");
        assert_eq!(enc_ok.last(), Some(&0u8));
        let enc_err = err_val.encode_wire(WireCodec::Rkyv).expect("rkyv err");
        assert_eq!(enc_err.last(), Some(&1u8));
    }

    #[test]
    fn negotiate_codec_respects_consumer_priority_and_disjoint_sets() {
        assert_eq!(
            negotiate_codec(RUST_WASM_CODECS, RUST_WASM_CODECS),
            Some(WireCodec::Rkyv)
        );
        assert_eq!(
            negotiate_codec(RUST_WASM_CODECS, POLYGLOT_CODECS),
            Some(WireCodec::Cbor)
        );
        assert_eq!(
            negotiate_codec(&[WireCodec::Postcard, WireCodec::Json], POLYGLOT_CODECS),
            Some(WireCodec::Json)
        );
        assert_eq!(
            negotiate_codec(&[WireCodec::Rkyv], &[WireCodec::Postcard]),
            None
        );
    }

    #[test]
    fn cbor_rejects_invalid_one_byte_simple_value_and_empty_container_over_depth() {
        // RFC 8949 §3.3: 0xf8 followed by 0x00..=0x1f is not well-formed.
        for bad in [0x00u8, 0x14, 0x1f] {
            let err = validate_cbor_depth_iterative(&[0xf8, bad], MAX_CBOR_DEPTH).unwrap_err();
            assert_eq!(err.code.as_deref(), Some("cordis/cbor-decode"));
        }
        // Simple value 32 (0xf8 0x20) is well-formed.
        assert!(validate_cbor_depth_iterative(&[0xf8, 0x20], MAX_CBOR_DEPTH).is_ok());

        // Empty array (0x80) or empty map (0xa0) nested beyond MAX_CBOR_DEPTH must be rejected.
        let mut over_empty_arr = vec![0x81u8; MAX_CBOR_DEPTH];
        over_empty_arr.push(0x80);
        let err = decode_cbor::<serde_json::Value>(&over_empty_arr).unwrap_err();
        assert_eq!(err.code.as_deref(), Some("cordis/cbor-decode"));

        let mut over_empty_map = vec![0x81u8; MAX_CBOR_DEPTH];
        over_empty_map.push(0xa0);
        let err = decode_cbor::<serde_json::Value>(&over_empty_map).unwrap_err();
        assert_eq!(err.code.as_deref(), Some("cordis/cbor-decode"));
    }

    #[test]
    fn postcard_enforces_recursion_depth_limit() {
        #[derive(Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
        enum Nested {
            Leaf,
            Wrap(Box<Nested>),
        }

        fn build_nested(depth: usize) -> Nested {
            let mut node = Nested::Leaf;
            for _ in 0..depth {
                node = Nested::Wrap(Box::new(node));
            }
            node
        }

        let shallow = build_nested(10);
        let shallow_bytes = encode_postcard(&shallow).expect("encode shallow");
        assert_eq!(decode_postcard::<Nested>(&shallow_bytes).unwrap(), shallow);

        let deep = build_nested(MAX_POSTCARD_DEPTH + 10);
        let deep_bytes = encode_postcard(&deep).expect("encode deep");
        let err = decode_postcard::<Nested>(&deep_bytes).unwrap_err();
        assert_eq!(err.code.as_deref(), Some("cordis/postcard-decode"));
        assert!(err.message.contains("depth"), "unexpected error: {}", err.message);
    }

    #[test]
    fn postcard_preserves_is_human_readable_for_ip_and_socket_addr() {
        use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

        let v4_ip = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 42));
        let v6_ip = IpAddr::V6(Ipv6Addr::new(0x2001, 0x0db8, 0, 0, 0, 0, 0, 1));
        let v4_sock = SocketAddr::new(v4_ip, 8080);
        let v6_sock = SocketAddr::new(v6_ip, 443);

        for ip in [v4_ip, v6_ip] {
            let bytes = encode_postcard(&ip).expect("encode IpAddr");
            let decoded: IpAddr = decode_postcard(&bytes).expect("decode IpAddr");
            assert_eq!(decoded, ip);
        }
        for sock in [v4_sock, v6_sock] {
            let bytes = encode_postcard(&sock).expect("encode SocketAddr");
            let decoded: SocketAddr = decode_postcard(&bytes).expect("decode SocketAddr");
            assert_eq!(decoded, sock);
        }
    }

    #[test]
    fn postcard_rejects_zst_sequence_and_map_dos_payloads() {
        let dos_payload = [0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x01];
        let vec_err = decode_postcard::<Vec<()>>(&dos_payload)
            .expect_err("ZST Vec with u64::MAX varint length must be rejected");
        assert_eq!(vec_err.code.as_deref(), Some("cordis/postcard-decode"));
        assert!(
            vec_err.message.contains("element count"),
            "unexpected error: {vec_err:?}"
        );

        let map_err = decode_postcard::<std::collections::BTreeMap<(), ()>>(&dos_payload)
            .expect_err("ZST BTreeMap with u64::MAX varint length must be rejected");
        assert_eq!(map_err.code.as_deref(), Some("cordis/postcard-decode"));
        assert!(
            map_err.message.contains("element count"),
            "unexpected error: {map_err:?}"
        );
    }
}
