//! Four-section `[L0-VERUS:P3]` production `rustc` spec-anchor suite for `cordis_bundle::runtime_store`.

use cordis_bundle::{
    MAX_ARCHIVE_ENTRIES, MAX_ARCHIVE_HEADER_BYTES, RUNTIME_ARCHIVE_MAGIC, RUNTIME_ARCHIVE_VERSION,
    validate_archive_frame_header, validate_elf_strtab_lookup,
};

// ============================================================================
// 1. Runner & Rig (Frame Builder & Batch Table Failure Collector)
// ============================================================================

struct ArchiveFrameSpecAnchorCase {
    name: &'static str,
    build: fn() -> Vec<u8>,
    max_archive_bytes: usize,
    max_header_bytes: usize,
    expected: Option<usize>,
}

struct ElfStrtabLookupSpecAnchorCase {
    name: &'static str,
    strtab: &'static [u8],
    d_val: u64,
    expected: Option<(usize, usize)>,
}

fn frame_bytes(magic: &[u8; 8], version: u8, declared_hlen: u32, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(13 + payload.len());
    out.extend_from_slice(magic);
    out.push(version);
    out.extend_from_slice(&declared_hlen.to_le_bytes());
    out.extend_from_slice(payload);
    out
}

fn assert_archive_frame_table(cases: &[ArchiveFrameSpecAnchorCase]) {
    let mut failures = Vec::new();
    for c in cases {
        let got =
            validate_archive_frame_header(&(c.build)(), c.max_archive_bytes, c.max_header_bytes);
        if got != c.expected {
            failures.push(format!(
                "frame_anchor [{}]: expected {:?}, got {:?}",
                c.name, c.expected, got
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "archive frame spec-anchor failures:\n{}",
        failures.join("\n")
    );
}

fn assert_elf_strtab_table(cases: &[ElfStrtabLookupSpecAnchorCase]) {
    let mut failures = Vec::new();
    for c in cases {
        let got = validate_elf_strtab_lookup(c.strtab, c.d_val);
        if got != c.expected {
            failures.push(format!(
                "strtab_anchor [{}]: expected {:?}, got {:?}",
                c.name, c.expected, got
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "elf strtab spec-anchor failures:\n{}",
        failures.join("\n")
    );
}

// ============================================================================
// 2. Positive & Single-Field Perturbation Spec-Anchor Tables
// ============================================================================

const RUNTIME_ARCHIVE_FRAME_SPEC_ANCHOR_CASES: &[ArchiveFrameSpecAnchorCase] = &[
    ArchiveFrameSpecAnchorCase {
        name: "valid_zero_len_13b",
        build: || frame_bytes(RUNTIME_ARCHIVE_MAGIC, 1, 0, b""),
        max_archive_bytes: 1024,
        max_header_bytes: 1024,
        expected: Some(13),
    },
    ArchiveFrameSpecAnchorCase {
        name: "valid_small_json_and_payload",
        build: || frame_bytes(RUNTIME_ARCHIVE_MAGIC, 1, 4, b"{}ABdata"),
        max_archive_bytes: 1024,
        max_header_bytes: 1024,
        expected: Some(17),
    },
    ArchiveFrameSpecAnchorCase {
        name: "valid_exact_max_header_cap",
        build: || frame_bytes(RUNTIME_ARCHIVE_MAGIC, 1, 32, &[b' '; 32]),
        max_archive_bytes: 45,
        max_header_bytes: 32,
        expected: Some(45),
    },
    ArchiveFrameSpecAnchorCase {
        name: "valid_multibyte_le_len_258",
        build: || frame_bytes(RUNTIME_ARCHIVE_MAGIC, 1, 258, &[b'x'; 260]),
        max_archive_bytes: 1024,
        max_header_bytes: 512,
        expected: Some(271),
    },
    ArchiveFrameSpecAnchorCase {
        name: "reject_empty",
        build: Vec::new,
        max_archive_bytes: 1024,
        max_header_bytes: 1024,
        expected: None,
    },
    ArchiveFrameSpecAnchorCase {
        name: "reject_12b_short_prefix",
        build: || b"CORDISRT\x01\x00\x00\x00".to_vec(),
        max_archive_bytes: 1024,
        max_header_bytes: 1024,
        expected: None,
    },
    ArchiveFrameSpecAnchorCase {
        name: "reject_over_max_archive_bytes",
        build: || frame_bytes(RUNTIME_ARCHIVE_MAGIC, 1, 4, b"12345"),
        max_archive_bytes: 17,
        max_header_bytes: 1024,
        expected: None,
    },
    ArchiveFrameSpecAnchorCase {
        name: "reject_wrong_magic_head",
        build: || frame_bytes(b"XORDISRT", 1, 0, b""),
        max_archive_bytes: 1024,
        max_header_bytes: 1024,
        expected: None,
    },
    ArchiveFrameSpecAnchorCase {
        name: "reject_wrong_magic_tail",
        build: || frame_bytes(b"CORDISRX", 1, 0, b""),
        max_archive_bytes: 1024,
        max_header_bytes: 1024,
        expected: None,
    },
    ArchiveFrameSpecAnchorCase {
        name: "reject_version_zero",
        build: || frame_bytes(RUNTIME_ARCHIVE_MAGIC, 0, 0, b""),
        max_archive_bytes: 1024,
        max_header_bytes: 1024,
        expected: None,
    },
    ArchiveFrameSpecAnchorCase {
        name: "reject_version_two",
        build: || frame_bytes(RUNTIME_ARCHIVE_MAGIC, 2, 0, b""),
        max_archive_bytes: 1024,
        max_header_bytes: 1024,
        expected: None,
    },
    ArchiveFrameSpecAnchorCase {
        name: "reject_header_above_cap",
        build: || frame_bytes(RUNTIME_ARCHIVE_MAGIC, 1, 33, &[b' '; 40]),
        max_archive_bytes: 1024,
        max_header_bytes: 32,
        expected: None,
    },
    ArchiveFrameSpecAnchorCase {
        name: "reject_truncated_header_slice",
        build: || frame_bytes(RUNTIME_ARCHIVE_MAGIC, 1, 10, b"123456789"),
        max_archive_bytes: 1024,
        max_header_bytes: 1024,
        expected: None,
    },
];

// ============================================================================
// 3. Boundary & Fail-Closed ELF String-Table Spec-Anchor Table
// ============================================================================

const ELF_STRTAB_LOOKUP_SPEC_ANCHOR_CASES: &[ElfStrtabLookupSpecAnchorCase] = &[
    ElfStrtabLookupSpecAnchorCase {
        name: "leading_nul_at_zero",
        strtab: b"\0libstd.so\0",
        d_val: 0,
        expected: Some((0, 0)),
    },
    ElfStrtabLookupSpecAnchorCase {
        name: "first_soname_at_one",
        strtab: b"\0libstd.so\0libsdk.so\0",
        d_val: 1,
        expected: Some((1, 10)),
    },
    ElfStrtabLookupSpecAnchorCase {
        name: "second_soname_at_eleven",
        strtab: b"\0libstd.so\0libsdk.so\0",
        d_val: 11,
        expected: Some((11, 20)),
    },
    ElfStrtabLookupSpecAnchorCase {
        name: "suffix_slice_inside_soname",
        strtab: b"\0libstd.so\0",
        d_val: 7,
        expected: Some((7, 10)),
    },
    ElfStrtabLookupSpecAnchorCase {
        name: "trailing_nul_at_end",
        strtab: b"\0abc\0",
        d_val: 4,
        expected: Some((4, 4)),
    },
    ElfStrtabLookupSpecAnchorCase {
        name: "reject_empty_strtab",
        strtab: b"",
        d_val: 0,
        expected: None,
    },
    ElfStrtabLookupSpecAnchorCase {
        name: "reject_offset_eq_len",
        strtab: b"\0abc\0",
        d_val: 5,
        expected: None,
    },
    ElfStrtabLookupSpecAnchorCase {
        name: "reject_offset_gt_len",
        strtab: b"\0abc\0",
        d_val: 99,
        expected: None,
    },
    ElfStrtabLookupSpecAnchorCase {
        name: "reject_u32_wraparound_2pow32_plus_1",
        strtab: b"\0libstd.so\0",
        d_val: (1u64 << 32) | 1,
        expected: None,
    },
    ElfStrtabLookupSpecAnchorCase {
        name: "reject_u64_max",
        strtab: b"\0libstd.so\0",
        d_val: u64::MAX,
        expected: None,
    },
    ElfStrtabLookupSpecAnchorCase {
        name: "reject_unterminated_from_zero",
        strtab: b"libstd.so",
        d_val: 0,
        expected: None,
    },
    ElfStrtabLookupSpecAnchorCase {
        name: "reject_unterminated_tail",
        strtab: b"\0ok.so\0unterminated",
        d_val: 7,
        expected: None,
    },
];

// ============================================================================
// 4. Deterministic `SplitMix64` Differential Model Equivalence Probe
// ============================================================================

#[test]
fn verus_spec_anchors_and_splitmix64_model_equivalence_hold() {
    assert_eq!(RUNTIME_ARCHIVE_MAGIC, b"CORDISRT");
    assert_eq!(RUNTIME_ARCHIVE_VERSION, 1);
    assert_eq!(MAX_ARCHIVE_HEADER_BYTES, 1_048_576);
    assert_eq!(MAX_ARCHIVE_ENTRIES, 1_024);

    assert_archive_frame_table(RUNTIME_ARCHIVE_FRAME_SPEC_ANCHOR_CASES);
    assert_elf_strtab_table(ELF_STRTAB_LOOKUP_SPEC_ANCHOR_CASES);

    let mut seed = 0x9E37_79B9_7F4A_7C15u64;
    let mut next_u64 = || {
        seed = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = seed;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    };

    for _ in 0..512 {
        let len = (next_u64() as usize) % 48;
        let mut buf = vec![0u8; len];
        for b in &mut buf {
            *b = (next_u64() & 0xff) as u8;
        }
        let d_val = if next_u64() & 1 == 0 {
            next_u64() % 64
        } else {
            (1u64 << 32) | (next_u64() % 64)
        };
        let model = usize::try_from(d_val).ok().and_then(|start| {
            if start >= buf.len() {
                None
            } else {
                buf[start..]
                    .iter()
                    .position(|&b| b == 0)
                    .map(|rel| (start, start + rel))
            }
        });
        assert_eq!(validate_elf_strtab_lookup(&buf, d_val), model);
    }
}
