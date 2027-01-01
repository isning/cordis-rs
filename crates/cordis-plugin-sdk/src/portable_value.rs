//! Closed [`PortableValue`] algebra, bounds-first 16-byte [`ArchivedAlignedBytes`],
//! [`PortableArrayWire`] (`N > 32`), and deterministic non-overlapping [`CordisSchemaHash`].

use std::collections::BTreeMap;
use std::marker::PhantomData;

use rkyv::bytecheck::CheckBytes;
use rkyv::rancor::{Error as RancorError, Fallible, Source};
use rkyv::validation::ArchiveContext;
use rkyv::{Archive, Deserialize as RkyvDeserialize, Serialize as RkyvSerialize};
use serde::{Deserialize, Serialize};

use crate::error::{PluginError, PluginResult};
use crate::portable_codec::AlignedBytes;

// ---------------------------------------------------------------------------
// Bounds-first 16-byte ArchivedAlignedBytes
// ---------------------------------------------------------------------------

/// Bounds-first 16-byte alignment-checked archived view over `ArchivedVec<u8>`.
///
/// Its [`CheckBytes`] implementation runs [`rkyv::vec::ArchivedVec::<u8>::check_bytes`]
/// **before** asserting that the backing slice pointer is 16-byte aligned, preventing
/// out-of-bounds reads on truncated or forged archives.
#[repr(transparent)]
#[derive(Debug)]
pub struct ArchivedAlignedBytes(pub rkyv::vec::ArchivedVec<u8>);

impl ArchivedAlignedBytes {
    /// Returns the archived byte slice.
    #[inline]
    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        self.0.as_slice()
    }
}

// SAFETY: `ArchivedAlignedBytes` is `#[repr(transparent)]` over `ArchivedVec<u8>`,
// which implements `rkyv::Portable`.
unsafe impl rkyv::Portable for ArchivedAlignedBytes {}

// SAFETY: `ArchivedAlignedBytes` is `#[repr(transparent)]` over `ArchivedVec<u8>`.
// We delegate full structural and bounds validation to `ArchivedVec::<u8>::check_bytes`
// first, and only after that succeeds do we inspect the validated slice pointer alignment.
unsafe impl<C> CheckBytes<C> for ArchivedAlignedBytes
where
    C: Fallible + ArchiveContext + ?Sized,
    C::Error: Source,
{
    unsafe fn check_bytes(
        value: *const Self,
        context: &mut C,
    ) -> Result<(), <C as Fallible>::Error> {
        let inner = value.cast::<rkyv::vec::ArchivedVec<u8>>();
        // Bounds/structural validation FIRST.
        unsafe { rkyv::vec::ArchivedVec::<u8>::check_bytes(inner, context)? };
        let slice = unsafe { (*inner).as_slice() };
        if !slice.is_empty() && !(slice.as_ptr() as usize).is_multiple_of(16) {
            return Err(Source::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "ArchivedAlignedBytes payload pointer is not 16-byte aligned",
            )));
        }
        Ok(())
    }
}

/// Validates and accesses an [`ArchivedAlignedBytes`] inside an `rkyv` byte buffer.
pub fn access_archived_aligned_bytes(bytes: &[u8]) -> Result<&ArchivedAlignedBytes, RancorError> {
    rkyv::access::<ArchivedAlignedBytes, RancorError>(bytes)
}

// ---------------------------------------------------------------------------
// PortableArrayWire<W, const N: usize> (supports N > 32)
// ---------------------------------------------------------------------------

/// Fixed-size array wire adapter supporting arbitrary `N` (including `N > 32`)
/// across `serde` codecs (JSON/CBOR/Postcard) and `rkyv`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PortableArrayWire<W, const N: usize> {
    /// Underlying array elements.
    pub inner: [W; N],
    _marker: PhantomData<[W; N]>,
}

impl<W, const N: usize> PortableArrayWire<W, N> {
    /// Wraps a fixed-size array `[W; N]`.
    #[must_use]
    pub const fn new(inner: [W; N]) -> Self {
        Self {
            inner,
            _marker: PhantomData,
        }
    }

