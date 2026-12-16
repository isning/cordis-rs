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

/// Validates JSON container nesting depth in a single linear, zero-allocation
/// scan so JSON decoding enforces `limits.max_nesting_depth` (64) rather than
/// `serde_json`'s default 128 limit.
fn validate_json_nesting_depth(bytes: &[u8], max_depth: usize) -> PluginResult<()> {
    let mut depth: usize = 0;
    let mut in_string = false;
    let mut escaped = false;
    for &b in bytes {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'{' | b'[' => {
                depth += 1;
                if depth > max_depth {
                    return Err(PluginError::with_status(
                        AbiStatusCode::InvalidArg,
                        format!("JSON nesting depth exceeds limit {max_depth}"),
                    ));
                }
            }
            b'}' | b']' => {
                depth = depth.saturating_sub(1);
            }
            _ => {}
        }
    }
    Ok(())
}

/// Depth-limiting `serde::Deserializer` wrapper used to enforce
/// [`BoundaryLimits::max_nesting_depth`] on Postcard decoding.
struct DepthLimitedDeserializer<D> {
    inner: D,
    remaining: usize,
}

impl<D> DepthLimitedDeserializer<D> {
    fn new(inner: D, max_depth: usize) -> Self {
        Self {
            inner,
            remaining: max_depth,
        }
    }
}

struct DepthLimitedVisitor<V> {
    inner: V,
    remaining: usize,
}

struct DepthLimitedSeq<A> {
    inner: A,
    remaining: usize,
}

struct DepthLimitedMap<A> {
    inner: A,
    remaining: usize,
}

struct DepthLimitedEnum<A> {
    inner: A,
    remaining: usize,
}

struct DepthLimitedVariant<A> {
    inner: A,
    remaining: usize,
}

impl<'de, A> serde::de::SeqAccess<'de> for DepthLimitedSeq<A>
where
    A: serde::de::SeqAccess<'de>,
{
    type Error = A::Error;

    fn next_element_seed<T>(&mut self, seed: T) -> Result<Option<T::Value>, Self::Error>
    where
        T: serde::de::DeserializeSeed<'de>,
    {
        self.inner.next_element_seed(DepthLimitedSeed {
            inner: seed,
            remaining: self.remaining,
        })
    }

    fn size_hint(&self) -> Option<usize> {
        self.inner.size_hint()
    }
}

impl<'de, A> serde::de::MapAccess<'de> for DepthLimitedMap<A>
where
    A: serde::de::MapAccess<'de>,
{
    type Error = A::Error;

    fn next_key_seed<K>(&mut self, seed: K) -> Result<Option<K::Value>, Self::Error>
    where
        K: serde::de::DeserializeSeed<'de>,
    {
        self.inner.next_key_seed(DepthLimitedSeed {
            inner: seed,
            remaining: self.remaining,
        })
    }

    fn next_value_seed<V>(&mut self, seed: V) -> Result<V::Value, Self::Error>
    where
        V: serde::de::DeserializeSeed<'de>,
    {
        self.inner.next_value_seed(DepthLimitedSeed {
            inner: seed,
            remaining: self.remaining,
        })
    }

    fn size_hint(&self) -> Option<usize> {
        self.inner.size_hint()
    }
}

impl<'de, A> serde::de::EnumAccess<'de> for DepthLimitedEnum<A>
where
    A: serde::de::EnumAccess<'de>,
{
    type Error = A::Error;
    type Variant = DepthLimitedVariant<A::Variant>;

    fn variant_seed<V>(self, seed: V) -> Result<(V::Value, Self::Variant), Self::Error>
    where
        V: serde::de::DeserializeSeed<'de>,
    {
        let (val, var) = self.inner.variant_seed(DepthLimitedSeed {
            inner: seed,
            remaining: self.remaining,
        })?;
        Ok((
            val,
            DepthLimitedVariant {
                inner: var,
                remaining: self.remaining,
            },
        ))
    }
}

