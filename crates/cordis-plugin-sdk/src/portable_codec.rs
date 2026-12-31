//! Multi-codec portable wire serialization (`rkyv`, `CBOR`, `JSON`, `postcard`),
//! single-pass bounded decoding (`BoundaryLimits`), and async-only
//! [`PortableTransport`].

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
    fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
        self.inner.visit_unit()
    }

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

    fn deserialize_any<V: serde::de::Visitor<'de>>(
        self,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        let next = self
            .remaining
            .checked_sub(1)
            .ok_or_else(|| serde::de::Error::custom("nesting depth limit exceeded"))?;
        self.inner.deserialize_any(DepthLimitedVisitor {
            inner: visitor,
            remaining: next,
        })
    }
    fn deserialize_bool<V: serde::de::Visitor<'de>>(
        self,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_bool(visitor)
    }
    fn deserialize_i8<V: serde::de::Visitor<'de>>(
        self,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_i8(visitor)
    }
    fn deserialize_i16<V: serde::de::Visitor<'de>>(
        self,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_i16(visitor)
    }
    fn deserialize_i32<V: serde::de::Visitor<'de>>(
        self,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_i32(visitor)
    }
    fn deserialize_i64<V: serde::de::Visitor<'de>>(
        self,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_i64(visitor)
    }
    fn deserialize_i128<V: serde::de::Visitor<'de>>(
        self,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_i128(visitor)
    }
    fn deserialize_u8<V: serde::de::Visitor<'de>>(
        self,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_u8(visitor)
    }
    fn deserialize_u16<V: serde::de::Visitor<'de>>(
        self,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_u16(visitor)
    }
    fn deserialize_u32<V: serde::de::Visitor<'de>>(
        self,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_u32(visitor)
    }
    fn deserialize_u64<V: serde::de::Visitor<'de>>(
        self,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_u64(visitor)
    }
    fn deserialize_u128<V: serde::de::Visitor<'de>>(
        self,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_u128(visitor)
    }
    fn deserialize_f32<V: serde::de::Visitor<'de>>(
        self,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_f32(visitor)
    }
    fn deserialize_f64<V: serde::de::Visitor<'de>>(
        self,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_f64(visitor)
    }
    fn deserialize_char<V: serde::de::Visitor<'de>>(
        self,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_char(visitor)
    }
    fn deserialize_str<V: serde::de::Visitor<'de>>(
        self,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_str(visitor)
    }
    fn deserialize_string<V: serde::de::Visitor<'de>>(
        self,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_string(visitor)
    }
    fn deserialize_bytes<V: serde::de::Visitor<'de>>(
        self,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_bytes(visitor)
    }
    fn deserialize_byte_buf<V: serde::de::Visitor<'de>>(
        self,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_byte_buf(visitor)
    }
    fn deserialize_unit<V: serde::de::Visitor<'de>>(
        self,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_unit(visitor)
    }
    fn deserialize_unit_struct<V: serde::de::Visitor<'de>>(
        self,
        name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_unit_struct(name, visitor)
    }
    fn deserialize_identifier<V: serde::de::Visitor<'de>>(
        self,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_identifier(visitor)
    }
    fn deserialize_ignored_any<V: serde::de::Visitor<'de>>(
        self,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_ignored_any(visitor)
    }
    fn is_human_readable(&self) -> bool {
        self.inner.is_human_readable()
    }

    fn deserialize_option<V: serde::de::Visitor<'de>>(
        self,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        let next = self
            .remaining
            .checked_sub(1)
            .ok_or_else(|| serde::de::Error::custom("nesting depth limit exceeded"))?;
        self.inner.deserialize_option(DepthLimitedVisitor {
            inner: visitor,
            remaining: next,
        })
    }
    fn deserialize_newtype_struct<V: serde::de::Visitor<'de>>(
        self,
        name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        let next = self
            .remaining
            .checked_sub(1)
            .ok_or_else(|| serde::de::Error::custom("nesting depth limit exceeded"))?;
        self.inner.deserialize_newtype_struct(
            name,
            DepthLimitedVisitor {
                inner: visitor,
                remaining: next,
            },
        )
    }
    fn deserialize_seq<V: serde::de::Visitor<'de>>(
        self,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        let next = self
            .remaining
            .checked_sub(1)
            .ok_or_else(|| serde::de::Error::custom("nesting depth limit exceeded"))?;
        self.inner.deserialize_seq(DepthLimitedVisitor {
            inner: visitor,
            remaining: next,
        })
    }
    fn deserialize_tuple<V: serde::de::Visitor<'de>>(
        self,
        len: usize,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        let next = self
            .remaining
            .checked_sub(1)
            .ok_or_else(|| serde::de::Error::custom("nesting depth limit exceeded"))?;
        self.inner.deserialize_tuple(
            len,
            DepthLimitedVisitor {
                inner: visitor,
                remaining: next,
            },
        )
    }
    fn deserialize_tuple_struct<V: serde::de::Visitor<'de>>(
        self,
        name: &'static str,
        len: usize,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        let next = self
            .remaining
            .checked_sub(1)
            .ok_or_else(|| serde::de::Error::custom("nesting depth limit exceeded"))?;
        self.inner.deserialize_tuple_struct(
            name,
            len,
            DepthLimitedVisitor {
                inner: visitor,
                remaining: next,
            },
        )
    }
    fn deserialize_map<V: serde::de::Visitor<'de>>(
        self,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        let next = self
            .remaining
            .checked_sub(1)
            .ok_or_else(|| serde::de::Error::custom("nesting depth limit exceeded"))?;
        self.inner.deserialize_map(DepthLimitedVisitor {
            inner: visitor,
            remaining: next,
        })
    }
    fn deserialize_struct<V: serde::de::Visitor<'de>>(
        self,
        name: &'static str,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        let next = self
            .remaining
            .checked_sub(1)
            .ok_or_else(|| serde::de::Error::custom("nesting depth limit exceeded"))?;
        self.inner.deserialize_struct(
            name,
            fields,
            DepthLimitedVisitor {
                inner: visitor,
                remaining: next,
            },
        )
    }
    fn deserialize_enum<V: serde::de::Visitor<'de>>(
        self,
        name: &'static str,
        variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        let next = self
            .remaining
            .checked_sub(1)
            .ok_or_else(|| serde::de::Error::custom("nesting depth limit exceeded"))?;
        self.inner.deserialize_enum(
            name,
            variants,
            DepthLimitedVisitor {
                inner: visitor,
                remaining: next,
            },
        )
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
    struct BoundedPostcardFlavor {
        writer: AbiBytesWriter,
    }
    impl postcard::ser_flavors::Flavor for BoundedPostcardFlavor {
        type Output = AbiBytes;
        fn try_extend(&mut self, data: &[u8]) -> postcard::Result<()> {
            self.writer
                .try_write_bytes(data)
                .map_err(|_| postcard::Error::SerializeBufferFull)
        }
        fn try_push(&mut self, data: u8) -> postcard::Result<()> {
            self.writer
                .try_write_bytes(&[data])
                .map_err(|_| postcard::Error::SerializeBufferFull)
        }
        fn finalize(self) -> postcard::Result<Self::Output> {
            Ok(self.writer.finish())
        }
    }

    let bytes = match codec {
        WireCodec::Rkyv => {
            let writer = rkyv::api::high::to_bytes_in::<_, rkyv::rancor::Error>(
                value,
                AbiBytesWriter::with_capacity_and_limit(256, limits.max_payload_bytes),
            )
            .map_err(|e| {
                let msg = e.to_string();
                let status = if msg.contains("exceeds limit") || msg.contains("overflowed usize") {
                    AbiStatusCode::QuotaExceeded
                } else {
                    AbiStatusCode::InvalidArg
                };
                PluginError::with_status(status, format!("rkyv encode failed: {msg}"))
            })?;
            writer.finish()
        }
        WireCodec::Cbor => {
            let mut writer = AbiBytesWriter::with_capacity_and_limit(128, limits.max_payload_bytes);
            if let Err(e) = ciborium::ser::into_writer(value, &mut writer) {
                let status = if writer.limit_exceeded() {
                    AbiStatusCode::QuotaExceeded
                } else {
                    AbiStatusCode::InvalidArg
                };
                return Err(PluginError::with_status(
                    status,
                    format!("CBOR encode failed: {e}"),
                ));
            }
            writer.finish()
        }
        WireCodec::Json => {
            let mut writer = AbiBytesWriter::with_capacity_and_limit(128, limits.max_payload_bytes);
            if let Err(e) = serde_json::to_writer(&mut writer, value) {
                let status = if writer.limit_exceeded() {
                    AbiStatusCode::QuotaExceeded
                } else {
                    AbiStatusCode::InvalidArg
                };
                return Err(PluginError::with_status(
                    status,
                    format!("JSON encode failed: {e}"),
                ));
            }
            writer.finish()
        }
        WireCodec::Postcard => postcard::serialize_with_flavor(
            value,
            BoundedPostcardFlavor {
                writer: AbiBytesWriter::with_capacity_and_limit(128, limits.max_payload_bytes),
            },
        )
        .map_err(|e| {
            let status = if matches!(e, postcard::Error::SerializeBufferFull) {
                AbiStatusCode::QuotaExceeded
            } else {
                AbiStatusCode::InvalidArg
            };
            PluginError::with_status(status, format!("postcard encode failed: {e}"))
        })?,
    };
    Ok(bytes)
}

