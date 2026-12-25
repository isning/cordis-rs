//! Codec-agnostic wire codec identifiers and bitmasks (Level 0).
//!
//! `cordis-core` never interprets individual codec bits or couples to any
//! serialization format (`serde`, JSON, CBOR, rkyv, etc.). Concrete codec
//! assignments live in higher layers (e.g. `cordis-plugin-abi`), which convert
//! to and from these opaque bitmask primitives.

use std::fmt;
use std::num::NonZeroU8;

/// Error returned when constructing a [`WireCodecId`] from an invalid byte.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("wire codec id must have exactly one bit set, got 0x{0:02x}")]
pub struct InvalidWireCodecId(pub u8);

/// A single-bit, codec-agnostic wire codec identifier.
///
/// Invariant: the inner byte always has `count_ones() == 1` (i.e. a single power-of-two bit).
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(transparent)]
pub struct WireCodecId(NonZeroU8);

impl WireCodecId {
    /// Construct a [`WireCodecId`] from a single-bit byte mask.
    ///
    /// Returns `Err(InvalidWireCodecId(bit))` if `bit == 0` or more than one bit is set.
    #[inline]
    pub const fn from_bit(bit: u8) -> Result<Self, InvalidWireCodecId> {
        if bit.count_ones() == 1 {
            // SAFETY: `count_ones() == 1` guarantees `bit != 0`.
            match NonZeroU8::new(bit) {
                Some(nz) => Ok(Self(nz)),
                None => Err(InvalidWireCodecId(bit)),
            }
        } else {
            Err(InvalidWireCodecId(bit))
        }
    }

    /// Construct a [`WireCodecId`] from a zero-based bit index (`0..8`).
    #[inline]
    pub const fn from_bit_index(index: u8) -> Option<Self> {
        if index < 8 {
            match NonZeroU8::new(1u8 << index) {
                Some(nz) => Some(Self(nz)),
                None => None,
            }
        } else {
            None
        }
    }

    /// Return the underlying single-bit `u8` value.
    #[inline]
    pub const fn as_u8(self) -> u8 {
        self.0.get()
    }

    /// Return the underlying `NonZeroU8` value.
    #[inline]
    pub const fn as_non_zero(self) -> NonZeroU8 {
        self.0
    }

    /// Convert this single codec id into a [`WireCodecMask`] containing only this bit.
    #[inline]
    pub const fn into_mask(self) -> WireCodecMask {
        WireCodecMask(self.0.get())
    }
}

impl TryFrom<u8> for WireCodecId {
    type Error = InvalidWireCodecId;

    #[inline]
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::from_bit(value)
    }
}

impl From<WireCodecId> for u8 {
    #[inline]
    fn from(id: WireCodecId) -> Self {
        id.as_u8()
    }
}

impl From<WireCodecId> for WireCodecMask {
    #[inline]
    fn from(id: WireCodecId) -> Self {
        id.into_mask()
    }
}

impl fmt::Debug for WireCodecId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "WireCodecId(0x{:02x})", self.0.get())
    }
}

impl fmt::Display for WireCodecId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "0x{:02x}", self.0.get())
    }
}

/// An opaque bitmask representing a set of supported wire codecs.
#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
#[repr(transparent)]
pub struct WireCodecMask(u8);

impl WireCodecMask {
    /// Empty codec mask (no codecs supported).
    pub const EMPTY: Self = Self(0);

    /// Full codec mask (all 8 opaque codec bits set).
    pub const ALL: Self = Self(0xFF);

    /// Construct a mask from a raw byte.
    #[inline]
    pub const fn from_bits(bits: u8) -> Self {
        Self(bits)
    }

    /// Construct a mask containing a single [`WireCodecId`].
    #[inline]
    pub const fn from_id(id: WireCodecId) -> Self {
        Self(id.as_u8())
    }

    /// Return the raw bitmask byte.
    #[inline]
    pub const fn bits(self) -> u8 {
        self.0
    }

    /// Whether no codec bits are set.
    #[inline]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Whether this mask contains the given single [`WireCodecId`].
    #[inline]
    pub const fn contains(self, id: WireCodecId) -> bool {
        (self.0 & id.as_u8()) != 0
    }

    /// Bitwise union of two masks.
    #[inline]
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Bitwise intersection of two masks.
    #[inline]
    #[must_use]
    pub const fn intersection(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }

    /// Add a single codec id to this mask.
    #[inline]
    #[must_use]
    pub const fn with(self, id: WireCodecId) -> Self {
        Self(self.0 | id.as_u8())
    }

    /// If this mask has exactly one bit set, return it as a [`WireCodecId`].
    #[inline]
    pub const fn as_single(self) -> Option<WireCodecId> {
        match WireCodecId::from_bit(self.0) {
            Ok(id) => Some(id),
            Err(_) => None,
        }
    }
}

impl From<u8> for WireCodecMask {
    #[inline]
    fn from(bits: u8) -> Self {
        Self(bits)
    }
}

impl From<WireCodecMask> for u8 {
    #[inline]
    fn from(mask: WireCodecMask) -> Self {
        mask.bits()
    }
}

impl std::ops::BitOr for WireCodecMask {
    type Output = Self;

    #[inline]
    fn bitor(self, rhs: Self) -> Self::Output {
        self.union(rhs)
    }
}

impl std::ops::BitAnd for WireCodecMask {
    type Output = Self;

    #[inline]
    fn bitand(self, rhs: Self) -> Self::Output {
        self.intersection(rhs)
    }
}

impl fmt::Debug for WireCodecMask {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "WireCodecMask(0x{:02x})", self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_codec_id_enforces_single_bit() {
        assert!(WireCodecId::from_bit(0).is_err());
        assert!(WireCodecId::from_bit(0b11).is_err());
        assert!(WireCodecId::from_bit(0xff).is_err());
        for bit in 0..8 {
            let val = 1u8 << bit;
            let id = WireCodecId::from_bit(val).expect("single bit must succeed");
            assert_eq!(id.as_u8(), val);
            assert_eq!(WireCodecId::from_bit_index(bit), Some(id));
        }
        assert_eq!(WireCodecId::from_bit_index(8), None);
    }

    #[test]
    fn wire_codec_mask_operations() {
        let a = WireCodecId::from_bit(1 << 0).unwrap();
        let b = WireCodecId::from_bit(1 << 2).unwrap();
        let mask = WireCodecMask::from_id(a).with(b);
        assert!(mask.contains(a));
        assert!(mask.contains(b));
        assert_eq!(mask.as_single(), None);
        assert_eq!(mask.intersection(a.into_mask()).as_single(), Some(a));
        assert!(WireCodecMask::EMPTY.is_empty());
    }
}
