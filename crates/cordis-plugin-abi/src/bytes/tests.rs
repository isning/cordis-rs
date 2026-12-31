//! Four-section unit test suite for `cordis_plugin_abi::bytes` (Miri-verified).

use super::*;
use crate::v1::BoundaryLimits;
use core::hash::{Hash, Hasher};
use core::ptr::NonNull;
use std::collections::hash_map::DefaultHasher;
use std::io::Write as _;
use std::sync::atomic::{AtomicUsize, Ordering};

// =============================================================================
// 1. Runner & Rig
// =============================================================================

struct WriterGrowthSpecAnchorCase {
    name: &'static str,
    len: usize,
    cap: usize,
    max_len: usize,
    max_payload_cap: usize,
    additional: usize,
    expected: Option<usize>,
}

struct WriterLimitCase {
    name: &'static str,
    initial_cap: usize,
    max_len: usize,
    chunks: &'static [usize],
    expect_ok: bool,
    expected_final_len: usize,
    expect_cap_unchanged_on_err: bool,
}

struct AbiStrTruncateCase {
    name: &'static str,
    prefix_ascii_len: usize,
    tail: &'static str,
    expected_len: usize,
}

fn hash_value<T: Hash + ?Sized>(val: &T) -> u64 {
    let mut h = DefaultHasher::new();
    val.hash(&mut h);
    h.finish()
}

// =============================================================================
// 2. Positive & Single-Field Perturbation Table
// =============================================================================

const WRITER_GROWTH_SPEC_ANCHOR_CASES: &[WriterGrowthSpecAnchorCase] = &[
    WriterGrowthSpecAnchorCase {
        name: "zero_additional_within_zero_cap",
        len: 0,
        cap: 0,
        max_len: 1024,
        max_payload_cap: 1024,
        additional: 0,
        expected: Some(0),
    },
    WriterGrowthSpecAnchorCase {
        name: "first_small_write_grows_to_64_floor",
        len: 0,
        cap: 0,
        max_len: 1024,
        max_payload_cap: 1024,
        additional: 12,
        expected: Some(64),
    },
    WriterGrowthSpecAnchorCase {
        name: "first_small_write_clamped_when_max_len_below_64",
        len: 0,
        cap: 0,
        max_len: 32,
        max_payload_cap: 1024,
        additional: 12,
        expected: Some(32),
    },
    WriterGrowthSpecAnchorCase {
        name: "fits_existing_capacity_returns_unchanged_cap",
        len: 20,
        cap: 64,
        max_len: 1024,
        max_payload_cap: 1024,
        additional: 44,
        expected: Some(64),
    },
    WriterGrowthSpecAnchorCase {
        name: "geometric_doubling_within_max_len",
        len: 64,
        cap: 64,
        max_len: 1024,
        max_payload_cap: 1024,
        additional: 1,
        expected: Some(128),
    },
    WriterGrowthSpecAnchorCase {
        name: "large_jump_exceeding_doubling_uses_exact_needed",
        len: 32,
        cap: 64,
        max_len: 1024,
        max_payload_cap: 1024,
        additional: 400,
        expected: Some(432),
    },
    WriterGrowthSpecAnchorCase {
        name: "doubling_clamped_to_exact_max_len",
        len: 80,
        cap: 80,
        max_len: 100,
        max_payload_cap: 1024,
        additional: 20,
        expected: Some(100),
    },
    WriterGrowthSpecAnchorCase {
        name: "doubling_clamped_to_max_payload_cap",
        len: 80,
        cap: 80,
        max_len: 1024,
        max_payload_cap: 120,
        additional: 40,
        expected: Some(120),
    },
    WriterGrowthSpecAnchorCase {
        name: "one_past_max_len_rejected_pre_allocation",
        len: 80,
        cap: 80,
        max_len: 100,
        max_payload_cap: 1024,
        additional: 21,
        expected: None,
    },
    WriterGrowthSpecAnchorCase {
        name: "one_past_max_payload_cap_rejected_pre_allocation",
        len: 80,
        cap: 80,
        max_len: 1024,
        max_payload_cap: 100,
        additional: 21,
        expected: None,
    },
    WriterGrowthSpecAnchorCase {
        name: "usize_max_addition_overflow_rejected",
        len: 16,
        cap: 64,
        max_len: usize::MAX,
        max_payload_cap: usize::MAX,
        additional: usize::MAX - 8,
        expected: None,
    },
    WriterGrowthSpecAnchorCase {
        name: "zero_max_len_admits_zero_and_rejects_one",
        len: 0,
        cap: 0,
        max_len: 0,
        max_payload_cap: 1024,
        additional: 1,
        expected: None,
    },
];