/// Decodes a value from an [`AbiBytes`] buffer using `codec`, enforcing
/// [`BoundaryLimits::DEFAULT`] on payload size and nesting depth.
pub fn decode_portable<T>(codec: WireCodec, bytes: &AbiBytes) -> PluginResult<T>
where
    T: for<'de> Deserialize<'de> + Archive,
    T::Archived: for<'a> rkyv::bytecheck::CheckBytes<rkyv::api::high::HighValidator<'a, rkyv::rancor::Error>>
        + rkyv::Deserialize<T, rkyv::api::high::HighDeserializer<rkyv::rancor::Error>>,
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
            let mut cursor = std::io::Cursor::new(slice);
            let value = ciborium::de::from_reader_with_recursion_limit(
                &mut cursor,
                limits.max_nesting_depth,
            )
            .map_err(|e| {
                PluginError::with_status(
                    AbiStatusCode::InvalidArg,
                    format!("CBOR decode failed: {e}"),
                )
            })?;
            if (cursor.position() as usize) != slice.len() {
                return Err(PluginError::with_status(
                    AbiStatusCode::InvalidArg,
                    format!(
                        "CBOR decode failed: {} unconsumed trailing bytes",
                        slice.len().saturating_sub(cursor.position() as usize)
                    ),
                ));
            }
            Ok(value)
        }
        WireCodec::Json => {
            validate_json_nesting_depth(slice, limits.max_nesting_depth)?;
            serde_json::from_slice(slice).map_err(|e| {
                PluginError::with_status(
                    AbiStatusCode::InvalidArg,
                    format!("JSON decode failed: {e}"),
                )
            })
        }
        WireCodec::Postcard => {
            let mut de = postcard::Deserializer::from_bytes(slice);
            let value = T::deserialize(DepthLimitedDeserializer::new(
                &mut de,
                limits.max_nesting_depth,
            ))
            .map_err(|e| {
                PluginError::with_status(
                    AbiStatusCode::InvalidArg,
                    format!("postcard decode failed: {e}"),
                )
            })?;
            let rest = de.finalize().map_err(|e| {
                PluginError::with_status(
                    AbiStatusCode::InvalidArg,
                    format!("postcard finalize failed: {e}"),
                )
            })?;
            if !rest.is_empty() {
                return Err(PluginError::with_status(
                    AbiStatusCode::InvalidArg,
                    format!(
                        "postcard decode failed: {} unconsumed trailing bytes",
                        rest.len()
                    ),
                ));
            }
            Ok(value)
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
            let mut cursor = std::io::Cursor::new(slice);
            let value = ciborium::de::from_reader_with_recursion_limit(
                &mut cursor,
                limits.max_nesting_depth,
            )
            .map_err(|e| {
                PluginError::with_status(
                    AbiStatusCode::InvalidArg,
                    format!("failed to deserialize CBOR config: {e}"),
                )
            })?;
            if (cursor.position() as usize) != slice.len() {
                return Err(PluginError::with_status(
                    AbiStatusCode::InvalidArg,
                    format!(
                        "failed to deserialize CBOR config: {} unconsumed trailing bytes",
                        slice.len().saturating_sub(cursor.position() as usize)
                    ),
                ));
            }
            Ok(value)
        }
        WireCodec::Postcard => {
            let mut de = postcard::Deserializer::from_bytes(slice);
            let value = T::deserialize(DepthLimitedDeserializer::new(
                &mut de,
                limits.max_nesting_depth,
            ))
            .map_err(|e| {
                PluginError::with_status(
                    AbiStatusCode::InvalidArg,
                    format!("failed to deserialize postcard config: {e}"),
                )
            })?;
            let rest = de.finalize().map_err(|e| {
                PluginError::with_status(
                    AbiStatusCode::InvalidArg,
                    format!("failed to finalize postcard config: {e}"),
                )
            })?;
            if !rest.is_empty() {
                return Err(PluginError::with_status(
                    AbiStatusCode::InvalidArg,
                    format!(
                        "failed to deserialize postcard config: {} unconsumed trailing bytes",
                        rest.len()
                    ),
                ));
            }
            Ok(value)
        }
        WireCodec::Rkyv => Err(PluginError::with_status(
            AbiStatusCode::CodecUnsupported,
            "Wasm guest config decoding does not support rkyv; use json, cbor, or postcard",
        )),
    }
}