    /// Unwraps the inner array `[W; N]`.
    #[must_use]
    pub fn into_inner(self) -> [W; N] {
        self.inner
    }
}

impl<W, const N: usize> From<[W; N]> for PortableArrayWire<W, N> {
    fn from(inner: [W; N]) -> Self {
        Self::new(inner)
    }
}

impl<W: Serialize, const N: usize> Serialize for PortableArrayWire<W, N> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        let mut seq = serializer.serialize_seq(Some(N))?;
        for item in &self.inner {
            seq.serialize_element(item)?;
        }
        seq.end()
    }
}

impl<'de, W: Deserialize<'de>, const N: usize> Deserialize<'de> for PortableArrayWire<W, N> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ArrayVisitor<T, const M: usize>(PhantomData<T>);

        impl<'de, T: Deserialize<'de>, const M: usize> serde::de::Visitor<'de> for ArrayVisitor<T, M> {
            type Value = PortableArrayWire<T, M>;

            fn expecting(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                write!(f, "an array of length {M}")
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                let mut items = Vec::with_capacity(M);
                while let Some(elem) = seq.next_element::<T>()? {
                    if items.len() == M {
                        return Err(serde::de::Error::invalid_length(M + 1, &self));
                    }
                    items.push(elem);
                }
                if items.len() != M {
                    return Err(serde::de::Error::invalid_length(items.len(), &self));
                }
                let arr: [T; M] = items
                    .try_into()
                    .map_err(|_| serde::de::Error::custom("array length mismatch"))?;
                Ok(PortableArrayWire::new(arr))
            }
        }

        deserializer.deserialize_seq(ArrayVisitor::<W, N>(PhantomData))
    }
}

impl<W: Archive, const N: usize> Archive for PortableArrayWire<W, N> {
    type Archived = [W::Archived; N];
    type Resolver = [W::Resolver; N];

    fn resolve(&self, resolver: Self::Resolver, out: rkyv::Place<Self::Archived>) {
        self.inner.resolve(resolver, out);
    }
}

impl<W: RkyvSerialize<S>, const N: usize, S> RkyvSerialize<S> for PortableArrayWire<W, N>
where
    S: Fallible + ?Sized,
{
    fn serialize(&self, serializer: &mut S) -> Result<Self::Resolver, S::Error> {
        self.inner.serialize(serializer)
    }
}

impl<W: Archive, const N: usize, D> RkyvDeserialize<PortableArrayWire<W, N>, D> for [W::Archived; N]
where
    W::Archived: RkyvDeserialize<W, D>,
    D: Fallible + ?Sized,
{
    fn deserialize(&self, deserializer: &mut D) -> Result<PortableArrayWire<W, N>, D::Error> {
        let inner: [W; N] = RkyvDeserialize::<[W; N], D>::deserialize(self, deserializer)?;
        Ok(PortableArrayWire::new(inner))
    }
}

// ---------------------------------------------------------------------------
// Closed PortableValue algebra
// ---------------------------------------------------------------------------

/// Closed, target-independent value representation for dynamic and derived
/// portable DTOs across Cordis plugin boundaries.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum PortableValue {
    /// Null / unit value.
    Null,
    /// Boolean value.
    Bool(bool),
    /// Signed 64-bit integer.
    I64(i64),
    /// Unsigned 64-bit integer.
    U64(u64),
    /// 64-bit floating-point number.
    F64(f64),
    /// UTF-8 string.
    String(String),
    /// Raw byte buffer.
    Bytes(Vec<u8>),
    /// Ordered sequence of values.
    Array(Vec<PortableValue>),
    /// Deterministic string-keyed map of values.
    Map(BTreeMap<String, PortableValue>),
}

/// Converts a Rust type into and from the closed [`PortableValue`] algebra.
pub trait PortableValueCodec: Sized {
    /// Encodes `self` into a [`PortableValue`].
    fn to_portable_value(&self) -> PortableValue;

    /// Decodes a [`PortableValue`] back into `Self`.
    fn from_portable_value(value: PortableValue) -> PluginResult<Self>;
}