impl<'de, A> serde::de::VariantAccess<'de> for DepthLimitedVariant<A>
where
    A: serde::de::VariantAccess<'de>,
{
    type Error = A::Error;

    fn unit_variant(self) -> Result<(), Self::Error> {
        self.inner.unit_variant()
    }

    fn newtype_variant_seed<T>(self, seed: T) -> Result<T::Value, Self::Error>
    where
        T: serde::de::DeserializeSeed<'de>,
    {
        self.inner.newtype_variant_seed(DepthLimitedSeed {
            inner: seed,
            remaining: self.remaining,
        })
    }

    fn tuple_variant<V>(self, len: usize, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: serde::de::Visitor<'de>,
    {
        self.inner.tuple_variant(
            len,
            DepthLimitedVisitor {
                inner: visitor,
                remaining: self.remaining,
            },
        )
    }

    fn struct_variant<V>(
        self,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: serde::de::Visitor<'de>,
    {
        self.inner.struct_variant(
            fields,
            DepthLimitedVisitor {
                inner: visitor,
                remaining: self.remaining,
            },
        )
    }
}

struct DepthLimitedSeed<T> {
    inner: T,
    remaining: usize,
}

impl<'de, T> serde::de::DeserializeSeed<'de> for DepthLimitedSeed<T>
where
    T: serde::de::DeserializeSeed<'de>,
{
    type Value = T::Value;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        self.inner.deserialize(DepthLimitedDeserializer {
            inner: deserializer,
            remaining: self.remaining,
        })
    }
}

impl<'de, V> serde::de::Visitor<'de> for DepthLimitedVisitor<V>
where
    V: serde::de::Visitor<'de>,
{
    type Value = V::Value;

    fn expecting(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        self.inner.expecting(formatter)
    }

    fn visit_bool<E: serde::de::Error>(self, v: bool) -> Result<Self::Value, E> { self.inner.visit_bool(v) }
    fn visit_i8<E: serde::de::Error>(self, v: i8) -> Result<Self::Value, E> { self.inner.visit_i8(v) }
    fn visit_i16<E: serde::de::Error>(self, v: i16) -> Result<Self::Value, E> { self.inner.visit_i16(v) }
    fn visit_i32<E: serde::de::Error>(self, v: i32) -> Result<Self::Value, E> { self.inner.visit_i32(v) }
    fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Self::Value, E> { self.inner.visit_i64(v) }
    fn visit_i128<E: serde::de::Error>(self, v: i128) -> Result<Self::Value, E> { self.inner.visit_i128(v) }
    fn visit_u8<E: serde::de::Error>(self, v: u8) -> Result<Self::Value, E> { self.inner.visit_u8(v) }
    fn visit_u16<E: serde::de::Error>(self, v: u16) -> Result<Self::Value, E> { self.inner.visit_u16(v) }
    fn visit_u32<E: serde::de::Error>(self, v: u32) -> Result<Self::Value, E> { self.inner.visit_u32(v) }
    fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Self::Value, E> { self.inner.visit_u64(v) }
    fn visit_u128<E: serde::de::Error>(self, v: u128) -> Result<Self::Value, E> { self.inner.visit_u128(v) }
    fn visit_f32<E: serde::de::Error>(self, v: f32) -> Result<Self::Value, E> { self.inner.visit_f32(v) }
    fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<Self::Value, E> { self.inner.visit_f64(v) }
    fn visit_char<E: serde::de::Error>(self, v: char) -> Result<Self::Value, E> { self.inner.visit_char(v) }
    fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> { self.inner.visit_str(v) }
    fn visit_borrowed_str<E: serde::de::Error>(self, v: &'de str) -> Result<Self::Value, E> { self.inner.visit_borrowed_str(v) }
    fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> { self.inner.visit_string(v) }
    fn visit_bytes<E: serde::de::Error>(self, v: &[u8]) -> Result<Self::Value, E> { self.inner.visit_bytes(v) }
    fn visit_borrowed_bytes<E: serde::de::Error>(self, v: &'de [u8]) -> Result<Self::Value, E> { self.inner.visit_borrowed_bytes(v) }
    fn visit_byte_buf<E: serde::de::Error>(self, v: Vec<u8>) -> Result<Self::Value, E> { self.inner.visit_byte_buf(v) }
    fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> { self.inner.visit_none() }
    fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> { self.inner.visit_unit() }

    fn visit_some<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        self.inner.visit_some(DepthLimitedDeserializer {
            inner: deserializer,
            remaining: self.remaining,
        })
    }

    fn visit_newtype_struct<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        self.inner.visit_newtype_struct(DepthLimitedDeserializer {
            inner: deserializer,
            remaining: self.remaining,
        })
    }

    fn visit_seq<A>(self, seq: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::SeqAccess<'de>,
    {
        self.inner.visit_seq(DepthLimitedSeq {
            inner: seq,
            remaining: self.remaining,
        })
    }

    fn visit_map<A>(self, map: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        self.inner.visit_map(DepthLimitedMap {
            inner: map,
            remaining: self.remaining,
        })
    }

    fn visit_enum<A>(self, data: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::EnumAccess<'de>,
    {
        self.inner.visit_enum(DepthLimitedEnum {
            inner: data,
            remaining: self.remaining,
        })
    }
}

impl<'de, D> serde::Deserializer<'de> for DepthLimitedDeserializer<D>
where
    D: serde::Deserializer<'de>,
{
    type Error = D::Error;

    fn deserialize_any<V: serde::de::Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        let next = self.remaining.checked_sub(1).ok_or_else(|| {
            serde::de::Error::custom("nesting depth limit exceeded")
        })?;
        self.inner.deserialize_any(DepthLimitedVisitor { inner: visitor, remaining: next })
    }
    fn deserialize_bool<V: serde::de::Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> { self.inner.deserialize_bool(visitor) }
    fn deserialize_i8<V: serde::de::Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> { self.inner.deserialize_i8(visitor) }
    fn deserialize_i16<V: serde::de::Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> { self.inner.deserialize_i16(visitor) }
    fn deserialize_i32<V: serde::de::Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> { self.inner.deserialize_i32(visitor) }
    fn deserialize_i64<V: serde::de::Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> { self.inner.deserialize_i64(visitor) }
    fn deserialize_i128<V: serde::de::Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> { self.inner.deserialize_i128(visitor) }
    fn deserialize_u8<V: serde::de::Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> { self.inner.deserialize_u8(visitor) }
    fn deserialize_u16<V: serde::de::Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> { self.inner.deserialize_u16(visitor) }
    fn deserialize_u32<V: serde::de::Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> { self.inner.deserialize_u32(visitor) }
    fn deserialize_u64<V: serde::de::Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> { self.inner.deserialize_u64(visitor) }
    fn deserialize_u128<V: serde::de::Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> { self.inner.deserialize_u128(visitor) }
    fn deserialize_f32<V: serde::de::Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> { self.inner.deserialize_f32(visitor) }
    fn deserialize_f64<V: serde::de::Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> { self.inner.deserialize_f64(visitor) }
    fn deserialize_char<V: serde::de::Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> { self.inner.deserialize_char(visitor) }
    fn deserialize_str<V: serde::de::Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> { self.inner.deserialize_str(visitor) }
    fn deserialize_string<V: serde::de::Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> { self.inner.deserialize_string(visitor) }
    fn deserialize_bytes<V: serde::de::Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> { self.inner.deserialize_bytes(visitor) }
    fn deserialize_byte_buf<V: serde::de::Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> { self.inner.deserialize_byte_buf(visitor) }
    fn deserialize_unit<V: serde::de::Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> { self.inner.deserialize_unit(visitor) }
    fn deserialize_unit_struct<V: serde::de::Visitor<'de>>(self, name: &'static str, visitor: V) -> Result<V::Value, Self::Error> { self.inner.deserialize_unit_struct(name, visitor) }
    fn deserialize_identifier<V: serde::de::Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> { self.inner.deserialize_identifier(visitor) }
    fn deserialize_ignored_any<V: serde::de::Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> { self.inner.deserialize_ignored_any(visitor) }
    fn is_human_readable(&self) -> bool { self.inner.is_human_readable() }

    fn deserialize_option<V: serde::de::Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        let next = self.remaining.checked_sub(1).ok_or_else(|| {
            serde::de::Error::custom("nesting depth limit exceeded")
        })?;
        self.inner.deserialize_option(DepthLimitedVisitor { inner: visitor, remaining: next })
    }
    fn deserialize_newtype_struct<V: serde::de::Visitor<'de>>(self, name: &'static str, visitor: V) -> Result<V::Value, Self::Error> {
        let next = self.remaining.checked_sub(1).ok_or_else(|| {
            serde::de::Error::custom("nesting depth limit exceeded")
        })?;
        self.inner.deserialize_newtype_struct(name, DepthLimitedVisitor { inner: visitor, remaining: next })
    }
    fn deserialize_seq<V: serde::de::Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        let next = self.remaining.checked_sub(1).ok_or_else(|| {
            serde::de::Error::custom("nesting depth limit exceeded")
        })?;
        self.inner.deserialize_seq(DepthLimitedVisitor { inner: visitor, remaining: next })
    }
    fn deserialize_tuple<V: serde::de::Visitor<'de>>(self, len: usize, visitor: V) -> Result<V::Value, Self::Error> {
        let next = self.remaining.checked_sub(1).ok_or_else(|| {
            serde::de::Error::custom("nesting depth limit exceeded")
        })?;
        self.inner.deserialize_tuple(len, DepthLimitedVisitor { inner: visitor, remaining: next })
    }
    fn deserialize_tuple_struct<V: serde::de::Visitor<'de>>(self, name: &'static str, len: usize, visitor: V) -> Result<V::Value, Self::Error> {
        let next = self.remaining.checked_sub(1).ok_or_else(|| {
            serde::de::Error::custom("nesting depth limit exceeded")
        })?;
        self.inner.deserialize_tuple_struct(name, len, DepthLimitedVisitor { inner: visitor, remaining: next })
    }
    fn deserialize_map<V: serde::de::Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        let next = self.remaining.checked_sub(1).ok_or_else(|| {
            serde::de::Error::custom("nesting depth limit exceeded")
        })?;
        self.inner.deserialize_map(DepthLimitedVisitor { inner: visitor, remaining: next })
    }
    fn deserialize_struct<V: serde::de::Visitor<'de>>(self, name: &'static str, fields: &'static [&'static str], visitor: V) -> Result<V::Value, Self::Error> {
        let next = self.remaining.checked_sub(1).ok_or_else(|| {
            serde::de::Error::custom("nesting depth limit exceeded")
        })?;
        self.inner.deserialize_struct(name, fields, DepthLimitedVisitor { inner: visitor, remaining: next })
    }
    fn deserialize_enum<V: serde::de::Visitor<'de>>(self, name: &'static str, variants: &'static [&'static str], visitor: V) -> Result<V::Value, Self::Error> {
        let next = self.remaining.checked_sub(1).ok_or_else(|| {
            serde::de::Error::custom("nesting depth limit exceeded")
        })?;
        self.inner.deserialize_enum(name, variants, DepthLimitedVisitor { inner: visitor, remaining: next })
    }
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
            let mut limited = slice.take(limits.max_payload_bytes as u64);
            ciborium::de::from_reader_with_recursion_limit(
                &mut limited,
                limits.max_nesting_depth,
            )
            .map_err(|e| {
                PluginError::with_status(AbiStatusCode::InvalidArg, format!("CBOR decode failed: {e}"))
            })
        }
        WireCodec::Json => {
            validate_json_nesting_depth(slice, limits.max_nesting_depth)?;
            serde_json::from_slice(slice).map_err(|e| {
                PluginError::with_status(AbiStatusCode::InvalidArg, format!("JSON decode failed: {e}"))
            })
        }
        WireCodec::Postcard => {
            let mut de = postcard::Deserializer::from_bytes(slice);
            T::deserialize(DepthLimitedDeserializer::new(&mut de, limits.max_nesting_depth))
                .map_err(|e| {
                    PluginError::with_status(
                        AbiStatusCode::InvalidArg,
                        format!("postcard decode failed: {e}"),
                    )
                })
        }
    }
}