/// Encodes `value` into a 16-byte aligned [`AbiBytes`] buffer using a pure-`serde`
/// codec (`Json`, `Cbor`, or `Postcard`) under [`BoundaryLimits::DEFAULT`].
///
/// Rejects `WireCodec::Rkyv` with [`AbiStatusCode::CodecUnsupported`].
pub fn encode_serde_portable<T: Serialize>(codec: WireCodec, value: &T) -> PluginResult<AbiBytes> {
    let limits = BoundaryLimits::DEFAULT;
    struct BoundedPostcardFlavor {
        writer: AbiBytesWriter,
    }
    impl postcard::ser_flavors::Flavor for BoundedPostcardFlavor {
        type Output = AbiBytes;
        fn try_extend(&mut self, data: &[u8]) -> postcard::Result<()> {
            self.writer
                .try_write_bytes(data)
                .map_err(|_| postcard::Error::SerializeBufferFull)
        }
        fn try_push(&mut self, data: u8) -> postcard::Result<()> {
            self.writer
                .try_write_bytes(&[data])
                .map_err(|_| postcard::Error::SerializeBufferFull)
        }
        fn finalize(self) -> postcard::Result<Self::Output> {
            Ok(self.writer.finish())
        }
    }

    match codec {
        WireCodec::Rkyv => Err(PluginError::with_status(
            AbiStatusCode::CodecUnsupported,
            "encode_serde_portable does not support WireCodec::Rkyv",
        )),
        WireCodec::Cbor => {
            let mut writer = AbiBytesWriter::with_capacity_and_limit(128, limits.max_payload_bytes);
            if let Err(e) = ciborium::ser::into_writer(value, &mut writer) {
                let status = if writer.limit_exceeded() {
                    AbiStatusCode::QuotaExceeded
                } else {
                    AbiStatusCode::InvalidArg
                };
                return Err(PluginError::with_status(
                    status,
                    format!("CBOR encode failed: {e}"),
                ));
            }
            Ok(writer.finish())
        }
        WireCodec::Json => {
            let mut writer = AbiBytesWriter::with_capacity_and_limit(128, limits.max_payload_bytes);
            if let Err(e) = serde_json::to_writer(&mut writer, value) {
                let status = if writer.limit_exceeded() {
                    AbiStatusCode::QuotaExceeded
                } else {
                    AbiStatusCode::InvalidArg
                };
                return Err(PluginError::with_status(
                    status,
                    format!("JSON encode failed: {e}"),
                ));
            }
            Ok(writer.finish())
        }
        WireCodec::Postcard => postcard::serialize_with_flavor(
            value,
            BoundedPostcardFlavor {
                writer: AbiBytesWriter::with_capacity_and_limit(128, limits.max_payload_bytes),
            },
        )
        .map_err(|e| {
            let status = if matches!(e, postcard::Error::SerializeBufferFull) {
                AbiStatusCode::QuotaExceeded
            } else {
                AbiStatusCode::InvalidArg
            };
            PluginError::with_status(status, format!("postcard encode failed: {e}"))
        }),
    }
}