impl PortableValueCodec for () {
    fn to_portable_value(&self) -> PortableValue {
        PortableValue::Null
    }
    fn from_portable_value(value: PortableValue) -> PluginResult<Self> {
        match value {
            PortableValue::Null => Ok(()),
            _ => Err(PluginError::new("expected PortableValue::Null")),
        }
    }
}

impl PortableValueCodec for bool {
    fn to_portable_value(&self) -> PortableValue {
        PortableValue::Bool(*self)
    }
    fn from_portable_value(value: PortableValue) -> PluginResult<Self> {
        match value {
            PortableValue::Bool(v) => Ok(v),
            _ => Err(PluginError::new("expected PortableValue::Bool")),
        }
    }
}

impl PortableValueCodec for i64 {
    fn to_portable_value(&self) -> PortableValue {
        PortableValue::I64(*self)
    }
    fn from_portable_value(value: PortableValue) -> PluginResult<Self> {
        match value {
            PortableValue::I64(v) => Ok(v),
            _ => Err(PluginError::new("expected PortableValue::I64")),
        }
    }
}

impl PortableValueCodec for i32 {
    fn to_portable_value(&self) -> PortableValue {
        PortableValue::I64(i64::from(*self))
    }
    fn from_portable_value(value: PortableValue) -> PluginResult<Self> {
        match value {
            PortableValue::I64(v) => {
                i32::try_from(v).map_err(|_| PluginError::new("i32 out of range"))
            }
            _ => Err(PluginError::new("expected PortableValue::I64")),
        }
    }
}

impl PortableValueCodec for u64 {
    fn to_portable_value(&self) -> PortableValue {
        PortableValue::U64(*self)
    }
    fn from_portable_value(value: PortableValue) -> PluginResult<Self> {
        match value {
            PortableValue::U64(v) => Ok(v),
            _ => Err(PluginError::new("expected PortableValue::U64")),
        }
    }
}

impl PortableValueCodec for u32 {
    fn to_portable_value(&self) -> PortableValue {
        PortableValue::U64(u64::from(*self))
    }
    fn from_portable_value(value: PortableValue) -> PluginResult<Self> {
        match value {
            PortableValue::U64(v) => {
                u32::try_from(v).map_err(|_| PluginError::new("u32 out of range"))
            }
            _ => Err(PluginError::new("expected PortableValue::U64")),
        }
    }
}

impl PortableValueCodec for u8 {
    fn to_portable_value(&self) -> PortableValue {
        PortableValue::U64(u64::from(*self))
    }
    fn from_portable_value(value: PortableValue) -> PluginResult<Self> {
        match value {
            PortableValue::U64(v) => {
                u8::try_from(v).map_err(|_| PluginError::new("u8 out of range"))
            }
            _ => Err(PluginError::new("expected PortableValue::U64")),
        }
    }
}

impl PortableValueCodec for f64 {
    fn to_portable_value(&self) -> PortableValue {
        PortableValue::F64(*self)
    }
    fn from_portable_value(value: PortableValue) -> PluginResult<Self> {
        match value {
            PortableValue::F64(v) => Ok(v),
            _ => Err(PluginError::new("expected PortableValue::F64")),
        }
    }
}

impl PortableValueCodec for String {
    fn to_portable_value(&self) -> PortableValue {
        PortableValue::String(self.clone())
    }
    fn from_portable_value(value: PortableValue) -> PluginResult<Self> {
        match value {
            PortableValue::String(v) => Ok(v),
            _ => Err(PluginError::new("expected PortableValue::String")),
        }
    }
}

impl<T: PortableValueCodec> PortableValueCodec for Option<T> {
    fn to_portable_value(&self) -> PortableValue {
        match self {
            Some(v) => v.to_portable_value(),
            None => PortableValue::Null,
        }
    }
    fn from_portable_value(value: PortableValue) -> PluginResult<Self> {
        match value {
            PortableValue::Null => Ok(None),
            other => T::from_portable_value(other).map(Some),
        }
    }
}