const WRITER_LIMIT_CASES: &[WriterLimitCase] = &[
    WriterLimitCase {
        name: "exact_max_len_across_multiple_chunks_succeeds",
        initial_cap: 32,
        max_len: 128,
        chunks: &[40, 48, 40],
        expect_ok: true,
        expected_final_len: 128,
        expect_cap_unchanged_on_err: false,
    },
    WriterLimitCase {
        name: "initial_cap_larger_than_max_len_is_clamped_to_max_len",
        initial_cap: 512,
        max_len: 96,
        chunks: &[96],
        expect_ok: true,
        expected_final_len: 96,
        expect_cap_unchanged_on_err: false,
    },
    WriterLimitCase {
        name: "max_len_plus_one_fails_before_reallocating_slab",
        initial_cap: 64,
        max_len: 128,
        chunks: &[64, 65],
        expect_ok: false,
        expected_final_len: 64,
        expect_cap_unchanged_on_err: true,
    },
    WriterLimitCase {
        name: "single_oversized_chunk_from_zero_allocates_zero_bytes",
        initial_cap: 0,
        max_len: 256,
        chunks: &[257],
        expect_ok: false,
        expected_final_len: 0,
        expect_cap_unchanged_on_err: true,
    },
];

const MAX_DIAG: usize = BoundaryLimits::DEFAULT.max_error_message_bytes;

const ABI_STR_TRUNCATE_CASES: &[AbiStrTruncateCase] = &[
    AbiStrTruncateCase {
        name: "exact_64kib_ascii_preserved",
        prefix_ascii_len: MAX_DIAG,
        tail: "",
        expected_len: MAX_DIAG,
    },
    AbiStrTruncateCase {
        name: "two_byte_utf8_straddling_64kib_boundary_backed_up",
        prefix_ascii_len: MAX_DIAG - 1,
        tail: "é_extra",
        expected_len: MAX_DIAG - 1,
    },
    AbiStrTruncateCase {
        name: "three_byte_utf8_straddling_64kib_boundary_backed_up",
        prefix_ascii_len: MAX_DIAG - 2,
        tail: "中_extra",
        expected_len: MAX_DIAG - 2,
    },
    AbiStrTruncateCase {
        name: "four_byte_utf8_straddling_64kib_boundary_backed_up",
        prefix_ascii_len: MAX_DIAG - 3,
        tail: "🦀_extra",
        expected_len: MAX_DIAG - 3,
    },
    AbiStrTruncateCase {
        name: "four_byte_utf8_ending_exactly_at_64kib_kept",
        prefix_ascii_len: MAX_DIAG - 4,
        tail: "🦀_extra",
        expected_len: MAX_DIAG,
    },
];