/// Decodes a `DeserializeOwned` value from `bytes` using a pure-`serde` codec
/// (`Json`, `Cbor`, or `Postcard`) under [`BoundaryLimits::DEFAULT`].
///
/// Rejects `WireCodec::Rkyv` with [`AbiStatusCode::CodecUnsupported`].
pub fn decode_serde_portable<T: serde::de::DeserializeOwned>(
    codec: WireCodec,
    bytes: &[u8],
) -> PluginResult<T> {
    if codec == WireCodec::Rkyv {
        return Err(PluginError::with_status(
            AbiStatusCode::CodecUnsupported,
            "decode_serde_portable does not support WireCodec::Rkyv",
        ));
    }
    decode_serde_config(codec, bytes)
}

/// Returns the pure-`serde` codec mask obtained by removing `WireCodec::Rkyv`.
#[inline]
pub(crate) fn mask_serde_codecs(mask: CodecMask) -> CodecMask {
    let serde_bits = WireCodec::Json.bit() | WireCodec::Cbor.bit() | WireCodec::Postcard.bit();
    CodecMask::from_bits(mask.bits() & serde_bits).unwrap_or(CodecMask::EMPTY)
}

/// Validates an `rkyv`-encoded [`AbiBytes`] payload in place and returns a
/// zero-copy [`ArchivedView<T>`] without allocating or deserializing `T`.
pub fn decode_archived<T>(codec: WireCodec, bytes: &AbiBytes) -> PluginResult<ArchivedView<T>>
where
    T: Archive,
    T::Archived: rkyv::Portable
        + for<'a> rkyv::bytecheck::CheckBytes<rkyv::api::high::HighValidator<'a, rkyv::rancor::Error>>,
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
    fn negotiate_codec(
        &self,
        service: &str,
        fingerprint: ContractFingerprint,
    ) -> PluginResult<WireCodec>;

    /// Returns the preferred wire codec negotiated with the target service,
    /// intersecting against the client's `local_codecs` mask.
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
        Req: Serialize + for<'a> rkyv::Serialize<PortableRkyvSerializer<'a>>;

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
        Req: Serialize + for<'a> rkyv::Serialize<PortableRkyvSerializer<'a>>;

    /// Encodes `request` using a pure-`serde` codec intersected with
    /// `local_codecs` (never negotiating `WireCodec::Rkyv`) and invokes
    /// `method` asynchronously.
    fn invoke_async_with_serde_codecs<Req>(
        &self,
        service: &str,
        fingerprint: ContractFingerprint,
        local_codecs: CodecMask,
        method: &str,
        request: &Req,
    ) -> BoxFuture<'static, PluginResult<(WireCodec, AbiBytes)>>
    where
        Req: serde::Serialize;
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
        Req: Serialize + for<'a> rkyv::Serialize<PortableRkyvSerializer<'a>>,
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
        Req: Serialize + for<'a> rkyv::Serialize<PortableRkyvSerializer<'a>>,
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

    fn invoke_async_with_serde_codecs<Req>(
        &self,
        service: &str,
        fingerprint: ContractFingerprint,
        local_codecs: CodecMask,
        method: &str,
        request: &Req,
    ) -> BoxFuture<'static, PluginResult<(WireCodec, AbiBytes)>>
    where
        Req: serde::Serialize,
    {
        let serde_mask = mask_serde_codecs(local_codecs);
        let codec = match self.negotiate_codec_with_mask(service, fingerprint, serde_mask) {
            Ok(c) => c,
            Err(e) => return Box::pin(async move { Err(e) }),
        };
        let payload = match encode_serde_portable(codec, request) {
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
                let rx =
                    <crate::CordisStreamRx<T> as crate::CordisFfiTransfer>::from_abi(handle, ctx)?;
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
    T::Archived: for<'a> rkyv::bytecheck::CheckBytes<rkyv::api::high::HighValidator<'a, rkyv::rancor::Error>>
        + rkyv::Deserialize<T, rkyv::api::high::HighDeserializer<rkyv::rancor::Error>>,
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

/// Autoref-specialized pure-`serde` return-value encoder used by
/// `#[cordis_service(portable, serde)]` (and pure-`serde` stream returns).
#[doc(hidden)]
pub struct SerdeReturnEncoder<T>(core::marker::PhantomData<fn() -> T>);

impl<T> SerdeReturnEncoder<T> {
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self(core::marker::PhantomData)
    }
}

impl<T> Default for SerdeReturnEncoder<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> SerdeReturnEncoder<crate::CordisStreamRx<T>>
where
    T: Send + 'static + Serialize,
{
    pub fn encode_return(
        &self,
        ctx: Option<&crate::Context>,
        codec: WireCodec,
        result: PluginResult<crate::CordisStreamRx<T>>,
    ) -> PluginResult<AbiBytes> {
        let (wire, guard) = match result {
            Ok(rx) => {
                let (handle, guard) = rx.into_abi_guarded_with_ctx_serde(ctx, codec)?;
                (WireResult::Ok(handle), Some(guard))
            }
            Err(err) => (WireResult::Err(err), None),
        };
        let encoded = encode_serde_portable(codec, &wire)?;
        if let Some(guard) = guard {
            guard.commit();
        }
        Ok(encoded)
    }
}

impl<A, T> SerdeReturnEncoder<(A, crate::CordisStreamRx<T>)>
where
    A: Serialize,
    T: Send + 'static + Serialize,
{
    pub fn encode_return(
        &self,
        ctx: Option<&crate::Context>,
        codec: WireCodec,
        result: PluginResult<(A, crate::CordisStreamRx<T>)>,
    ) -> PluginResult<AbiBytes> {
        let (wire, guard) = match result {
            Ok((meta, rx)) => {
                let (handle, guard) = rx.into_abi_guarded_with_ctx_serde(ctx, codec)?;
                (WireResult::Ok((meta, handle)), Some(guard))
            }
            Err(err) => (WireResult::Err(err), None),
        };
        let encoded = encode_serde_portable(codec, &wire)?;
        if let Some(guard) = guard {
            guard.commit();
        }
        Ok(encoded)
    }
}

impl<T, B> SerdeReturnEncoder<(crate::CordisStreamRx<T>, B)>
where
    T: Send + 'static + Serialize,
    B: Serialize,
{
    pub fn encode_return(
        &self,
        ctx: Option<&crate::Context>,
        codec: WireCodec,
        result: PluginResult<(crate::CordisStreamRx<T>, B)>,
    ) -> PluginResult<AbiBytes> {
        let (wire, guard) = match result {
            Ok((rx, meta)) => {
                let (handle, guard) = rx.into_abi_guarded_with_ctx_serde(ctx, codec)?;
                (WireResult::Ok((handle, meta)), Some(guard))
            }
            Err(err) => (WireResult::Err(err), None),
        };
        let encoded = encode_serde_portable(codec, &wire)?;
        if let Some(guard) = guard {
            guard.commit();
        }
        Ok(encoded)
    }
}

/// Fallback trait for [`SerdeReturnEncoder`] covering all ordinary `serde` types.
#[doc(hidden)]
pub trait SerdeReturnEncoderFallback<T> {
    fn encode_return(
        &self,
        ctx: Option<&crate::Context>,
        codec: WireCodec,
        result: PluginResult<T>,
    ) -> PluginResult<AbiBytes>;
}

impl<T> SerdeReturnEncoderFallback<T> for &SerdeReturnEncoder<T>
where
    T: Serialize,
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
        encode_serde_portable(codec, &wire)
    }
}