impl<T: PortableValueCodec> PortableValueCodec for Vec<T> {
    fn to_portable_value(&self) -> PortableValue {
        PortableValue::Array(
            self.iter()
                .map(PortableValueCodec::to_portable_value)
                .collect(),
        )
    }
    fn from_portable_value(value: PortableValue) -> PluginResult<Self> {
        match value {
            PortableValue::Array(items) => items.into_iter().map(T::from_portable_value).collect(),
            _ => Err(PluginError::new("expected PortableValue::Array")),
        }
    }
}

// ---------------------------------------------------------------------------
// Deterministic non-overlapping CordisSchemaHash
// ---------------------------------------------------------------------------

/// Const FNV-1a 64-bit domain-tagged hash helper for structural schema hashing.
#[must_use]
pub const fn schema_hash_combine(seed: u64, tag: u8, payload: u64) -> u64 {
    let mut h = seed ^ (tag as u64);
    h = h.wrapping_mul(0x0000_0100_0000_01b3);
    let mut i = 0;
    let bytes = payload.to_le_bytes();
    while i < 8 {
        h ^= bytes[i] as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
        i += 1;
    }
    h
}

/// Const hash for a byte slice (type name / field name).
#[must_use]
pub const fn schema_hash_bytes(tag: u8, bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325 ^ (tag as u64);
    h = h.wrapping_mul(0x0000_0100_0000_01b3);
    let mut i = 0;
    while i < bytes.len() {
        h ^= bytes[i] as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
        i += 1;
    }
    h
}

/// Structural schema hash provider ensuring distinct wire types produce
/// non-overlapping canonical hashes.
pub trait CordisSchemaHash {
    /// Deterministic structural schema hash for `Self`.
    const SCHEMA_HASH: u64;
}

macro_rules! impl_schema_hash_prim {
    ($($tag:expr => $ty:ty),* $(,)?) => {
        $(
            impl CordisSchemaHash for $ty {
                const SCHEMA_HASH: u64 = schema_hash_bytes(0x01, stringify!($ty).as_bytes())
                    ^ (($tag as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15));
            }
        )*
    };
}

impl_schema_hash_prim!(
    1 => (),
    2 => bool,
    3 => i8,
    4 => i16,
    5 => i32,
    6 => i64,
    7 => isize,
    8 => u8,
    9 => u16,
    10 => u32,
    11 => u64,
    12 => usize,
    13 => f32,
    14 => f64,
    15 => String,
    16 => AlignedBytes,
    17 => PortableValue,
);

impl<T: CordisSchemaHash> CordisSchemaHash for Option<T> {
    const SCHEMA_HASH: u64 =
        schema_hash_combine(schema_hash_bytes(0x10, b"Option"), 0x10, T::SCHEMA_HASH);
}

impl<T: CordisSchemaHash> CordisSchemaHash for Vec<T> {
    const SCHEMA_HASH: u64 =
        schema_hash_combine(schema_hash_bytes(0x11, b"Vec"), 0x11, T::SCHEMA_HASH);
}

impl<V: CordisSchemaHash> CordisSchemaHash for BTreeMap<String, V> {
    const SCHEMA_HASH: u64 = schema_hash_combine(
        schema_hash_combine(
            schema_hash_bytes(0x12, b"BTreeMap"),
            0x12,
            String::SCHEMA_HASH,
        ),
        0x13,
        V::SCHEMA_HASH,
    );
}

impl<T: CordisSchemaHash, const N: usize> CordisSchemaHash for [T; N] {
    const SCHEMA_HASH: u64 = schema_hash_combine(
        schema_hash_combine(schema_hash_bytes(0x14, b"Array"), 0x14, N as u64),
        0x15,
        T::SCHEMA_HASH,
    );
}

impl<T: CordisSchemaHash, const N: usize> CordisSchemaHash for PortableArrayWire<T, N> {
    const SCHEMA_HASH: u64 = schema_hash_combine(
        schema_hash_combine(schema_hash_bytes(0x14, b"Array"), 0x14, N as u64),
        0x15,
        T::SCHEMA_HASH,
    );
}
