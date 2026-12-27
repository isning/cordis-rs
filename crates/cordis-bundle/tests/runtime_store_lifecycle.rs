//! Four-section table-driven & concurrency/process-crash lifecycle suite for `cordis_bundle::runtime_store`.

#[path = "support/elf_and_archive.rs"]
mod support;

use std::collections::HashSet;
use std::fs;
use std::io::{BufRead as _, BufReader, Write as _};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Duration;

use cordis_bundle::{
    AbiHashInputs, ElfSoname, MAX_ARCHIVE_ENTRIES, MAX_ARCHIVE_HEADER_BYTES, RUNTIME_ARCHIVE_MAGIC,
    RuntimeArchive, RuntimeDeps, RuntimeStore, SafeRelPath, SdkMetaManifest, Sha256Digest,
    TargetTriple, inspect_elf_soname, open_advisory_lock_file_nofollow, read_elf_soname,
    verify_elf_soname,
};
use support::{
    TEST_ABI_HASH, assert_store_and_advisory_lock_boundaries, baseline_abi_inputs,
    baseline_sdk_meta, build_invalid_1025_entry_archive, build_valid_1024_entry_archive,
    craft_elf32_shdr, craft_elf64_phdr, craft_elf64_shdr, elf64_bad_phentsize, elf64_bad_shentsize,
    elf64_pt_strsz_overflows_load, elf64_pt_strtab_outside_load, elf64_pt_unaligned_filesz,
    elf64_sht_dynamic_bad_entsize, elf64_sht_link_not_strtab, elf64_sht_sh_link_zero,
    elf64_sht_strtab_oob, frame_bytes, raw_archive_with_json,
};

// ============================================================================
// 1. Runner & Rig (Table Schemas & Batch Failure Collectors)
// ============================================================================

struct AbiHashPerturbationCase {
    name: &'static str,
    mutate: fn(&mut AbiHashInputs),
}

struct SdkMetaValidationCase {
    name: &'static str,
    mutate: fn(&mut SdkMetaManifest),
    host: &'static str,
    expect_ok: bool,
}

struct RuntimeArchiveCorpusCase {
    name: &'static str,
    build: fn() -> Vec<u8>,
    expect_ok: bool,
}

struct BinaryObjectCorpusCase {
    name: &'static str,
    build: fn() -> Vec<u8>,
    expected: ElfSoname,
    verify_against: &'static str,
    expect_verify_ok: bool,
}

// ============================================================================
// 2. Positive & Single-Field Perturbation Table
// ============================================================================

const ABI_HASH_PERTURBATION_CASES: &[AbiHashPerturbationCase] = &[
    AbiHashPerturbationCase {
        name: "rustc_version",
        mutate: |i| i.rustc_version = "rustc 1.98.2".to_owned(),
    },
    AbiHashPerturbationCase {
        name: "std_svh",
        mutate: |i| i.std_svh = "1111222233334444".to_owned(),
    },
    AbiHashPerturbationCase {
        name: "target_triple",
        mutate: |i| i.target_triple = TargetTriple::parse("aarch64-unknown-linux-gnu").unwrap(),
    },
    AbiHashPerturbationCase {
        name: "panic_mode",
        mutate: |i| i.panic_mode = "abort".to_owned(),
    },
    AbiHashPerturbationCase {
        name: "sdk_lockfile_sha256",
        mutate: |i| i.sdk_lockfile_sha256 = "e".repeat(64),
    },
];