/// Autoref-specialized pure-`serde` return-value decoder used by
/// `#[cordis_service(portable, serde)]` client proxies.
#[doc(hidden)]
pub struct SerdeReturnDecoder<T>(core::marker::PhantomData<fn() -> T>);

impl<T> SerdeReturnDecoder<T> {
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self(core::marker::PhantomData)
    }
}

impl<T> Default for SerdeReturnDecoder<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: Send + 'static> SerdeReturnDecoder<crate::CordisStreamRx<T>> {
    pub fn decode_return(
        &self,
        ctx: Option<&crate::Context>,
        codec: WireCodec,
        bytes: &AbiBytes,
    ) -> PluginResult<WireResult<crate::CordisStreamRx<T>, PluginError>> {
        match decode_serde_portable::<WireResult<crate::AbiStreamRxHandle, PluginError>>(
            codec,
            bytes.as_slice(),
        )? {
            WireResult::Ok(handle) => {
                let ctx = ctx.ok_or_else(|| {
                    PluginError::with_status(
                        AbiStatusCode::Unavailable,
                        "cannot materialize CordisStreamRx without an active Context on PortableTransport",
                    )
                })?;
                let rx =
                    <crate::CordisStreamRx<T> as crate::CordisFfiTransfer>::from_abi(handle, ctx)?;
                Ok(WireResult::Ok(rx))
            }
            WireResult::Err(err) => Ok(WireResult::Err(err)),
        }
    }
}

impl<A, T> SerdeReturnDecoder<(A, crate::CordisStreamRx<T>)>
where
    A: serde::de::DeserializeOwned,
    T: Send + 'static,
{
    pub fn decode_return(
        &self,
        ctx: Option<&crate::Context>,
        codec: WireCodec,
        bytes: &AbiBytes,
    ) -> PluginResult<WireResult<(A, crate::CordisStreamRx<T>), PluginError>> {
        match decode_serde_portable::<WireResult<(A, crate::AbiStreamRxHandle), PluginError>>(
            codec,
            bytes.as_slice(),
        )? {
            WireResult::Ok((meta, handle)) => {
                let ctx = ctx.ok_or_else(|| {
                    PluginError::with_status(
                        AbiStatusCode::Unavailable,
                        "cannot materialize CordisStreamRx without an active Context on PortableTransport",
                    )
                })?;
                let rx =
                    <crate::CordisStreamRx<T> as crate::CordisFfiTransfer>::from_abi(handle, ctx)?;
                Ok(WireResult::Ok((meta, rx)))
            }
            WireResult::Err(err) => Ok(WireResult::Err(err)),
        }
    }
}