#[test]
fn writer_growth_spec_anchor_and_pre_growth_limit_tables_hold() {
    let mut failures = Vec::new();
    for case in WRITER_GROWTH_SPEC_ANCHOR_CASES {
        let got = plan_bounded_writer_growth(
            case.len,
            case.cap,
            case.max_len,
            case.max_payload_cap,
            case.additional,
        );
        if got != case.expected {
            failures.push(format!(
                "spec_anchor `{}`: got {got:?}, expected {:?}",
                case.name, case.expected
            ));
        }
    }

    for case in WRITER_LIMIT_CASES {
        let mut writer = AbiBytesWriter::with_capacity_and_limit(case.initial_cap, case.max_len);
        assert!(writer.capacity() <= case.max_len);
        let mut saw_err = false;
        for &chunk_len in case.chunks {
            let cap_before = writer.capacity();
            let buf = vec![0x5Au8; chunk_len];
            match writer.write(&buf) {
                Ok(n) => assert_eq!(n, chunk_len),
                Err(err) => {
                    saw_err = true;
                    assert_eq!(err.kind(), std::io::ErrorKind::OutOfMemory);
                    if case.expect_cap_unchanged_on_err && writer.capacity() != cap_before {
                        failures.push(format!(
                            "limit `{}`: capacity grew from {cap_before} to {} on rejected write",
                            case.name,
                            writer.capacity()
                        ));
                    }
                    break;
                }
            }
        }
        if (!saw_err) != case.expect_ok {
            failures.push(format!(
                "limit `{}`: saw_err={saw_err}, expect_ok={}",
                case.name, case.expect_ok
            ));
        }
        if writer.len() != case.expected_final_len {
            failures.push(format!(
                "limit `{}`: final len {}, expected {}",
                case.name,
                writer.len(),
                case.expected_final_len
            ));
        }
        if saw_err && !writer.limit_exceeded() {
            failures.push(format!(
                "limit `{}`: limit_exceeded flag not set",
                case.name
            ));
        }
        if !saw_err {
            let frozen = writer.finish();
            assert_eq!(frozen.len(), case.expected_final_len);
            assert_eq!((frozen.as_ptr() as usize) % ABI_BYTES_ALIGN, 0);
            if case.expected_final_len == 0 {
                assert_eq!(frozen.debug_refcount(), None);
            } else {
                assert_eq!(frozen.debug_refcount(), Some(1));
                let cloned = frozen.clone();
                assert_eq!(frozen.debug_refcount(), Some(2));
                drop(cloned);
                assert_eq!(frozen.debug_refcount(), Some(1));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

// =============================================================================
// 3. Boundary & Fail-Closed Table
// =============================================================================

#[test]
fn writer_usize_overflow_rkyv_limit_and_foreign_vtable_balance_hold() {
    let mut writer = AbiBytesWriter::with_capacity_and_limit(16, 128);
    writer.try_write_bytes(b"hello").unwrap();
    let cap_before = writer.capacity();
    assert_eq!(
        writer.try_reserve(usize::MAX - 2),
        Err(AbiBytesLimitExceeded {
            attempted_len: None,
            max_len: 128,
        })
    );
    assert_eq!(writer.capacity(), cap_before);
    assert!(writer.limit_exceeded());

    // `rkyv::ser::Writer` also fails closed pre-growth when payload exceeds `max_len`.
    let big_vec: Vec<u64> = (0..64).collect();
    let limited_rkyv = rkyv::api::high::to_bytes_in::<_, rkyv::rancor::Error>(
        &big_vec,
        AbiBytesWriter::with_capacity_and_limit(16, 64),
    );
    assert!(limited_rkyv.is_err());

    // Foreign counting vtable: empty normalized to 0 calls; non-empty exact 1:1 clone/drop.
    static CLONES: AtomicUsize = AtomicUsize::new(0);
    static DROPS: AtomicUsize = AtomicUsize::new(0);

    extern "C" fn count_clone(_ptr: NonNull<u8>) {
        CLONES.fetch_add(1, Ordering::SeqCst);
    }
    extern "C" fn count_drop(_ptr: NonNull<u8>) {
        DROPS.fetch_add(1, Ordering::SeqCst);
    }
    static FOREIGN_VTABLE: AbiBytesVtable = AbiBytesVtable {
        clone_fn: count_clone,
        drop_fn: count_drop,
    };
    let vtable_ptr = NonNull::from_ref(&FOREIGN_VTABLE);

    #[repr(C, align(16))]
    struct Aligned32([u8; 32]);
    let backing = Aligned32([0x61; 32]);
    let raw_ptr = NonNull::new(backing.0.as_ptr().cast_mut()).unwrap();

    CLONES.store(0, Ordering::SeqCst);
    DROPS.store(0, Ordering::SeqCst);

    let empty_foreign = unsafe { AbiBytes::from_raw_parts(raw_ptr, 0, vtable_ptr) };
    assert!(empty_foreign.is_host_owned());
    let empty_clone = empty_foreign.clone();
    drop(empty_clone);
    drop(empty_foreign);
    assert_eq!(CLONES.load(Ordering::SeqCst), 0);
    assert_eq!(DROPS.load(Ordering::SeqCst), 0);

    let non_empty = unsafe { AbiBytes::from_raw_parts(raw_ptr, 32, vtable_ptr) };
    assert!(!non_empty.is_host_owned());
    let c1 = non_empty.clone();
    let c2 = c1.clone();
    assert_eq!(CLONES.load(Ordering::SeqCst), 2);
    let host_copy = c2.ensure_host_owned();
    assert!(host_copy.is_host_owned());
    assert_eq!(CLONES.load(Ordering::SeqCst), 2);
    drop(c2);
    drop(c1);
    drop(non_empty);
    assert_eq!(DROPS.load(Ordering::SeqCst), 3);
    assert_eq!(host_copy.as_slice(), &[0x61; 32]);

    // `AbiStr` 64 KiB boundary table + foreign `ensure_host_owned_truncated`.
    let mut failures = Vec::new();
    for case in ABI_STR_TRUNCATE_CASES {
        let s = format!("{}{}", "x".repeat(case.prefix_ascii_len), case.tail);
        let truncated = AbiStr::from_str_truncated(&s);
        if truncated.len() != case.expected_len {
            failures.push(format!(
                "abistr `{}`: len {}, expected {}",
                case.name,
                truncated.len(),
                case.expected_len
            ));
        }
        let oversized_abistr = AbiStr::from_string(s);
        let host_trunc = oversized_abistr.ensure_host_owned_truncated();
        if !host_trunc.as_bytes_buf().is_host_owned() || host_trunc.len() != case.expected_len {
            failures.push(format!(
                "abistr `{}`: ensure_host_owned_truncated mismatch",
                case.name
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

// =============================================================================
// 4. Differential Algebraic Probes (`Ord` / `Eq` / `Hash` vs `&[u8]`)
// =============================================================================

#[test]
fn abi_bytes_ord_eq_and_hash_match_raw_byte_slices_across_prng_corpus() {
    let mut state = 0x9E37_79B9_7F4A_7C15u64;
    let mut next_u64 = || {
        state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    };

    let mut samples: Vec<(Vec<u8>, AbiBytes)> = Vec::with_capacity(24);
    samples.push((Vec::new(), AbiBytes::EMPTY));
    for _ in 0..23 {
        let len = (next_u64() % 48) as usize;
        let mut raw = Vec::with_capacity(len);
        for _ in 0..len {
            raw.push((next_u64() & 0x07) as u8);
        }
        let abi = AbiBytes::from_slice(&raw);
        assert_eq!((abi.as_ptr() as usize) % ABI_BYTES_ALIGN, 0);
        samples.push((raw, abi));
    }

    for (raw_a, abi_a) in &samples {
        assert_eq!(hash_value(raw_a.as_slice()), hash_value(abi_a.as_slice()));
        for (raw_b, abi_b) in &samples {
            assert_eq!(raw_a.cmp(raw_b), abi_a.cmp(abi_b));
            assert_eq!(raw_a == raw_b, abi_a == abi_b);
            if abi_a == abi_b {
                assert_eq!(hash_value(abi_a), hash_value(abi_b));
            }
        }
    }
}

#[test]
fn abi_bytes_writer_infallible_helpers_and_standard_trait_surfaces_hold() {
    let mut writer = AbiBytesWriter::with_capacity_and_limit(0, 128);
    assert!(writer.is_empty());
    assert_eq!(writer.as_slice(), b"");
    writer.reserve(16);
    writer.write_bytes(b"cordis-abi");
    assert!(!writer.is_empty());
    assert_eq!(writer.len(), 10);
    assert_eq!(writer.as_slice(), b"cordis-abi");
    let frozen = writer.finish();

    let empty_default = AbiBytes::default();
    assert!(empty_default.is_empty());
    let empty_deref: &[u8] = &empty_default;
    assert!(empty_deref.is_empty());
    assert_eq!(empty_default.as_ref(), b"");

    let from_slice = AbiBytes::from(b"cordis-abi".as_slice());
    let from_vec = AbiBytes::from(b"cordis-abi".to_vec());
    let from_str = AbiBytes::from("cordis-abi");
    let from_string = AbiBytes::from(String::from("cordis-abi"));
    assert_eq!(frozen, from_slice);
    assert_eq!(from_slice, from_vec);
    assert_eq!(from_vec, from_str);
    assert_eq!(from_str, from_string);
    assert_eq!(
        from_slice.partial_cmp(&empty_default),
        Some(core::cmp::Ordering::Greater)
    );
    assert!(!format!("{from_slice:?}").is_empty());

    let s_alpha = AbiStr::from("alpha");
    let s_beta = AbiStr::from("beta");
    let s_deref: &str = &s_alpha;
    assert_eq!(s_deref, "alpha");
    assert_eq!(s_alpha.as_ref(), "alpha");
    assert_eq!(
        s_alpha.partial_cmp(&s_beta),
        Some(core::cmp::Ordering::Less)
    );
    assert_eq!(s_alpha.cmp(&s_beta), core::cmp::Ordering::Less);
    assert_eq!(format!("{s_alpha}"), "alpha");
    assert_eq!(from_slice.to_vec(), b"cordis-abi".to_vec());

    let mut default_writer = AbiBytesWriter::new();
    assert!(default_writer.max_len() > 0);
    std::io::Write::write_all(&mut default_writer, b"utf8-payload").unwrap();
    std::io::Write::flush(&mut default_writer).unwrap();
    let payload_bytes = default_writer.finish();

    let empty_utf8 = AbiStr::empty();
    assert_eq!(empty_utf8.as_str(), "");
    let parsed_utf8 = AbiStr::from_utf8(payload_bytes.clone()).expect("valid utf8");
    let cloned_utf8 = parsed_utf8.clone();
    assert_eq!(cloned_utf8.as_str(), "utf8-payload");
    assert_eq!(cloned_utf8.as_bytes_buf().as_slice(), b"utf8-payload");
    assert_eq!(format!("{cloned_utf8}"), "utf8-payload");
    assert!(!format!("{cloned_utf8:?}").is_empty());
    assert_eq!(cloned_utf8.into_bytes(), payload_bytes);
    let owned_utf8 = AbiStr::from(String::from("owned-utf8"));
    assert_eq!(owned_utf8.as_str(), "owned-utf8");
    assert!(AbiStr::from_utf8(AbiBytes::from_slice(&[0xFF, 0xFE])).is_err());

    let rkyv_vec = rkyv::to_bytes::<rkyv::rancor::Error>(&42u32).unwrap();
    let rkyv_abi = AbiBytes::from_slice(rkyv_vec.as_slice());
    let view = ArchivedView::<u32>::access(rkyv_abi.clone()).expect("ArchivedView::access");
    assert_eq!(view.backing().as_slice(), rkyv_abi.as_slice());
    assert!(!format!("{view:?}").is_empty());
    assert_eq!(view.into_bytes(), rkyv_abi);
}