const SDK_META_VALIDATION_CASES: &[SdkMetaValidationCase] = &[
    SdkMetaValidationCase {
        name: "baseline_valid_all_nine_fields",
        mutate: |_| {},
        host: "x86_64-unknown-linux-gnu",
        expect_ok: true,
    },
    SdkMetaValidationCase {
        name: "valid_optional_none_and_proc_macro",
        mutate: |m| {
            m.sdk_soname = None;
            m.sdk_import_lib = None;
            m.crates[0].kind = "proc-macro".to_owned();
        },
        host: "x86_64-unknown-linux-gnu",
        expect_ok: true,
    },
    SdkMetaValidationCase {
        name: "reject_mismatched_host",
        mutate: |_| {},
        host: "aarch64-apple-darwin",
        expect_ok: false,
    },
    SdkMetaValidationCase {
        name: "reject_bad_abi_hash",
        mutate: |m| m.abi_hash = "UPPERCASE_BAD_16".to_owned(),
        host: "x86_64-unknown-linux-gnu",
        expect_ok: false,
    },
    SdkMetaValidationCase {
        name: "reject_empty_rustc_version",
        mutate: |m| m.rustc_version = "  ".to_owned(),
        host: "x86_64-unknown-linux-gnu",
        expect_ok: false,
    },
    SdkMetaValidationCase {
        name: "reject_nul_std_soname",
        mutate: |m| m.std_soname = "libstd\0.so".to_owned(),
        host: "x86_64-unknown-linux-gnu",
        expect_ok: false,
    },
    SdkMetaValidationCase {
        name: "reject_empty_sdk_soname",
        mutate: |m| m.sdk_soname = Some(" ".to_owned()),
        host: "x86_64-unknown-linux-gnu",
        expect_ok: false,
    },
    SdkMetaValidationCase {
        name: "reject_unknown_crate_kind",
        mutate: |m| m.crates[0].kind = "staticlib".to_owned(),
        host: "x86_64-unknown-linux-gnu",
        expect_ok: false,
    },
    SdkMetaValidationCase {
        name: "reject_empty_std_soname",
        mutate: |m| m.std_soname = "  ".to_owned(),
        host: "x86_64-unknown-linux-gnu",
        expect_ok: false,
    },
    SdkMetaValidationCase {
        name: "reject_empty_crate_name",
        mutate: |m| m.crates[0].crate_name = " ".to_owned(),
        host: "x86_64-unknown-linux-gnu",
        expect_ok: false,
    },
    SdkMetaValidationCase {
        name: "reject_empty_crate_version",
        mutate: |m| m.crates[0].version = " ".to_owned(),
        host: "x86_64-unknown-linux-gnu",
        expect_ok: false,
    },
];