impl<T, B> SerdeReturnDecoder<(crate::CordisStreamRx<T>, B)>
where
    T: Send + 'static,
    B: serde::de::DeserializeOwned,
{
    pub fn decode_return(
        &self,
        ctx: Option<&crate::Context>,
        codec: WireCodec,
        bytes: &AbiBytes,
    ) -> PluginResult<WireResult<(crate::CordisStreamRx<T>, B), PluginError>> {
        match decode_serde_portable::<WireResult<(crate::AbiStreamRxHandle, B), PluginError>>(
            codec,
            bytes.as_slice(),
        )? {
            WireResult::Ok((handle, meta)) => {
                let ctx = ctx.ok_or_else(|| {
                    PluginError::with_status(
                        AbiStatusCode::Unavailable,
                        "cannot materialize CordisStreamRx without an active Context on PortableTransport",
                    )
                })?;
                let rx =
                    <crate::CordisStreamRx<T> as crate::CordisFfiTransfer>::from_abi(handle, ctx)?;
                Ok(WireResult::Ok((rx, meta)))
            }
            WireResult::Err(err) => Ok(WireResult::Err(err)),
        }
    }
}

/// Fallback trait for [`SerdeReturnDecoder`] covering all ordinary `serde` types.
#[doc(hidden)]
pub trait SerdeReturnDecoderFallback<T> {
    fn decode_return(
        &self,
        ctx: Option<&crate::Context>,
        codec: WireCodec,
        bytes: &AbiBytes,
    ) -> PluginResult<WireResult<T, PluginError>>;
}

