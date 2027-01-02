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
pub struct InvalidWireCodecId(u8);

impl InvalidWireCodecId {
    /// Return the rejected non-single-bit byte value.
    #[inline]
    #[must_use]
    pub const fn byte(self) -> u8 {
        self.0
    }
}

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
        match NonZeroU8::new(bit) {
            Some(nz) if nz.get().count_ones() == 1 => Ok(Self(nz)),
            _ => Err(InvalidWireCodecId(bit)),
        }
    }

    /// Construct a [`WireCodecId`] from a zero-based bit index (`0..8`).
    #[inline]
    pub const fn from_bit_index(index: u8) -> Option<Self> {
        let bit = if index < 8 { 1u8 << index } else { 0 };
        match NonZeroU8::new(bit) {
            Some(nz) => Some(Self(nz)),
            None => None,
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

    // -----------------------------------------------------------------------
    // 1. Runner & Rig
    // -----------------------------------------------------------------------

    #[derive(Clone, Copy)]
    struct MaskAlgebraCase {
        label: &'static str,
        lhs: u8,
        rhs: u8,
    }

    #[derive(Clone, Copy)]
    struct BoundaryByteCase {
        label: &'static str,
        raw: u8,
        expected_index: Option<u8>,
    }

    fn assert_all_ok(label: &str, failures: Vec<String>) {
        assert!(
            failures.is_empty(),
            "{label} failed ({} case(s)):\n{}",
            failures.len(),
            failures.join("\n")
        );
    }

    // -----------------------------------------------------------------------
    // 2. Positive & Single-Field Perturbation Table
    // -----------------------------------------------------------------------

    const MASK_ALGEBRA_CASES: &[MaskAlgebraCase] = &[
        MaskAlgebraCase {
            label: "empty_and_single_bit",
            lhs: 0x00,
            rhs: 0x01,
        },
        MaskAlgebraCase {
            label: "disjoint_single_bits",
            lhs: 0x02,
            rhs: 0x20,
        },
        MaskAlgebraCase {
            label: "overlapping_multi_bits",
            lhs: 0b0101_0011,
            rhs: 0b1100_0010,
        },
        MaskAlgebraCase {
            label: "all_and_subset",
            lhs: 0xFF,
            rhs: 0b0010_1001,
        },
        MaskAlgebraCase {
            label: "complement_halves",
            lhs: 0x0F,
            rhs: 0xF0,
        },
    ];

    #[test]
    fn wire_codec_mask_algebra_and_single_bit_perturbations_hold() {
        let mut failures = Vec::new();
        for case in MASK_ALGEBRA_CASES {
            let a = WireCodecMask::from_bits(case.lhs);
            let b = WireCodecMask::from_bits(case.rhs);
            let expected_union = WireCodecMask::from(case.lhs | case.rhs);
            let expected_inter = WireCodecMask::from(case.lhs & case.rhs);
            if a.union(b) != expected_union
                || (a | b) != expected_union
                || b.union(a) != expected_union
            {
                failures.push(format!("{}: union mismatch", case.label));
            }
            if a.intersection(b) != expected_inter
                || (a & b) != expected_inter
                || b.intersection(a) != expected_inter
            {
                failures.push(format!("{}: intersection mismatch", case.label));
            }
            if a.union(a) != a || a.intersection(a) != a {
                failures.push(format!("{}: idempotence violated", case.label));
            }
            if a.union(WireCodecMask::EMPTY) != a
                || a.intersection(WireCodecMask::ALL) != a
                || !a.intersection(WireCodecMask::EMPTY).is_empty()
            {
                failures.push(format!("{}: identity/annihilator violated", case.label));
            }
            if u8::from(a) != case.lhs || a.bits() != case.lhs || (a.is_empty() != (case.lhs == 0))
            {
                failures.push(format!("{}: bits roundtrip violated", case.label));
            }
        }
        assert_all_ok("MASK_ALGEBRA_CASES", failures);
    }

    // -----------------------------------------------------------------------
    // 3. Boundary & Fail-Closed Table
    // -----------------------------------------------------------------------

    const BOUNDARY_BYTE_CASES: &[BoundaryByteCase] = &[
        BoundaryByteCase {
            label: "zero_rejected",
            raw: 0x00,
            expected_index: None,
        },
        BoundaryByteCase {
            label: "lsb_accepted",
            raw: 0x01,
            expected_index: Some(0),
        },
        BoundaryByteCase {
            label: "adjacent_two_bits_rejected",
            raw: 0x03,
            expected_index: None,
        },
        BoundaryByteCase {
            label: "msb_accepted",
            raw: 0x80,
            expected_index: Some(7),
        },
        BoundaryByteCase {
            label: "msb_plus_lsb_rejected",
            raw: 0x81,
            expected_index: None,
        },
        BoundaryByteCase {
            label: "all_ones_rejected",
            raw: 0xFF,
            expected_index: None,
        },
    ];

    #[test]
    fn wire_codec_id_boundary_bytes_and_out_of_range_indices_fail_closed() {
        let mut failures = Vec::new();
        for case in BOUNDARY_BYTE_CASES {
            match (WireCodecId::from_bit(case.raw), case.expected_index) {
                (Ok(id), Some(idx)) => {
                    if WireCodecId::from_bit_index(idx) != Some(id)
                        || id.as_u8() != case.raw
                        || id.as_non_zero().get() != case.raw
                        || u8::from(id) != case.raw
                        || WireCodecMask::from(id).as_single() != Some(id)
                        || WireCodecMask::from_id(id).with(id) != id.into_mask()
                        || !id.into_mask().contains(id)
                        || id.to_string() != format!("0x{:02x}", case.raw)
                    {
                        failures.push(format!("{}: positive invariants diverged", case.label));
                    }
                }
                (Err(err), None) => {
                    if err.byte() != case.raw
                        || WireCodecId::try_from(case.raw) != Err(err)
                        || WireCodecMask::from_bits(case.raw).as_single().is_some()
                    {
                        failures.push(format!(
                            "{}: error byte or mask.as_single diverged",
                            case.label
                        ));
                    }
                }
                (actual, expected) => {
                    failures.push(format!(
                        "{}: got {actual:?}, expected index {expected:?}",
                        case.label
                    ));
                }
            }
        }
        for oob_index in [8u8, 9, 31, 64, 127, 255] {
            if WireCodecId::from_bit_index(oob_index).is_some() {
                failures.push(format!("index {oob_index} unexpectedly succeeded"));
            }
        }
        assert_all_ok("BOUNDARY_BYTE_CASES", failures);
    }

    // -----------------------------------------------------------------------
    // 4. Exhaustive 0..=255u8 Domain Verification
    // -----------------------------------------------------------------------

    #[test]
    fn exhaustive_u8_domain_partitions_exact_powers_of_two() {
        let mut accepted = Vec::new();
        let mut failures = Vec::new();
        for raw in 0u8..=255u8 {
            let is_power_of_two = raw.is_power_of_two();
            match WireCodecId::from_bit(raw) {
                Ok(id) if is_power_of_two => {
                    accepted.push(id.as_u8());
                    let mask = WireCodecMask::from_id(id);
                    if mask.as_single() != Some(id) || !mask.contains(id) {
                        failures.push(format!("0x{raw:02x}: single-bit mask mismatch"));
                    }
                }
                Err(err) if !is_power_of_two => {
                    if err.byte() != raw
                        || WireCodecMask::from_bits(raw).as_single().is_some()
                        || !err.to_string().contains(&format!("0x{raw:02x}"))
                    {
                        failures.push(format!("0x{raw:02x}: rejected byte metadata mismatch"));
                    }
                }
                outcome => {
                    failures.push(format!(
                        "0x{raw:02x}: outcome {outcome:?} disagreed with is_power_of_two={is_power_of_two}"
                    ));
                }
            }
        }
        if accepted != [1, 2, 4, 8, 16, 32, 64, 128] {
            failures.push(format!("accepted set mismatch: {accepted:?}"));
        }
        assert_all_ok("exhaustive_0..=255u8", failures);
    }
}
