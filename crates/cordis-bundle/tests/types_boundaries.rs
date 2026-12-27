//! 4-section table-driven tests for `cordis-bundle::types`:
//! `encode_lower_hex`, `SafeRelPath`, `Sha256Digest`, `HostCompatReq`,
//! `TargetTriple`, and `validate_abi_hash`.

use std::str::FromStr as _;

use cordis_bundle::{
    DEFAULT_HOST_COMPAT, HOST_TARGET_TRIPLE, HostCompatReq, SafeRelPath, Sha256Digest,
    TargetTriple, encode_lower_hex, validate_abi_hash,
};

// === 1. Runner & Rig ===

struct SafeRelPathCase {
    name: &'static str,
    input: &'static str,
    expect_rel_ok: bool,
    expect_single_ok: bool,
}

fn assert_safe_rel_path_table(cases: &[SafeRelPathCase]) {
    let mut failures = Vec::new();
    for c in cases {
        let rel = SafeRelPath::parse(c.input);
        let single = SafeRelPath::parse_single_filename(c.input);
        if rel.is_ok() != c.expect_rel_ok {
            failures.push(format!(
                "case [{}]: SafeRelPath::parse({:?}) expected_ok={} got={rel:?}",
                c.name, c.input, c.expect_rel_ok
            ));
        }
        if single.is_ok() != c.expect_single_ok {
            failures.push(format!(
                "case [{}]: parse_single_filename({:?}) expected_ok={} got={single:?}",
                c.name, c.input, c.expect_single_ok
            ));
        }
        if let Ok(ref p) = rel {
            assert_eq!(p.as_str(), c.input);
            assert_eq!(p.to_string(), c.input);
            assert_eq!(p.is_single_filename(), c.expect_single_ok);
            let json = serde_json::to_string(p).expect("serialize SafeRelPath");
            let back: SafeRelPath = serde_json::from_str(&json).expect("deserialize SafeRelPath");
            assert_eq!(&back, p);
        } else {
            let json = serde_json::to_string(c.input).unwrap();
            assert!(serde_json::from_str::<SafeRelPath>(&json).is_err());
        }
    }
    assert!(
        failures.is_empty(),
        "SafeRelPathCase failures:\n{}",
        failures.join("\n")
    );
}

struct HostCompatCase {
    name: &'static str,
    expr: &'static str,
    probe_ver: &'static str,
    expect_parse_ok: bool,
    expect_matches: bool,
}

fn assert_host_compat_table(cases: &[HostCompatCase]) {
    let mut failures = Vec::new();
    for c in cases {
        let parsed = HostCompatReq::parse(c.expr);
        if parsed.is_ok() != c.expect_parse_ok {
            failures.push(format!(
                "case [{}]: HostCompatReq::parse({:?}) expected_ok={} got={parsed:?}",
                c.name, c.expr, c.expect_parse_ok
            ));
            continue;
        }
        if let Ok(req) = parsed {
            let matched = req
                .matches_str(c.probe_ver)
                .expect("probe_ver must be valid semver");
            if matched != c.expect_matches {
                failures.push(format!(
                    "case [{}]: expr={:?} probe={:?} expected_matches={} got={matched}",
                    c.name, c.expr, c.probe_ver, c.expect_matches
                ));
            }
            let json = serde_json::to_string(&req).expect("serialize HostCompatReq");
            let back: HostCompatReq =
                serde_json::from_str(&json).expect("deserialize HostCompatReq");
            assert_eq!(back, req);
        } else {
            let json = serde_json::to_string(c.expr).unwrap();
            assert!(serde_json::from_str::<HostCompatReq>(&json).is_err());
        }
    }
    assert!(
        failures.is_empty(),
        "HostCompatCase failures:\n{}",
        failures.join("\n")
    );
}

struct TargetTripleCase {
    name: &'static str,
    raw: &'static str,
    expect_ok: bool,
    expect_is_wasm: bool,
}