impl<T> SerdeReturnDecoderFallback<T> for &SerdeReturnDecoder<T>
where
    T: serde::de::DeserializeOwned,
{
    fn decode_return(
        &self,
        _ctx: Option<&crate::Context>,
        codec: WireCodec,
        bytes: &AbiBytes,
    ) -> PluginResult<WireResult<T, PluginError>> {
        decode_serde_portable::<WireResult<T, PluginError>>(codec, bytes.as_slice())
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
    A::Archived: for<'a> rkyv::bytecheck::CheckBytes<rkyv::api::high::HighValidator<'a, rkyv::rancor::Error>>
        + rkyv::Deserialize<A, rkyv::api::high::HighDeserializer<rkyv::rancor::Error>>,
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
                let rx =
                    <crate::CordisStreamRx<T> as crate::CordisFfiTransfer>::from_abi(handle, ctx)?;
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
    B::Archived: for<'a> rkyv::bytecheck::CheckBytes<rkyv::api::high::HighValidator<'a, rkyv::rancor::Error>>
        + rkyv::Deserialize<B, rkyv::api::high::HighDeserializer<rkyv::rancor::Error>>,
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
                let rx =
                    <crate::CordisStreamRx<T> as crate::CordisFfiTransfer>::from_abi(handle, ctx)?;
                Ok(WireResult::Ok((rx, meta)))
            }
            WireResult::Err(err) => Ok(WireResult::Err(err)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    struct UnitMarker;

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    struct NewtypeId(u32);

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    struct PairTuple(i16, String);

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    enum SampleTag {
        Alpha,
        Beta(u16),
        Gamma { ok: bool },
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct RawByteBuf(Vec<u8>);

    impl Serialize for RawByteBuf {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            serializer.serialize_bytes(&self.0)
        }
    }

    impl<'de> Deserialize<'de> for RawByteBuf {
        fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            struct V;
            impl<'de> serde::de::Visitor<'de> for V {
                type Value = RawByteBuf;
                fn expecting(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                    f.write_str("raw byte buffer")
                }
                fn visit_bytes<E: serde::de::Error>(self, v: &[u8]) -> Result<Self::Value, E> {
                    Ok(RawByteBuf(v.to_vec()))
                }
                fn visit_byte_buf<E: serde::de::Error>(self, v: Vec<u8>) -> Result<Self::Value, E> {
                    Ok(RawByteBuf(v))
                }
            }
            deserializer.deserialize_byte_buf(V)
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct BorrowedBytes<'a>(&'a [u8]);

    impl Serialize for BorrowedBytes<'_> {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            serializer.serialize_bytes(self.0)
        }
    }

    impl<'de: 'a, 'a> Deserialize<'de> for BorrowedBytes<'a> {
        fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            struct V;
            impl<'de> serde::de::Visitor<'de> for V {
                type Value = &'de [u8];
                fn expecting(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                    f.write_str("borrowed byte slice")
                }
                fn visit_borrowed_bytes<E: serde::de::Error>(
                    self,
                    v: &'de [u8],
                ) -> Result<Self::Value, E> {
                    Ok(v)
                }
            }
            deserializer.deserialize_bytes(V).map(BorrowedBytes)
        }
    }

    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    struct AllSerdeShapes {
        b: bool,
        i_8: i8,
        i_16: i16,
        i_32: i32,
        i_64: i64,
        i_128: i128,
        u_8: u8,
        u_16: u16,
        u_32: u32,
        u_64: u64,
        u_128: u128,
        f_32: f32,
        f_64: f64,
        ch: char,
        s: String,
        bytes: RawByteBuf,
        opt_none: Option<u32>,
        opt_some: Option<u32>,
        unit: (),
        unit_struct: UnitMarker,
        newtype: NewtypeId,
        tup: (u8, i32),
        tup_struct: PairTuple,
        seq: Vec<u16>,
        map: BTreeMap<String, i32>,
        tag_a: SampleTag,
        tag_b: SampleTag,
        tag_c: SampleTag,
    }

    #[derive(
        Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Archive, RkyvSerialize, RkyvDeserialize,
    )]
    struct PortableWireRecord {
        id: u64,
        label: String,
        tags: Vec<u32>,
    }

    #[test]
    fn depth_limited_deserializer_covers_all_visitor_primitives_and_enforces_depth_and_trailing_bytes()
     {
        let mut map = BTreeMap::new();
        map.insert("k1".to_owned(), -7);
        map.insert("k2".to_owned(), 42);
        let sample = AllSerdeShapes {
            b: true,
            i_8: -8,
            i_16: -1600,
            i_32: -320_000,
            i_64: -6_400_000_000,
            i_128: -128_000_000_000_000_000_000,
            u_8: 8,
            u_16: 1600,
            u_32: 320_000,
            u_64: 6_400_000_000,
            u_128: 128_000_000_000_000_000_000,
            f_32: 1.5,
            f_64: -2.25,
            ch: '🦀',
            s: "cordis-portable".to_owned(),
            bytes: RawByteBuf(vec![1, 2, 3, 4]),
            opt_none: None,
            opt_some: Some(99),
            unit: (),
            unit_struct: UnitMarker,
            newtype: NewtypeId(77),
            tup: (9, -99),
            tup_struct: PairTuple(-12, "pair".to_owned()),
            seq: vec![10, 20, 30],
            map,
            tag_a: SampleTag::Alpha,
            tag_b: SampleTag::Beta(55),
            tag_c: SampleTag::Gamma { ok: true },
        };

        // 1. Postcard through `DepthLimitedDeserializer` exercises every typed Visitor method.
        let pc_bytes = postcard::to_allocvec(&sample).expect("postcard serialize");
        let mut pc_de = postcard::Deserializer::from_bytes(&pc_bytes);
        let decoded_pc = AllSerdeShapes::deserialize(DepthLimitedDeserializer::new(&mut pc_de, 64))
            .expect("postcard depth-limited decode");
        assert_eq!(decoded_pc, sample);

        // Borrowed `&str` and `&[u8]` plus `IgnoredAny` through `DepthLimitedDeserializer`.
        #[derive(Debug, PartialEq, Serialize, Deserialize)]
        struct BorrowedAndIgnored<'a> {
            text: &'a str,
            #[serde(borrow)]
            raw: BorrowedBytes<'a>,
            extra: u32,
        }
        #[derive(Debug, Deserialize)]
        struct PartialReader<'a> {
            text: &'a str,
            #[serde(borrow)]
            raw: BorrowedBytes<'a>,
            extra: u32,
        }
        let borrowed_in = BorrowedAndIgnored {
            text: "zero-copy-str",
            raw: BorrowedBytes(&[0xAA, 0xBB, 0xCC]),
            extra: 12345,
        };
        let borrowed_pc = postcard::to_allocvec(&borrowed_in).unwrap();
        let mut b_de = postcard::Deserializer::from_bytes(&borrowed_pc);
        let partial = PartialReader::deserialize(DepthLimitedDeserializer::new(&mut b_de, 16))
            .expect("borrowed str/bytes");
        assert_eq!(partial.extra, 12345);
        assert_eq!(partial.text, "zero-copy-str");
        assert_eq!(partial.raw.0, &[0xAA, 0xBB, 0xCC]);

        // 2. `deserialize_any` + `is_human_readable` via JSON Deserializer wrapped in `DepthLimitedDeserializer`.
        let json_raw = br#"{"flag":true,"num":42,"flt":3.5,"txt":"hi","nil":null,"arr":[1,2],"obj":{"a":"b"}}"#;
        let mut json_de = serde_json::Deserializer::from_slice(json_raw);
        let wrapped_json = DepthLimitedDeserializer::new(&mut json_de, 16);
        assert!(serde::Deserializer::is_human_readable(&wrapped_json));
        let any_val = serde_json::Value::deserialize(wrapped_json).expect("deserialize_any json");
        assert_eq!(any_val["obj"]["a"], "b");
        let mut json_ignore = serde_json::Deserializer::from_slice(json_raw);
        serde::de::IgnoredAny::deserialize(DepthLimitedDeserializer::new(&mut json_ignore, 16))
            .expect("ignored_any json");

        // 3. Depth failure fail-closed at remaining == 0.
        let mut shallow_de = postcard::Deserializer::from_bytes(&pc_bytes);
        assert!(
            AllSerdeShapes::deserialize(DepthLimitedDeserializer::new(&mut shallow_de, 1)).is_err()
        );

        // 4. Four-codec `encode_portable` / `decode_portable` roundtrip + trailing-byte rejection.
        let rec = PortableWireRecord {
            id: 9001,
            label: "quad-codec".to_owned(),
            tags: vec![1, 3, 5, 7],
        };
        for codec in [
            WireCodec::Rkyv,
            WireCodec::Cbor,
            WireCodec::Json,
            WireCodec::Postcard,
        ] {
            let encoded = encode_portable(codec, &rec).expect("encode_portable");
            let roundtrip: PortableWireRecord =
                decode_portable(codec, &encoded).expect("decode_portable");
            assert_eq!(roundtrip, rec);
        }
        for strict_codec in [WireCodec::Cbor, WireCodec::Postcard] {
            let mut raw = encode_portable(strict_codec, &rec)
                .unwrap()
                .as_slice()
                .to_vec();
            raw.push(0x00);
            let err = decode_portable::<PortableWireRecord>(strict_codec, &AbiBytes::from_vec(raw))
                .expect_err("trailing bytes must fail closed");
            assert_eq!(err.status, AbiStatusCode::InvalidArg as u32);
        }
        let deep_json = format!("{}{}", "[".repeat(65), "]".repeat(65));
        let depth_err = decode_portable::<PortableWireRecord>(
            WireCodec::Json,
            &AbiBytes::from_slice(deep_json.as_bytes()),
        )
        .expect_err("65-level JSON must fail closed");
        assert_eq!(depth_err.status, AbiStatusCode::InvalidArg as u32);

        // 5. All primitive `DepthLimitedVisitor` methods via `serde::Deserializer::deserialize_any`.
        use serde::de::IgnoredAny;
        use serde::de::value::{
            BoolDeserializer, BorrowedBytesDeserializer, BorrowedStrDeserializer,
            BytesDeserializer, CharDeserializer, Error as ValErr, F32Deserializer, F64Deserializer,
            I8Deserializer, I16Deserializer, I32Deserializer, I64Deserializer, I128Deserializer,
            StrDeserializer, StringDeserializer, U8Deserializer, U16Deserializer, U32Deserializer,
            U64Deserializer, U128Deserializer, UnitDeserializer,
        };
        macro_rules! assert_any_primitive {
            ($de:expr) => {
                assert!(
                    serde::Deserializer::deserialize_any(
                        DepthLimitedDeserializer::new($de, 4),
                        IgnoredAny,
                    )
                    .is_ok()
                );
            };
        }
        assert_any_primitive!(BoolDeserializer::<ValErr>::new(true));
        assert_any_primitive!(I8Deserializer::<ValErr>::new(-1));
        assert_any_primitive!(I16Deserializer::<ValErr>::new(-2));
        assert_any_primitive!(I32Deserializer::<ValErr>::new(-3));
        assert_any_primitive!(I64Deserializer::<ValErr>::new(-4));
        assert_any_primitive!(I128Deserializer::<ValErr>::new(-5));
        assert_any_primitive!(U8Deserializer::<ValErr>::new(1));
        assert_any_primitive!(U16Deserializer::<ValErr>::new(2));
        assert_any_primitive!(U32Deserializer::<ValErr>::new(3));
        assert_any_primitive!(U64Deserializer::<ValErr>::new(4));
        assert_any_primitive!(U128Deserializer::<ValErr>::new(5));
        assert_any_primitive!(F32Deserializer::<ValErr>::new(1.5));
        assert_any_primitive!(F64Deserializer::<ValErr>::new(2.5));
        assert_any_primitive!(CharDeserializer::<ValErr>::new('z'));
        assert_any_primitive!(StrDeserializer::<ValErr>::new("s"));
        assert_any_primitive!(BorrowedStrDeserializer::<ValErr>::new("bs"));
        assert_any_primitive!(StringDeserializer::<ValErr>::new("owned".into()));
        assert_any_primitive!(BytesDeserializer::<ValErr>::new(b"xy"));
        assert_any_primitive!(BorrowedBytesDeserializer::<ValErr>::new(b"bxy"));
        assert_any_primitive!(UnitDeserializer::<ValErr>::new());
        // Trigger `expecting` via mismatched type error formatting.
        let type_err = u32::deserialize(DepthLimitedDeserializer::new(
            StrDeserializer::<ValErr>::new("not-a-u32"),
            4,
        ))
        .expect_err("string into u32 fails");
        assert!(!type_err.to_string().is_empty());
        assert!(decode_serde_config::<PortableWireRecord>(WireCodec::Json, b"{bad-json").is_err());
        // Verify trailing-byte rejection in `decode_serde_config` for CBOR & Postcard and pre-growth `QuotaExceeded` in `encode_portable`.
        let valid_rec = PortableWireRecord {
            id: 7,
            label: "cfg".into(),
            tags: vec![1, 2],
        };
        for cfg_codec in [WireCodec::Cbor, WireCodec::Postcard] {
            let mut raw = encode_portable(cfg_codec, &valid_rec).unwrap().to_vec();
            assert_eq!(
                decode_serde_config::<PortableWireRecord>(cfg_codec, &raw).unwrap(),
                valid_rec
            );
            raw.extend_from_slice(&[0xFF, 0x00]);
            let err = decode_serde_config::<PortableWireRecord>(cfg_codec, &raw)
                .expect_err("trailing config bytes must fail closed");
            assert_eq!(err.status, AbiStatusCode::InvalidArg as u32);
        }
        assert_eq!(
            decode_serde_config::<PortableWireRecord>(WireCodec::Rkyv, b"")
                .unwrap_err()
                .status,
            AbiStatusCode::CodecUnsupported as u32
        );
        #[cfg(not(miri))]
        {
            let huge = PortableWireRecord {
                id: 9,
                label: "x".repeat(BoundaryLimits::DEFAULT.max_payload_bytes + 64),
                tags: Vec::new(),
            };
            for enc_codec in [
                WireCodec::Rkyv,
                WireCodec::Cbor,
                WireCodec::Json,
                WireCodec::Postcard,
            ] {
                let err = encode_portable(enc_codec, &huge)
                    .expect_err("oversized encode_portable must fail pre-growth");
                assert_eq!(err.status, AbiStatusCode::QuotaExceeded as u32);
            }
        }
        #[cfg(miri)]
        {
            let mut bounded = AbiBytesWriter::with_capacity_and_limit(16, 128);
            assert!(bounded.try_write_bytes(&[0xAB; 192]).is_err());
        }
    }
}