#[test]
fn single_field_perturbation_tables_hold() {
    let base_inputs = baseline_abi_inputs();
    let mut seen_hashes = HashSet::from([base_inputs.compute_abi_hash()]);
    let mut failures = Vec::new();
    for c in ABI_HASH_PERTURBATION_CASES {
        let mut mutated = base_inputs.clone();
        (c.mutate)(&mut mutated);
        let h = mutated.compute_abi_hash();
        if h.len() != 16 || !seen_hashes.insert(h.clone()) {
            failures.push(format!("abi_hash [{}]: collided or invalid `{h}`", c.name));
        }
    }
    let base_meta = baseline_sdk_meta();
    assert_eq!(
        base_meta.dev_archive_rel_dir(),
        Path::new("sdk-meta/x86_64-unknown-linux-gnu__aarch64-unknown-linux-gnu")
    );
    let meta_json = serde_json::to_string(&base_meta).unwrap();
    assert_eq!(
        serde_json::from_str::<SdkMetaManifest>(&meta_json).unwrap(),
        base_meta
    );
    let mut unknown_json: serde_json::Value = serde_json::from_str(&meta_json).unwrap();
    unknown_json["extra"] = serde_json::json!(1);
    assert!(serde_json::from_value::<SdkMetaManifest>(unknown_json).is_err());
    for c in SDK_META_VALIDATION_CASES {
        let mut m = base_meta.clone();
        (c.mutate)(&mut m);
        let ok = m
            .validate_for_host(&TargetTriple::parse(c.host).unwrap())
            .is_ok();
        if ok != c.expect_ok {
            failures.push(format!(
                "sdk_meta [{}]: expected {}, got {}",
                c.name, c.expect_ok, ok
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "perturbation failures:\n{}",
        failures.join("\n")
    );

    let base_deps = RuntimeDeps {
        abi_hash: TEST_ABI_HASH.to_owned(),
        bundle_sha256: Sha256Digest::from_bytes(b"deps"),
        soname: "libstd.so".to_owned(),
        filename: SafeRelPath::parse("libstd.so").unwrap(),
        sdk_soname: None,
        sdk_filename: None,
        url: None,
    };
    for bad_deps in [
        RuntimeDeps {
            filename: SafeRelPath::parse("sub/libstd.so").unwrap(),
            ..base_deps.clone()
        },
        RuntimeDeps {
            soname: "  ".to_owned(),
            ..base_deps.clone()
        },
        RuntimeDeps {
            sdk_filename: Some(SafeRelPath::parse("sub/libsdk.so").unwrap()),
            ..base_deps.clone()
        },
        RuntimeDeps {
            sdk_filename: Some(SafeRelPath::parse("libsdk.so").unwrap()),
            sdk_soname: Some(" ".to_owned()),
            ..base_deps.clone()
        },
        RuntimeDeps {
            sdk_soname: Some("libsdk.so".to_owned()),
            sdk_filename: None,
            ..base_deps.clone()
        },
    ] {
        assert!(bad_deps.validate().is_err());
    }
}

// ============================================================================
// 3. Boundary & Fail-Closed Table (RuntimeArchive & 5-State ElfSoname Corpora)
// ============================================================================

const RUNTIME_ARCHIVE_CORPUS_CASES: &[RuntimeArchiveCorpusCase] = &[
    RuntimeArchiveCorpusCase {
        name: "valid_1024_entries_at_exact_cap",
        build: build_valid_1024_entry_archive,
        expect_ok: true,
    },
    RuntimeArchiveCorpusCase {
        name: "reject_bad_magic",
        build: || frame_bytes(b"CORDISXX", 1, 2, b"{}"),
        expect_ok: false,
    },
    RuntimeArchiveCorpusCase {
        name: "reject_bad_version",
        build: || frame_bytes(RUNTIME_ARCHIVE_MAGIC, 9, 2, b"{}"),
        expect_ok: false,
    },
    RuntimeArchiveCorpusCase {
        name: "reject_header_over_1_mib",
        build: || {
            frame_bytes(
                RUNTIME_ARCHIVE_MAGIC,
                1,
                (MAX_ARCHIVE_HEADER_BYTES + 1) as u32,
                &vec![b' '; MAX_ARCHIVE_HEADER_BYTES + 1],
            )
        },
        expect_ok: false,
    },
    RuntimeArchiveCorpusCase {
        name: "reject_1025_entries_over_cap",
        build: build_invalid_1025_entry_archive,
        expect_ok: false,
    },
    RuntimeArchiveCorpusCase {
        name: "reject_case_collision_readme",
        build: || {
            raw_archive_with_json(format!(r#"{{"abi_hash":"{TEST_ABI_HASH}","files":[{{"name":"README.md","len":1}},{{"name":"readme.md","len":1}}]}}"#).as_bytes(), b"ab")
        },
        expect_ok: false,
    },
    RuntimeArchiveCorpusCase {
        name: "reject_file_then_dir_prefix",
        build: || {
            raw_archive_with_json(format!(r#"{{"abi_hash":"{TEST_ABI_HASH}","files":[{{"name":"sdk-meta","len":1}},{{"name":"SDK-META/m.json","len":1}}]}}"#).as_bytes(), b"ab")
        },
        expect_ok: false,
    },
    RuntimeArchiveCorpusCase {
        name: "reject_dir_then_file_prefix",
        build: || {
            raw_archive_with_json(format!(r#"{{"abi_hash":"{TEST_ABI_HASH}","files":[{{"name":"sdk-meta/m.json","len":1}},{{"name":"SDK-META","len":1}}]}}"#).as_bytes(), b"ab")
        },
        expect_ok: false,
    },
    RuntimeArchiveCorpusCase {
        name: "reject_u64_max_entry_len",
        build: || {
            raw_archive_with_json(format!(r#"{{"abi_hash":"{TEST_ABI_HASH}","files":[{{"name":"a.so","len":18446744073709551615}}]}}"#).as_bytes(), b"a")
        },
        expect_ok: false,
    },
    RuntimeArchiveCorpusCase {
        name: "reject_truncated_payload",
        build: || {
            raw_archive_with_json(
                format!(r#"{{"abi_hash":"{TEST_ABI_HASH}","files":[{{"name":"a.so","len":5}}]}}"#)
                    .as_bytes(),
                b"abc",
            )
        },
        expect_ok: false,
    },
    RuntimeArchiveCorpusCase {
        name: "reject_trailing_garbage",
        build: || {
            raw_archive_with_json(
                format!(r#"{{"abi_hash":"{TEST_ABI_HASH}","files":[{{"name":"a.so","len":2}}]}}"#)
                    .as_bytes(),
                b"abEXTRA",
            )
        },
        expect_ok: false,
    },
    RuntimeArchiveCorpusCase {
        name: "reject_unknown_header_field",
        build: || {
            raw_archive_with_json(
                format!(r#"{{"abi_hash":"{TEST_ABI_HASH}","files":[],"extra":true}}"#).as_bytes(),
                b"",
            )
        },
        expect_ok: false,
    },
];

const BINARY_OBJECT_CORPUS_CASES: &[BinaryObjectCorpusCase] = &[
    BinaryObjectCorpusCase {
        name: "non_elf_pe_bytes",
        build: || b"MZ\x90\x00non-elf".to_vec(),
        expected: ElfSoname::NotElf,
        verify_against: "any.dll",
        expect_verify_ok: true,
    },
    BinaryObjectCorpusCase {
        name: "elf64_pt_dynamic_found",
        build: || craft_elf64_phdr(Some(b"libptdyn.so"), None, true),
        expected: ElfSoname::Found(String::new()),
        verify_against: "libptdyn.so",
        expect_verify_ok: true,
    },
    BinaryObjectCorpusCase {
        name: "elf64_pt_dynamic_missing",
        build: || craft_elf64_phdr(None, None, true),
        expected: ElfSoname::Missing,
        verify_against: "libany.so",
        expect_verify_ok: true,
    },
    BinaryObjectCorpusCase {
        name: "elf64_pt_dynamic_p_offset_u64_max",
        build: || craft_elf64_phdr(Some(b"libptdyn.so"), Some(u64::MAX), true),
        expected: ElfSoname::Malformed,
        verify_against: "libptdyn.so",
        expect_verify_ok: false,
    },
    BinaryObjectCorpusCase {
        name: "elf64_pt_dynamic_missing_strtab",
        build: || craft_elf64_phdr(Some(b"libptdyn.so"), None, false),
        expected: ElfSoname::Malformed,
        verify_against: "libptdyn.so",
        expect_verify_ok: false,
    },
    BinaryObjectCorpusCase {
        name: "elf64_sht_dynamic_found",
        build: || craft_elf64_shdr(Some(b"libshtdyn.so"), None, true, false),
        expected: ElfSoname::Found(String::new()),
        verify_against: "libshtdyn.so",
        expect_verify_ok: true,
    },
    BinaryObjectCorpusCase {
        name: "elf32_sht_dynamic_found",
        build: || craft_elf32_shdr(b"libelf32.so"),
        expected: ElfSoname::Found(String::new()),
        verify_against: "libelf32.so",
        expect_verify_ok: true,
    },
    BinaryObjectCorpusCase {
        name: "elf64_sht_dynamic_missing",
        build: || craft_elf64_shdr(None, None, true, false),
        expected: ElfSoname::Missing,
        verify_against: "libany.so",
        expect_verify_ok: true,
    },
    BinaryObjectCorpusCase {
        name: "elf64_sht_oob_d_val",
        build: || craft_elf64_shdr(Some(b"lib.so"), Some(4096), true, false),
        expected: ElfSoname::Malformed,
        verify_against: "lib.so",
        expect_verify_ok: false,
    },
    BinaryObjectCorpusCase {
        name: "elf64_sht_u32_wrap_d_val",
        build: || craft_elf64_shdr(Some(b"lib.so"), Some((1u64 << 32) | 1), true, false),
        expected: ElfSoname::Malformed,
        verify_against: "lib.so",
        expect_verify_ok: false,
    },
    BinaryObjectCorpusCase {
        name: "elf64_sht_unterminated_strtab",
        build: || craft_elf64_shdr(Some(b"lib.so"), None, false, false),
        expected: ElfSoname::Malformed,
        verify_against: "lib.so",
        expect_verify_ok: false,
    },
    BinaryObjectCorpusCase {
        name: "elf64_sht_bad_sh_link",
        build: || craft_elf64_shdr(Some(b"lib.so"), None, true, true),
        expected: ElfSoname::Malformed,
        verify_against: "lib.so",
        expect_verify_ok: false,
    },
    BinaryObjectCorpusCase {
        name: "elf64_sht_invalid_utf8",
        build: || craft_elf64_shdr(Some(b"libbad-\xff.so"), None, true, false),
        expected: ElfSoname::InvalidUtf8,
        verify_against: "libbad.so",
        expect_verify_ok: false,
    },
    BinaryObjectCorpusCase {
        name: "truncated_elf_magic",
        build: || b"\x7fELF\x02".to_vec(),
        expected: ElfSoname::Malformed,
        verify_against: "lib.so",
        expect_verify_ok: false,
    },
    BinaryObjectCorpusCase {
        name: "unknown_elf_class",
        build: || b"\x7fELF\x63\x01\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00".to_vec(),
        expected: ElfSoname::Malformed,
        verify_against: "lib.so",
        expect_verify_ok: false,
    },
    BinaryObjectCorpusCase {
        name: "short_two_byte_non_elf",
        build: || b"MZ".to_vec(),
        expected: ElfSoname::NotElf,
        verify_against: "any.dll",
        expect_verify_ok: true,
    },
    BinaryObjectCorpusCase {
        name: "elf64_truncated_header_20b",
        build: || b"\x7fELF\x02\x01\x01\x00\x00\x00\x00\x00\x00\x00\x00\x001234".to_vec(),
        expected: ElfSoname::Malformed,
        verify_against: "lib.so",
        expect_verify_ok: false,
    },
    BinaryObjectCorpusCase {
        name: "elf64_sht_empty_soname_string",
        build: || craft_elf64_shdr(Some(b""), None, true, false),
        expected: ElfSoname::Malformed,
        verify_against: "lib.so",
        expect_verify_ok: false,
    },
    BinaryObjectCorpusCase {
        name: "elf64_bad_phentsize",
        build: elf64_bad_phentsize,
        expected: ElfSoname::Malformed,
        verify_against: "lib.so",
        expect_verify_ok: false,
    },
    BinaryObjectCorpusCase {
        name: "elf64_pt_dynamic_past_eof",
        build: || craft_elf64_phdr(Some(b"lib.so"), Some(4096), true),
        expected: ElfSoname::Malformed,
        verify_against: "lib.so",
        expect_verify_ok: false,
    },
    BinaryObjectCorpusCase {
        name: "elf64_pt_dynamic_unaligned_filesz",
        build: elf64_pt_unaligned_filesz,
        expected: ElfSoname::Malformed,
        verify_against: "lib.so",
        expect_verify_ok: false,
    },
    BinaryObjectCorpusCase {
        name: "elf64_pt_dynamic_strtab_outside_pt_load",
        build: elf64_pt_strtab_outside_load,
        expected: ElfSoname::Malformed,
        verify_against: "lib.so",
        expect_verify_ok: false,
    },
    BinaryObjectCorpusCase {
        name: "elf64_pt_dynamic_strsz_overflows_pt_load",
        build: elf64_pt_strsz_overflows_load,
        expected: ElfSoname::Malformed,
        verify_against: "lib.so",
        expect_verify_ok: false,
    },
    BinaryObjectCorpusCase {
        name: "elf64_bad_shentsize",
        build: elf64_bad_shentsize,
        expected: ElfSoname::Malformed,
        verify_against: "lib.so",
        expect_verify_ok: false,
    },
    BinaryObjectCorpusCase {
        name: "elf64_sht_sh_link_zero",
        build: elf64_sht_sh_link_zero,
        expected: ElfSoname::Malformed,
        verify_against: "lib.so",
        expect_verify_ok: false,
    },
    BinaryObjectCorpusCase {
        name: "elf64_sht_link_not_strtab",
        build: elf64_sht_link_not_strtab,
        expected: ElfSoname::Malformed,
        verify_against: "lib.so",
        expect_verify_ok: false,
    },
    BinaryObjectCorpusCase {
        name: "elf64_sht_strtab_oob_offset",
        build: elf64_sht_strtab_oob,
        expected: ElfSoname::Malformed,
        verify_against: "lib.so",
        expect_verify_ok: false,
    },
    BinaryObjectCorpusCase {
        name: "elf64_sht_dynamic_bad_entsize",
        build: elf64_sht_dynamic_bad_entsize,
        expected: ElfSoname::Malformed,
        verify_against: "lib.so",
        expect_verify_ok: false,
    },
];

#[test]
fn runtime_archive_and_elf_soname_fail_closed_corpora_hold() {
    let mut failures = Vec::new();
    for c in RUNTIME_ARCHIVE_CORPUS_CASES {
        let res = RuntimeArchive::decode(&(c.build)());
        if res.is_ok() != c.expect_ok {
            failures.push(format!(
                "archive_corpus [{}]: expected {}, got {:?}",
                c.name, c.expect_ok, res
            ));
        }
    }
    let mut builder = RuntimeArchive::new(TEST_ABI_HASH).unwrap();
    builder
        .add_file(SafeRelPath::parse("Readme.md").unwrap(), b"1".to_vec())
        .unwrap();
    assert!(
        builder
            .add_file(SafeRelPath::parse("readme.md").unwrap(), b"2".to_vec())
            .is_err()
    );
    let mut full_arch = RuntimeArchive::new(TEST_ABI_HASH).unwrap();
    let long_seg = "a".repeat(250);
    for idx in 0..MAX_ARCHIVE_ENTRIES {
        full_arch
            .add_file(
                SafeRelPath::parse(&format!(
                    "{long_seg}/{long_seg}/{long_seg}/{long_seg}/f_{idx:04}.bin"
                ))
                .unwrap(),
                Vec::new(),
            )
            .unwrap();
    }
    assert!(
        full_arch
            .add_file(SafeRelPath::parse("extra.bin").unwrap(), Vec::new())
            .is_err()
    );
    assert!(full_arch.encode().is_err());

    let mut huge_wire_arch = RuntimeArchive::new(TEST_ABI_HASH).unwrap();
    huge_wire_arch
        .add_file(
            SafeRelPath::parse("huge.bin").unwrap(),
            vec![0u8; (cordis_bundle::DEFAULT_MAX_FETCH_BYTES as usize) + 1],
        )
        .unwrap();
    assert!(huge_wire_arch.encode().is_err());

    for c in BINARY_OBJECT_CORPUS_CASES {
        let raw = (c.build)();
        let got = inspect_elf_soname(&raw);
        let ok_state = match (&got, &c.expected) {
            (ElfSoname::Found(actual), ElfSoname::Found(_)) => actual == c.verify_against,
            (a, b) => a == b,
        };
        if !ok_state {
            failures.push(format!(
                "elf_corpus [{}]: expected {:?}, got {:?}",
                c.name, c.expected, got
            ));
        }
        let vres = verify_elf_soname(&raw, c.verify_against, Path::new("probe.so"));
        if vres.is_ok() != c.expect_verify_ok {
            failures.push(format!(
                "elf_verify [{}]: expected {}, got {:?}",
                c.name, c.expect_verify_ok, vres
            ));
        }
        assert_eq!(
            read_elf_soname(&raw).is_some(),
            matches!(got, ElfSoname::Found(_))
        );
    }
    assert!(
        failures.is_empty(),
        "corpus failures:\n{}",
        failures.join("\n")
    );
}

// ============================================================================
// 4. Concurrency & Real Child-Process `SIGKILL` Lock / Orphan Recovery Probes
// ============================================================================

#[test]
fn child_hold_runtime_lock_helper() {
    let Ok(store_root) = std::env::var("CORDIS_TEST_CHILD_LOCK_STORE") else {
        return;
    };
    let abi_hash = std::env::var("CORDIS_TEST_CHILD_LOCK_ABI").unwrap();
    let sha_hex = std::env::var("CORDIS_TEST_CHILD_LOCK_SHA").unwrap();
    let root = Path::new(&store_root);
    let locks_dir = root.join(".locks");
    cordis_bundle::ensure_private_dir(&locks_dir).unwrap();
    let lock_file =
        open_advisory_lock_file_nofollow(&locks_dir.join(format!("{abi_hash}-{sha_hex}.lock")))
            .unwrap();
    lock_file.lock().unwrap();

    let abi_dir = root.join("runtimes").join(&abi_hash);
    cordis_bundle::ensure_private_dir(&abi_dir).unwrap();
    let torn_tmp = abi_dir.join(format!(".tmp-{sha_hex}-childtorn"));
    let torn_stale = abi_dir.join(format!(".stale-{sha_hex}-childtorn"));
    fs::create_dir_all(&torn_tmp).unwrap();
    fs::write(torn_tmp.join("partial.so"), vec![0xAA; 256]).unwrap();
    fs::create_dir_all(torn_stale.join("retired")).unwrap();
    fs::write(torn_stale.join("retired/old.so"), vec![0xBB; 128]).unwrap();

    let mut out = std::io::stdout().lock();
    writeln!(out, "LOCKED_AND_TORN").unwrap();
    out.flush().unwrap();
    drop(out);
    thread::sleep(Duration::from_secs(60));
    drop(lock_file);
}

#[test]
fn four_installers_and_concurrent_gc_race_and_sigkill_orphan_recovery() {
    let temp = tempfile::tempdir().unwrap();
    let store = Arc::new(
        RuntimeStore::new(temp.path().join("store")).with_max_fetch_bytes(8 * 1024 * 1024),
    );
    assert!(format!("{store:?}").contains("RuntimeStore"));

    let mut arch_a = RuntimeArchive::new(TEST_ABI_HASH).unwrap();
    arch_a
        .add_file(
            SafeRelPath::parse_single_filename("libstd-a.so").unwrap(),
            craft_elf64_phdr(Some(b"libstd-a.so"), None, true),
        )
        .unwrap();
    let (bytes_a, sha_a) = arch_a.encode().unwrap();
    let mut arch_b = RuntimeArchive::new(TEST_ABI_HASH).unwrap();
    arch_b
        .add_file(
            SafeRelPath::parse_single_filename("libstd-b.so").unwrap(),
            craft_elf64_phdr(Some(b"libstd-b.so"), None, true),
        )
        .unwrap();
    let (bytes_b, sha_b) = arch_b.encode().unwrap();

    let deps_a = RuntimeDeps {
        abi_hash: TEST_ABI_HASH.to_owned(),
        bundle_sha256: sha_a.clone(),
        soname: "libstd-a.so".to_owned(),
        filename: SafeRelPath::parse_single_filename("libstd-a.so").unwrap(),
        sdk_soname: None,
        sdk_filename: None,
        url: None,
    };
    let deps_b = RuntimeDeps {
        abi_hash: TEST_ABI_HASH.to_owned(),
        bundle_sha256: sha_b.clone(),
        soname: "libstd-b.so".to_owned(),
        filename: SafeRelPath::parse_single_filename("libstd-b.so").unwrap(),
        sdk_soname: None,
        sdk_filename: None,
        url: None,
    };

    let pre_torn = store.runtime_dir(&deps_a.abi_hash, &deps_a.bundle_sha256);
    fs::create_dir_all(&pre_torn).unwrap();
    fs::write(pre_torn.join("garbage.tmp"), b"incomplete").unwrap();
    assert!(!store.is_installed_complete(&deps_a).unwrap());

    let barrier = Arc::new(Barrier::new(5));
    let mut handles = Vec::new();
    for tid in 0..4usize {
        let (st, bar, da, db, ba, bb) = (
            Arc::clone(&store),
            Arc::clone(&barrier),
            deps_a.clone(),
            deps_b.clone(),
            bytes_a.clone(),
            bytes_b.clone(),
        );
        handles.push(thread::spawn(move || {
            bar.wait();
            for round in 0..8usize {
                let (d, p) = if (tid + round) % 2 == 0 {
                    (&da, ba.as_slice())
                } else {
                    (&db, bb.as_slice())
                };
                assert_eq!(
                    st.install_verified_bytes(d, p).unwrap(),
                    st.runtime_dir(&d.abi_hash, &d.bundle_sha256)
                );
            }
        }));
    }
    let (gc_st, gc_bar, keep_a) = (
        Arc::clone(&store),
        Arc::clone(&barrier),
        HashSet::from([format!("{TEST_ABI_HASH}/{}", sha_a.as_hex())]),
    );
    handles.push(thread::spawn(move || {
        gc_bar.wait();
        for _ in 0..8usize {
            let rep = gc_st.gc(&keep_a).unwrap();
            assert!(
                !rep.removed
                    .contains(&format!("{TEST_ABI_HASH}/{}", sha_a.as_hex()))
            );
        }
    }));
    for h in handles {
        h.join().unwrap();
    }
    assert!(store.is_installed_complete(&deps_a).unwrap());
    let _ = store.gc(&HashSet::new()).unwrap();

    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "child_hold_runtime_lock_helper", "--nocapture"])
        .env("CORDIS_TEST_CHILD_LOCK_STORE", store.root())
        .env("CORDIS_TEST_CHILD_LOCK_ABI", TEST_ABI_HASH)
        .env("CORDIS_TEST_CHILD_LOCK_SHA", sha_b.as_hex())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    while reader.read_line(&mut line).unwrap() > 0 && !line.contains("LOCKED_AND_TORN") {
        line.clear();
    }
    assert!(line.contains("LOCKED_AND_TORN"));

    let abi_dir = store.root().join("runtimes").join(TEST_ABI_HASH);
    let torn_tmp = abi_dir.join(format!(".tmp-{}-childtorn", sha_b.as_hex()));
    let torn_stale = abi_dir.join(format!(".stale-{}-childtorn", sha_b.as_hex()));
    assert_eq!(store.gc(&HashSet::new()).unwrap().reclaimed_bytes, 0);
    assert!(torn_tmp.is_dir() && torn_stale.is_dir());

    child.kill().unwrap();
    let _ = child.wait().unwrap();

    let post_kill = store.gc(&HashSet::new()).unwrap();
    assert!(post_kill.reclaimed_bytes >= 384);
    assert!(!torn_tmp.exists() && !torn_stale.exists());
    assert_eq!(
        store.install_verified_bytes(&deps_b, &bytes_b).unwrap(),
        store.runtime_dir(TEST_ABI_HASH, &sha_b)
    );
    assert!(store.is_installed_complete(&deps_b).unwrap());
    assert_store_and_advisory_lock_boundaries(&store, &abi_dir, &deps_b, &sha_b);
}