/// Decodes a `DeserializeOwned` configuration payload using `codec` under
/// [`BoundaryLimits::DEFAULT`] size and nesting-depth caps.
pub(crate) fn decode_serde_config<T: serde::de::DeserializeOwned>(
    codec: WireCodec,
    slice: &[u8],
) -> PluginResult<T> {
    let limits = BoundaryLimits::DEFAULT;
    if slice.len() > limits.max_payload_bytes {
        return Err(PluginError::with_status(
            AbiStatusCode::QuotaExceeded,
            format!(
                "config payload size {} exceeds limit {}",
                slice.len(),
                limits.max_payload_bytes
            ),
        ));
    }
    match codec {
        WireCodec::Json => {
            validate_json_nesting_depth(slice, limits.max_nesting_depth)?;
            serde_json::from_slice(slice).map_err(|e| {
                PluginError::with_status(
                    AbiStatusCode::InvalidArg,
                    format!("failed to deserialize JSON config: {e}"),
                )
            })
        }
        WireCodec::Cbor => {
            let mut limited = slice.take(limits.max_payload_bytes as u64);
            ciborium::de::from_reader_with_recursion_limit(
                &mut limited,
                limits.max_nesting_depth,
            )
            .map_err(|e| {
                PluginError::with_status(
                    AbiStatusCode::InvalidArg,
                    format!("failed to deserialize CBOR config: {e}"),
                )
            })
        }
        WireCodec::Postcard => {
            let mut de = postcard::Deserializer::from_bytes(slice);
            T::deserialize(DepthLimitedDeserializer::new(&mut de, limits.max_nesting_depth))
                .map_err(|e| {
                    PluginError::with_status(
                        AbiStatusCode::InvalidArg,
                        format!("failed to deserialize postcard config: {e}"),
                    )
                })
        }
        WireCodec::Rkyv => Err(PluginError::with_status(
            AbiStatusCode::CodecUnsupported,
            "Wasm guest config decoding does not support rkyv; use json, cbor, or postcard",
        )),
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

    /// Returns the preferred wire codec negotiated with the target service,
    /// intersecting against the client's `local_codecs` mask (`S4`).
    fn negotiate_codec_with_mask(
        &self,
        service: &str,
        fingerprint: ContractFingerprint,
        local_codecs: CodecMask,
    ) -> PluginResult<WireCodec> {
        let codec = self.negotiate_codec(service, fingerprint)?;
        if local_codecs.contains(codec) {
            Ok(codec)
        } else {
            Err(PluginError::with_status(
                AbiStatusCode::CodecUnsupported,
                format!(
                    "negotiated codec `{codec:?}` for service `{service}` is not in client codec mask"
                ),
            ))
        }
    }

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

    /// Encodes `request` using a codec intersected with `local_codecs` and
    /// invokes `method` asynchronously.
    fn invoke_async_with_codecs<Req>(
        &self,
        service: &str,
        fingerprint: ContractFingerprint,
        local_codecs: CodecMask,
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
        self.invoke_async_with_codecs(service, fingerprint, CodecMask::ALL, method, request)
    }

    fn invoke_async_with_codecs<Req>(
        &self,
        service: &str,
        fingerprint: ContractFingerprint,
        local_codecs: CodecMask,
        method: &str,
        request: &Req,
    ) -> BoxFuture<'static, PluginResult<(WireCodec, AbiBytes)>>
    where
        Req: Serialize
            + for<'a> rkyv::Serialize<PortableRkyvSerializer<'a>>,
    {
        let codec = match self.negotiate_codec_with_mask(service, fingerprint, local_codecs) {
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
        let (wire, guard) = match result {
            Ok(rx) => {
                let (handle, guard) = rx.into_abi_guarded_with_ctx(ctx, codec)?;
                (WireResult::Ok(handle), Some(guard))
            }
            Err(err) => (WireResult::Err(err), None),
        };
        let encoded = encode_portable(codec, &wire)?;
        if let Some(guard) = guard {
            guard.commit();
        }
        Ok(encoded)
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

/// 16-byte aligned binary payload DTO wrapper backed by [`AbiBytes`] (`#19`).
///
/// Implements `serde::{Serialize, Deserialize}` and `rkyv::{Archive, Serialize, Deserialize}`
/// so `#[cordis_data]` structs can embed zero-copy-aligned binary payloads cleanly.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct AlignedBytes(AbiBytes);

impl AlignedBytes {
    /// Empty 16-byte aligned buffer.
    pub const EMPTY: Self = Self(AbiBytes::EMPTY);

    /// Wraps an existing [`AbiBytes`].
    #[must_use]
    pub const fn new(bytes: AbiBytes) -> Self {
        Self(bytes)
    }

    /// Copies a byte slice into a 16-byte aligned [`AbiBytes`] buffer.
    #[must_use]
    pub fn from_slice(bytes: &[u8]) -> Self {
        Self(AbiBytes::from_slice(bytes))
    }

    /// Returns a reference to the inner [`AbiBytes`].
    #[must_use]
    pub const fn as_abi_bytes(&self) -> &AbiBytes {
        &self.0
    }

    /// Unwraps the inner [`AbiBytes`].
    #[must_use]
    pub fn into_abi_bytes(self) -> AbiBytes {
        self.0
    }
}

impl core::ops::Deref for AlignedBytes {
    type Target = [u8];

    #[inline]
    fn deref(&self) -> &[u8] {
        self.0.as_slice()
    }
}

impl AsRef<[u8]> for AlignedBytes {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        self.0.as_slice()
    }
}

impl From<AbiBytes> for AlignedBytes {
    #[inline]
    fn from(bytes: AbiBytes) -> Self {
        Self(bytes)
    }
}

impl From<Vec<u8>> for AlignedBytes {
    #[inline]
    fn from(bytes: Vec<u8>) -> Self {
        Self(AbiBytes::from_vec(bytes))
    }
}

impl From<AlignedBytes> for AbiBytes {
    #[inline]
    fn from(bytes: AlignedBytes) -> Self {
        bytes.0
    }
}

impl Serialize for AlignedBytes {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_bytes(self.0.as_slice())
    }
}

impl<'de> Deserialize<'de> for AlignedBytes {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct AlignedBytesVisitor;
        impl<'de> serde::de::Visitor<'de> for AlignedBytesVisitor {
            type Value = AlignedBytes;

            fn expecting(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                f.write_str("a byte buffer")
            }

            fn visit_bytes<E: serde::de::Error>(self, v: &[u8]) -> Result<Self::Value, E> {
                Ok(AlignedBytes::from_slice(v))
            }

            fn visit_byte_buf<E: serde::de::Error>(self, v: Vec<u8>) -> Result<Self::Value, E> {
                Ok(AlignedBytes::from(v))
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                let mut out = Vec::with_capacity(seq.size_hint().unwrap_or(0).min(4096));
                while let Some(b) = seq.next_element::<u8>()? {
                    out.push(b);
                }
                Ok(AlignedBytes::from(out))
            }
        }
        deserializer.deserialize_byte_buf(AlignedBytesVisitor)
    }
}

impl Archive for AlignedBytes {
    type Archived = rkyv::vec::ArchivedVec<u8>;
    type Resolver = rkyv::vec::VecResolver;

    fn resolve(&self, resolver: Self::Resolver, out: rkyv::Place<Self::Archived>) {
        rkyv::vec::ArchivedVec::resolve_from_slice(self.0.as_slice(), resolver, out);
    }
}

impl<S> RkyvSerialize<S> for AlignedBytes
where
    S: rkyv::rancor::Fallible + rkyv::ser::Allocator + rkyv::ser::Writer + ?Sized,
{
    fn serialize(&self, serializer: &mut S) -> Result<Self::Resolver, S::Error> {
        rkyv::vec::ArchivedVec::serialize_from_slice(self.0.as_slice(), serializer)
    }
}

impl<D> RkyvDeserialize<AlignedBytes, D> for rkyv::vec::ArchivedVec<u8>
where
    D: rkyv::rancor::Fallible + ?Sized,
{
    fn deserialize(&self, _deserializer: &mut D) -> Result<AlignedBytes, D::Error> {
        Ok(AlignedBytes::from_slice(self.as_slice()))
    }
}

impl<A, T> PortableReturnEncoder<(A, crate::CordisStreamRx<T>)>
where
    A: Serialize + for<'a> rkyv::Serialize<PortableRkyvSerializer<'a>>,
    T: Send + 'static + Serialize + for<'a> rkyv::Serialize<PortableRkyvSerializer<'a>>,
{
    pub fn encode_return(
        &self,
        ctx: Option<&crate::Context>,
        codec: WireCodec,
        result: PluginResult<(A, crate::CordisStreamRx<T>)>,
    ) -> PluginResult<AbiBytes> {
        let (wire, guard) = match result {
            Ok((meta, rx)) => {
                let (handle, guard) = rx.into_abi_guarded_with_ctx(ctx, codec)?;
                (WireResult::Ok((meta, handle)), Some(guard))
            }
            Err(err) => (WireResult::Err(err), None),
        };
        let encoded = encode_portable(codec, &wire)?;
        if let Some(guard) = guard {
            guard.commit();
        }
        Ok(encoded)
    }
}

impl<T, B> PortableReturnEncoder<(crate::CordisStreamRx<T>, B)>
where
    T: Send + 'static + Serialize + for<'a> rkyv::Serialize<PortableRkyvSerializer<'a>>,
    B: Serialize + for<'a> rkyv::Serialize<PortableRkyvSerializer<'a>>,
{
    pub fn encode_return(
        &self,
        ctx: Option<&crate::Context>,
        codec: WireCodec,
        result: PluginResult<(crate::CordisStreamRx<T>, B)>,
    ) -> PluginResult<AbiBytes> {
        let (wire, guard) = match result {
            Ok((rx, meta)) => {
                let (handle, guard) = rx.into_abi_guarded_with_ctx(ctx, codec)?;
                (WireResult::Ok((handle, meta)), Some(guard))
            }
            Err(err) => (WireResult::Err(err), None),
        };
        let encoded = encode_portable(codec, &wire)?;
        if let Some(guard) = guard {
            guard.commit();
        }
        Ok(encoded)
    }
}

impl<A, T> PortableReturnDecoder<(A, crate::CordisStreamRx<T>)>
where
    A: for<'de> Deserialize<'de> + Archive,
    A::Archived: for<'a> rkyv::bytecheck::CheckBytes<
            rkyv::api::high::HighValidator<'a, rkyv::rancor::Error>,
        > + rkyv::Deserialize<A, rkyv::api::high::HighDeserializer<rkyv::rancor::Error>>,
    T: 'static,
{
    pub fn decode_return(
        &self,
        ctx: Option<&crate::Context>,
        codec: WireCodec,
        bytes: &AbiBytes,
    ) -> PluginResult<WireResult<(A, crate::CordisStreamRx<T>), PluginError>> {
        match decode_portable::<WireResult<(A, crate::AbiStreamRxHandle), PluginError>>(
            codec, bytes,
        )? {
            WireResult::Ok((meta, handle)) => {
                let ctx = ctx.ok_or_else(|| {
                    PluginError::with_status(
                        AbiStatusCode::Unavailable,
                        "cannot materialize CordisStreamRx without an active Context on PortableTransport",
                    )
                })?;
                let rx = <crate::CordisStreamRx<T> as crate::CordisFfiTransfer>::from_abi(
                    handle, ctx,
                )?;
                Ok(WireResult::Ok((meta, rx)))
            }
            WireResult::Err(err) => Ok(WireResult::Err(err)),
        }
    }
}

impl<T, B> PortableReturnDecoder<(crate::CordisStreamRx<T>, B)>
where
    T: 'static,
    B: for<'de> Deserialize<'de> + Archive,
    B::Archived: for<'a> rkyv::bytecheck::CheckBytes<
            rkyv::api::high::HighValidator<'a, rkyv::rancor::Error>,
        > + rkyv::Deserialize<B, rkyv::api::high::HighDeserializer<rkyv::rancor::Error>>,
{
    pub fn decode_return(
        &self,
        ctx: Option<&crate::Context>,
        codec: WireCodec,
        bytes: &AbiBytes,
    ) -> PluginResult<WireResult<(crate::CordisStreamRx<T>, B), PluginError>> {
        match decode_portable::<WireResult<(crate::AbiStreamRxHandle, B), PluginError>>(
            codec, bytes,
        )? {
            WireResult::Ok((handle, meta)) => {
                let ctx = ctx.ok_or_else(|| {
                    PluginError::with_status(
                        AbiStatusCode::Unavailable,
                        "cannot materialize CordisStreamRx without an active Context on PortableTransport",
                    )
                })?;
                let rx = <crate::CordisStreamRx<T> as crate::CordisFfiTransfer>::from_abi(
                    handle, ctx,
                )?;
                Ok(WireResult::Ok((rx, meta)))
            }
            WireResult::Err(err) => Ok(WireResult::Err(err)),
        }
    }
}