fn assert_target_triple_table(cases: &[TargetTripleCase]) {
    let mut failures = Vec::new();
    for c in cases {
        let parsed = TargetTriple::parse(c.raw);
        if parsed.is_ok() != c.expect_ok {
            failures.push(format!(
                "case [{}]: TargetTriple::parse({:?}) expected_ok={} got={parsed:?}",
                c.name, c.raw, c.expect_ok
            ));
            continue;
        }
        if let Ok(t) = parsed
            && t.is_wasm() != c.expect_is_wasm
        {
            failures.push(format!(
                "case [{}]: is_wasm() expected={} got={}",
                c.name,
                c.expect_is_wasm,
                t.is_wasm()
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "TargetTripleCase failures:\n{}",
        failures.join("\n")
    );
}

// === 2. Positive & Single-Field Perturbation Table ===

const SAFE_REL_PATH_POSITIVE_CASES: &[SafeRelPathCase] = &[
    SafeRelPathCase {
        name: "single_wasm_filename",
        input: "plugin.wasm",
        expect_rel_ok: true,
        expect_single_ok: true,
    },
    SafeRelPathCase {
        name: "nested_artifacts_path",
        input: "artifacts/wasm/mod.wasm",
        expect_rel_ok: true,
        expect_single_ok: false,
    },
    SafeRelPathCase {
        name: "intra_segment_double_dots_allowed",
        input: "locales/en..US.json",
        expect_rel_ok: true,
        expect_single_ok: false,
    },
    SafeRelPathCase {
        name: "single_file_with_double_dots",
        input: "libcordis..v2.so",
        expect_rel_ok: true,
        expect_single_ok: true,
    },
];

const HOST_COMPAT_POSITIVE_CASES: &[HostCompatCase] = &[
    HostCompatCase {
        name: "default_comma_range_accepts_0_6_0",
        expr: DEFAULT_HOST_COMPAT,
        probe_ver: "0.6.0",
        expect_parse_ok: true,
        expect_matches: true,
    },
    HostCompatCase {
        name: "default_comma_range_rejects_1_0_0",
        expr: DEFAULT_HOST_COMPAT,
        probe_ver: "1.0.0",
        expect_parse_ok: true,
        expect_matches: false,
    },
    HostCompatCase {
        name: "comma_with_operator_spaces_accepted",
        expr: ">= 0.6.0, < 0.9.0",
        probe_ver: "0.8.4",
        expect_parse_ok: true,
        expect_matches: true,
    },
    HostCompatCase {
        name: "caret_single_comparator",
        expr: "^0.6.1",
        probe_ver: "0.6.0",
        expect_parse_ok: true,
        expect_matches: false,
    },
    HostCompatCase {
        name: "semver_star_comparator_accepted",
        expr: "*",
        probe_ver: "0.6.0",
        expect_parse_ok: true,
        expect_matches: true,
    },
];

const TARGET_TRIPLE_POSITIVE_CASES: &[TargetTripleCase] = &[
    TargetTripleCase {
        name: "wasm32_wasip2_two_segments",
        raw: "wasm32-wasip2",
        expect_ok: true,
        expect_is_wasm: true,
    },
    TargetTripleCase {
        name: "wasm64_unknown_unknown_three_segments",
        raw: "wasm64-unknown-unknown",
        expect_ok: true,
        expect_is_wasm: true,
    },
    TargetTripleCase {
        name: "linux_gnu_four_segments",
        raw: "x86_64-unknown-linux-gnu",
        expect_ok: true,
        expect_is_wasm: false,
    },
    TargetTripleCase {
        name: "macos_apple_darwin",
        raw: "aarch64-apple-darwin",
        expect_ok: true,
        expect_is_wasm: false,
    },
    TargetTripleCase {
        name: "windows_pc_msvc",
        raw: "x86_64-pc-windows-msvc",
        expect_ok: true,
        expect_is_wasm: false,
    },
];

// === 3. Boundary & Fail-Closed Table ===

const SAFE_REL_PATH_BOUNDARY_CASES: &[SafeRelPathCase] = &[
    SafeRelPathCase {
        name: "empty_path_rejected",
        input: "",
        expect_rel_ok: false,
        expect_single_ok: false,
    },
    SafeRelPathCase {
        name: "leading_slash_absolute_rejected",
        input: "/artifacts/mod.wasm",
        expect_rel_ok: false,
        expect_single_ok: false,
    },
    SafeRelPathCase {
        name: "trailing_slash_rejected",
        input: "artifacts/",
        expect_rel_ok: false,
        expect_single_ok: false,
    },
    SafeRelPathCase {
        name: "double_slash_empty_segment_rejected",
        input: "artifacts//mod.wasm",
        expect_rel_ok: false,
        expect_single_ok: false,
    },
    SafeRelPathCase {
        name: "curdir_dot_segment_rejected",
        input: "./mod.wasm",
        expect_rel_ok: false,
        expect_single_ok: false,
    },
    SafeRelPathCase {
        name: "parent_traversal_rejected",
        input: "artifacts/../mod.wasm",
        expect_rel_ok: false,
        expect_single_ok: false,
    },
    SafeRelPathCase {
        name: "backslash_separator_rejected",
        input: "artifacts\\mod.wasm",
        expect_rel_ok: false,
        expect_single_ok: false,
    },
    SafeRelPathCase {
        name: "windows_drive_colon_rejected",
        input: "C:mod.wasm",
        expect_rel_ok: false,
        expect_single_ok: false,
    },
    SafeRelPathCase {
        name: "ntfs_ads_colon_rejected",
        input: "artifacts/mod.wasm:zone",
        expect_rel_ok: false,
        expect_single_ok: false,
    },
    SafeRelPathCase {
        name: "bidi_control_char_rejected",
        input: "artifacts/\u{202E}mod.wasm",
        expect_rel_ok: false,
        expect_single_ok: false,
    },
    SafeRelPathCase {
        name: "control_newline_rejected",
        input: "artifacts/mod\n.wasm",
        expect_rel_ok: false,
        expect_single_ok: false,
    },
];

const HOST_COMPAT_BOUNDARY_CASES: &[HostCompatCase] = &[
    HostCompatCase {
        name: "empty_req_rejected",
        expr: "",
        probe_ver: "0.6.0",
        expect_parse_ok: false,
        expect_matches: false,
    },
    HostCompatCase {
        name: "whitespace_separated_without_comma_rejected",
        expr: ">=0.6.0 <1.0.0",
        probe_ver: "0.6.0",
        expect_parse_ok: false,
        expect_matches: false,
    },
    HostCompatCase {
        name: "operator_whitespace_without_comma_rejected",
        expr: ">= 0.6.0 < 1.0.0",
        probe_ver: "0.6.0",
        expect_parse_ok: false,
        expect_matches: false,
    },
    HostCompatCase {
        name: "leading_whitespace_rejected",
        expr: " >=0.6.0",
        probe_ver: "0.6.0",
        expect_parse_ok: false,
        expect_matches: false,
    },
    HostCompatCase {
        name: "trailing_whitespace_rejected",
        expr: ">=0.6.0 ",
        probe_ver: "0.6.0",
        expect_parse_ok: false,
        expect_matches: false,
    },
    HostCompatCase {
        name: "disjunction_syntax_rejected_by_semver",
        expr: ">=0.6.0 || >=1.0.0",
        probe_ver: "0.6.0",
        expect_parse_ok: false,
        expect_matches: false,
    },
];

const TARGET_TRIPLE_BOUNDARY_CASES: &[TargetTripleCase] = &[
    TargetTripleCase {
        name: "empty_triple_rejected",
        raw: "",
        expect_ok: false,
        expect_is_wasm: false,
    },
    TargetTripleCase {
        name: "single_word_native_rejected",
        raw: "native",
        expect_ok: false,
        expect_is_wasm: false,
    },
    TargetTripleCase {
        name: "truncated_two_part_native_rejected",
        raw: "x86_64-linux",
        expect_ok: false,
        expect_is_wasm: false,
    },
    TargetTripleCase {
        name: "five_segment_triple_rejected",
        raw: "x86_64-unknown-linux-gnu-extra",
        expect_ok: false,
        expect_is_wasm: false,
    },
    TargetTripleCase {
        name: "five_segment_wasm_rejected",
        raw: "wasm32-a-b-c-d",
        expect_ok: false,
        expect_is_wasm: false,
    },
    TargetTripleCase {
        name: "slash_character_rejected",
        raw: "x86_64-unknown-linux-gnu/evil",
        expect_ok: false,
        expect_is_wasm: false,
    },
    TargetTripleCase {
        name: "leading_space_rejected",
        raw: " wasm32-wasip2",
        expect_ok: false,
        expect_is_wasm: false,
    },
    TargetTripleCase {
        name: "empty_middle_segment_rejected",
        raw: "x86_64--linux-gnu",
        expect_ok: false,
        expect_is_wasm: false,
    },
];

#[test]
fn types_positive_and_boundary_tables_hold() {
    assert_safe_rel_path_table(SAFE_REL_PATH_POSITIVE_CASES);
    assert_safe_rel_path_table(SAFE_REL_PATH_BOUNDARY_CASES);
    assert_host_compat_table(HOST_COMPAT_POSITIVE_CASES);
    assert_host_compat_table(HOST_COMPAT_BOUNDARY_CASES);
    assert_target_triple_table(TARGET_TRIPLE_POSITIVE_CASES);
    assert_target_triple_table(TARGET_TRIPLE_BOUNDARY_CASES);

    let nested = SafeRelPath::try_from("a/b/c.wasm".to_owned()).unwrap();
    let rev_segs: Vec<&str> = nested.segments().rev().collect();
    assert_eq!(rev_segs, vec!["c.wasm", "b", "a"]);
    assert_eq!(HostCompatReq::default().as_str(), DEFAULT_HOST_COMPAT);
    assert!(HostCompatReq::default().matches_str("not-semver").is_err());
    assert_eq!(TargetTriple::host().as_str(), HOST_TARGET_TRIPLE);
}

// === 4. Hex Encoding, `Sha256Digest` Serde & `abi_hash` Invariants ===

#[test]
fn encode_lower_hex_sha256_digest_and_abi_hash_boundaries_hold() {
    let mut buf = [0u8; 8];
    encode_lower_hex(&[0x00, 0x5a, 0xa5, 0xff], &mut buf);
    assert_eq!(&buf, b"005aa5ff");

    let digest = Sha256Digest::from_bytes(b"cordis-t06-payload");
    assert_eq!(digest.as_hex().len(), 64);
    let prefixed = digest.to_prefixed_string();
    assert_eq!(prefixed, digest.to_string());
    assert_eq!(Sha256Digest::from_str(&prefixed).unwrap(), digest);

    let json = serde_json::to_string(&digest).expect("serialize Sha256Digest");
    assert_eq!(json, format!("\"{prefixed}\""));
    let roundtrip: Sha256Digest = serde_json::from_str(&json).expect("deserialize Sha256Digest");
    assert_eq!(roundtrip, digest);

    for bad in [
        "",
        "sha256:",
        "sha512:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        &format!("sha256:{}", "a".repeat(63)),
        &format!("sha256:{}", "a".repeat(65)),
        &format!("sha256:{}", "A".repeat(64)),
        &format!("sha256:{}g", "a".repeat(63)),
    ] {
        assert!(
            Sha256Digest::parse_prefixed(bad).is_err(),
            "expected invalid digest `{bad}` to fail"
        );
    }

    assert!(validate_abi_hash("0123456789abcdef").is_ok());
    for bad_abi in [
        "",
        "0123456789abcde",
        "0123456789abcdef0",
        "0123456789ABCDEF",
        "0123456789abcdeg",
    ] {
        assert!(
            validate_abi_hash(bad_abi).is_err(),
            "bad abi_hash `{bad_abi}` must fail"
        );
    }
}
