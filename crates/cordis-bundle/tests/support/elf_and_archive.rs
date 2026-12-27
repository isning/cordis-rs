//! Shared synthetic ELF binary and `CORDISRT` v1 archive builders for `runtime_store_lifecycle`.

use cordis_bundle::{
    AbiHashInputs, RUNTIME_ARCHIVE_MAGIC, RUNTIME_ARCHIVE_VERSION, SafeRelPath, SdkMetaCrateEntry,
    SdkMetaManifest, Sha256Digest, TargetTriple,
};

pub const TEST_ABI_HASH: &str = "0123456789abcdef";

pub fn baseline_abi_inputs() -> AbiHashInputs {
    AbiHashInputs {
        rustc_version: "rustc 1.98.1 (cordis)".to_owned(),
        std_svh: "a1b2c3d4e5f60718".to_owned(),
        target_triple: TargetTriple::parse("x86_64-unknown-linux-gnu").unwrap(),
        panic_mode: "unwind".to_owned(),
        sdk_lockfile_sha256: "f".repeat(64),
    }
}

pub fn baseline_sdk_meta() -> SdkMetaManifest {
    SdkMetaManifest {
        host_triple: TargetTriple::parse("x86_64-unknown-linux-gnu").unwrap(),
        target_triple: TargetTriple::parse("aarch64-unknown-linux-gnu").unwrap(),
        abi_hash: TEST_ABI_HASH.to_owned(),
        bundle_sha256: Sha256Digest::from_bytes(b"sdk-meta-seed"),
        rustc_version: "rustc 1.98.1".to_owned(),
        std_soname: "libstd-cordis.so".to_owned(),
        sdk_soname: Some("libcordis_plugin_sdk.so".to_owned()),
        sdk_import_lib: Some(SafeRelPath::parse_single_filename("cordis_sdk.dll.lib").unwrap()),
        crates: vec![SdkMetaCrateEntry {
            crate_name: "cordis_plugin_sdk".to_owned(),
            kind: "dylib".to_owned(),
            version: "0.11.0".to_owned(),
            features: vec!["shared-runtime".to_owned()],
            artifact_filename: SafeRelPath::parse_single_filename("libcordis_plugin_sdk.so")
                .unwrap(),
        }],
    }
}

pub fn frame_bytes(magic: &[u8; 8], version: u8, declared_hlen: u32, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(13 + payload.len());
    out.extend_from_slice(magic);
    out.push(version);
    out.extend_from_slice(&declared_hlen.to_le_bytes());
    out.extend_from_slice(payload);
    out
}

pub fn raw_archive_with_json(json_header: &[u8], body: &[u8]) -> Vec<u8> {
    let hlen = u32::try_from(json_header.len()).unwrap();
    let mut out = frame_bytes(
        RUNTIME_ARCHIVE_MAGIC,
        RUNTIME_ARCHIVE_VERSION,
        hlen,
        json_header,
    );
    out.extend_from_slice(body);
    out
}

pub fn craft_elf64_shdr(
    soname: Option<&[u8]>,
    override_d_val: Option<u64>,
    terminate_strtab: bool,
    bad_sh_link: bool,
) -> Vec<u8> {
    let mut dynstr = vec![0u8];
    let soname_off = dynstr.len() as u64;
    if let Some(raw) = soname {
        dynstr.extend_from_slice(raw);
        if terminate_strtab {
            dynstr.push(0);
        }
    }
    let mut dynamic = Vec::new();
    dynamic.extend_from_slice(&30u64.to_le_bytes());
    dynamic.extend_from_slice(&0u64.to_le_bytes());
    if soname.is_some() || override_d_val.is_some() {
        dynamic.extend_from_slice(&14u64.to_le_bytes());
        dynamic.extend_from_slice(&override_d_val.unwrap_or(soname_off).to_le_bytes());
    }
    dynamic.extend_from_slice(&[0u8; 16]);

    let dyn_off = 64usize;
    let dynstr_off = dyn_off + dynamic.len();
    let shoff = (dynstr_off + dynstr.len() + 7) & !7;
    let mut buf = vec![0u8; shoff + 3 * 64];
    buf[0..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
    buf[16..18].copy_from_slice(&3u16.to_le_bytes());
    buf[18..20].copy_from_slice(&62u16.to_le_bytes());
    buf[20..24].copy_from_slice(&1u32.to_le_bytes());
    buf[40..48].copy_from_slice(&(shoff as u64).to_le_bytes());
    buf[52..54].copy_from_slice(&64u16.to_le_bytes());
    buf[58..60].copy_from_slice(&64u16.to_le_bytes());
    buf[60..62].copy_from_slice(&3u16.to_le_bytes());
    buf[dyn_off..dyn_off + dynamic.len()].copy_from_slice(&dynamic);
    buf[dynstr_off..dynstr_off + dynstr.len()].copy_from_slice(&dynstr);

    let sh_link: u32 = if bad_sh_link { 99 } else { 2 };
    let b1 = shoff + 64;
    buf[b1 + 4..b1 + 8].copy_from_slice(&6u32.to_le_bytes());
    buf[b1 + 24..b1 + 32].copy_from_slice(&(dyn_off as u64).to_le_bytes());
    buf[b1 + 32..b1 + 40].copy_from_slice(&(dynamic.len() as u64).to_le_bytes());
    buf[b1 + 40..b1 + 44].copy_from_slice(&sh_link.to_le_bytes());
    buf[b1 + 56..b1 + 64].copy_from_slice(&16u64.to_le_bytes());

    let b2 = shoff + 128;
    buf[b2 + 4..b2 + 8].copy_from_slice(&3u32.to_le_bytes());
    buf[b2 + 24..b2 + 32].copy_from_slice(&(dynstr_off as u64).to_le_bytes());
    buf[b2 + 32..b2 + 40].copy_from_slice(&(dynstr.len() as u64).to_le_bytes());
    buf
}

pub fn craft_elf64_phdr(
    soname: Option<&[u8]>,
    p_offset_override: Option<u64>,
    include_strtab_tags: bool,
) -> Vec<u8> {
    let ehdr_size = 64usize;
    let phdr_size = 56usize;
    let dyn_off = ehdr_size + 2 * phdr_size;
    let mut dynstr = vec![0u8];
    let soname_off = dynstr.len() as u64;
    if let Some(s) = soname {
        dynstr.extend_from_slice(s);
        dynstr.push(0);
    }
    let base_vaddr = 0x4000u64;
    let mut dynamic = Vec::new();
    if soname.is_some() {
        dynamic.extend_from_slice(&14u64.to_le_bytes());
        dynamic.extend_from_slice(&soname_off.to_le_bytes());
    }
    let strtab_pos = dynamic.len();
    if include_strtab_tags {
        dynamic.extend_from_slice(&5u64.to_le_bytes());
        dynamic.extend_from_slice(&0u64.to_le_bytes());
        dynamic.extend_from_slice(&10u64.to_le_bytes());
        dynamic.extend_from_slice(&(dynstr.len() as u64).to_le_bytes());
    }
    dynamic.extend_from_slice(&30u64.to_le_bytes());
    dynamic.extend_from_slice(&0u64.to_le_bytes());
    dynamic.extend_from_slice(&[0u8; 16]);
    let dynstr_off = dyn_off + dynamic.len();
    if include_strtab_tags {
        let vaddr = base_vaddr + (dynstr_off as u64);
        dynamic[strtab_pos + 8..strtab_pos + 16].copy_from_slice(&vaddr.to_le_bytes());
    }
    let total_len = dynstr_off + dynstr.len();
    let mut buf = vec![0u8; total_len];
    buf[0..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
    buf[16..18].copy_from_slice(&3u16.to_le_bytes());
    buf[18..20].copy_from_slice(&62u16.to_le_bytes());
    buf[20..24].copy_from_slice(&1u32.to_le_bytes());
    buf[32..40].copy_from_slice(&(ehdr_size as u64).to_le_bytes());
    buf[52..54].copy_from_slice(&64u16.to_le_bytes());
    buf[54..56].copy_from_slice(&(phdr_size as u16).to_le_bytes());
    buf[56..58].copy_from_slice(&2u16.to_le_bytes());

    let p0 = ehdr_size;
    buf[p0..p0 + 4].copy_from_slice(&1u32.to_le_bytes());
    buf[p0 + 4..p0 + 8].copy_from_slice(&5u32.to_le_bytes());
    buf[p0 + 16..p0 + 24].copy_from_slice(&base_vaddr.to_le_bytes());
    buf[p0 + 32..p0 + 40].copy_from_slice(&(total_len as u64).to_le_bytes());
    buf[p0 + 40..p0 + 48].copy_from_slice(&(total_len as u64).to_le_bytes());

    let p1 = ehdr_size + phdr_size;
    buf[p1..p1 + 4].copy_from_slice(&2u32.to_le_bytes());
    buf[p1 + 4..p1 + 8].copy_from_slice(&6u32.to_le_bytes());
    buf[p1 + 8..p1 + 16]
        .copy_from_slice(&p_offset_override.unwrap_or(dyn_off as u64).to_le_bytes());
    buf[p1 + 16..p1 + 24].copy_from_slice(&(base_vaddr + (dyn_off as u64)).to_le_bytes());
    buf[p1 + 32..p1 + 40].copy_from_slice(&(dynamic.len() as u64).to_le_bytes());
    buf[p1 + 40..p1 + 48].copy_from_slice(&(dynamic.len() as u64).to_le_bytes());

    buf[dyn_off..dyn_off + dynamic.len()].copy_from_slice(&dynamic);
    buf[dynstr_off..dynstr_off + dynstr.len()].copy_from_slice(&dynstr);
    buf
}

pub fn craft_elf32_shdr(soname: &[u8]) -> Vec<u8> {
    let mut dynstr = vec![0u8];
    let soname_off = dynstr.len() as u32;
    dynstr.extend_from_slice(soname);
    dynstr.push(0);
    let mut dynamic = Vec::with_capacity(16);
    dynamic.extend_from_slice(&14u32.to_le_bytes());
    dynamic.extend_from_slice(&soname_off.to_le_bytes());
    dynamic.extend_from_slice(&[0u8; 8]);

    let dyn_off = 52usize;
    let dynstr_off = dyn_off + dynamic.len();
    let shoff = (dynstr_off + dynstr.len() + 3) & !3;
    let mut buf = vec![0u8; shoff + 3 * 40];
    buf[0..7].copy_from_slice(b"\x7fELF\x01\x01\x01");
    buf[16..18].copy_from_slice(&3u16.to_le_bytes());
    buf[18..20].copy_from_slice(&3u16.to_le_bytes());
    buf[20..24].copy_from_slice(&1u32.to_le_bytes());
    buf[32..36].copy_from_slice(&(shoff as u32).to_le_bytes());
    buf[40..42].copy_from_slice(&52u16.to_le_bytes());
    buf[46..48].copy_from_slice(&40u16.to_le_bytes());
    buf[48..50].copy_from_slice(&3u16.to_le_bytes());
    buf[dyn_off..dyn_off + dynamic.len()].copy_from_slice(&dynamic);
    buf[dynstr_off..dynstr_off + dynstr.len()].copy_from_slice(&dynstr);

    let sec1 = shoff + 40;
    buf[sec1 + 4..sec1 + 8].copy_from_slice(&6u32.to_le_bytes());
    buf[sec1 + 16..sec1 + 20].copy_from_slice(&(dyn_off as u32).to_le_bytes());
    buf[sec1 + 20..sec1 + 24].copy_from_slice(&(dynamic.len() as u32).to_le_bytes());
    buf[sec1 + 24..sec1 + 28].copy_from_slice(&2u32.to_le_bytes());
    buf[sec1 + 36..sec1 + 40].copy_from_slice(&8u32.to_le_bytes());

    let sec2 = shoff + 80;
    buf[sec2 + 4..sec2 + 8].copy_from_slice(&3u32.to_le_bytes());
    buf[sec2 + 16..sec2 + 20].copy_from_slice(&(dynstr_off as u32).to_le_bytes());
    buf[sec2 + 20..sec2 + 24].copy_from_slice(&(dynstr.len() as u32).to_le_bytes());
    buf
}

pub fn elf64_bad_phentsize() -> Vec<u8> {
    let mut b = craft_elf64_phdr(Some(b"lib.so"), None, true);
    b[54..56].copy_from_slice(&1u16.to_le_bytes());
    b
}

pub fn elf64_pt_unaligned_filesz() -> Vec<u8> {
    let mut b = craft_elf64_phdr(Some(b"lib.so"), None, true);
    let p1 = 64 + 56;
    b[p1 + 32..p1 + 40].copy_from_slice(&7u64.to_le_bytes());
    b
}

pub fn elf64_pt_strtab_outside_load() -> Vec<u8> {
    let mut b = craft_elf64_phdr(Some(b"lib.so"), None, true);
    b[64 + 16..64 + 24].copy_from_slice(&0x9000u64.to_le_bytes());
    b
}

pub fn elf64_pt_strsz_overflows_load() -> Vec<u8> {
    let mut b = craft_elf64_phdr(Some(b"lib.so"), None, true);
    b[64 + 32..64 + 40].copy_from_slice(&8u64.to_le_bytes());
    b
}

pub fn elf64_bad_shentsize() -> Vec<u8> {
    let mut b = craft_elf64_shdr(Some(b"lib.so"), None, true, false);
    b[58..60].copy_from_slice(&1u16.to_le_bytes());
    b
}

pub fn elf64_sht_sh_link_zero() -> Vec<u8> {
    let mut b = craft_elf64_shdr(Some(b"lib.so"), None, true, false);
    let shoff = u64::from_le_bytes(b[40..48].try_into().unwrap()) as usize;
    b[shoff + 64 + 40..shoff + 64 + 44].copy_from_slice(&0u32.to_le_bytes());
    b
}

pub fn elf64_sht_link_not_strtab() -> Vec<u8> {
    let mut b = craft_elf64_shdr(Some(b"lib.so"), None, true, false);
    let shoff = u64::from_le_bytes(b[40..48].try_into().unwrap()) as usize;
    b[shoff + 128 + 4..shoff + 128 + 8].copy_from_slice(&1u32.to_le_bytes());
    b
}

pub fn elf64_sht_strtab_oob() -> Vec<u8> {
    let mut b = craft_elf64_shdr(Some(b"lib.so"), None, true, false);
    let shoff = u64::from_le_bytes(b[40..48].try_into().unwrap()) as usize;
    b[shoff + 128 + 24..shoff + 128 + 32].copy_from_slice(&999_999u64.to_le_bytes());
    b
}

pub fn elf64_sht_dynamic_bad_entsize() -> Vec<u8> {
    let mut b = craft_elf64_shdr(Some(b"lib.so"), None, true, false);
    let shoff = u64::from_le_bytes(b[40..48].try_into().unwrap()) as usize;
    b[shoff + 64 + 32..shoff + 64 + 40].copy_from_slice(&7u64.to_le_bytes());
    b
}

pub fn build_valid_1024_entry_archive() -> Vec<u8> {
    let mut arch = cordis_bundle::RuntimeArchive::new(TEST_ABI_HASH).unwrap();
    for idx in 0..cordis_bundle::MAX_ARCHIVE_ENTRIES {
        arch.add_file(
            SafeRelPath::parse(&format!("d{:02}/f_{idx:04}.bin", idx % 16)).unwrap(),
            vec![1; 2],
        )
        .unwrap();
    }
    arch.encode().unwrap().0
}

pub fn build_invalid_1025_entry_archive() -> Vec<u8> {
    let entries: Vec<String> = (0..=cordis_bundle::MAX_ARCHIVE_ENTRIES)
        .map(|i| format!(r#"{{"name":"f_{i:04}.bin","len":0}}"#))
        .collect();
    raw_archive_with_json(
        format!(
            r#"{{"abi_hash":"{TEST_ABI_HASH}","files":[{}]}}"#,
            entries.join(",")
        )
        .as_bytes(),
        b"",
    )
}

pub fn assert_store_and_advisory_lock_boundaries(
    store: &cordis_bundle::RuntimeStore,
    abi_dir: &std::path::Path,
    deps_b: &cordis_bundle::RuntimeDeps,
    sha_b: &Sha256Digest,
) {
    use std::collections::HashSet;
    use std::fs;
    use std::path::Path;

    use cordis_bundle::{
        ElfSoname, RuntimeArchive, RuntimeDeps, RuntimeStore, RuntimeStoreError, SafeFsError,
        inspect_elf_soname, open_advisory_lock_file_nofollow,
    };

    let mut bad_endian_elf = craft_elf64_phdr(Some(b"lib.so"), None, true);
    bad_endian_elf[5] = 0;
    assert_eq!(inspect_elf_soname(&bad_endian_elf), ElfSoname::Malformed);
    let mut big_endian_bad_hdr = craft_elf64_phdr(Some(b"lib.so"), None, true);
    big_endian_bad_hdr[5] = 2;
    assert_eq!(
        inspect_elf_soname(&big_endian_bad_hdr),
        ElfSoname::Malformed
    );
    assert_eq!(
        inspect_elf_soname(&craft_elf64_be_shdr(b"libbe.so")),
        ElfSoname::Found("libbe.so".to_owned())
    );
    let host_t = TargetTriple::parse("x86_64-unknown-linux-gnu").unwrap();
    let tgt_t = TargetTriple::parse("aarch64-unknown-linux-gnu").unwrap();
    assert_eq!(
        store.sdk_meta_dir(TEST_ABI_HASH, sha_b, &host_t, &tgt_t),
        store
            .runtime_dir(TEST_ABI_HASH, sha_b)
            .join("sdk-meta/x86_64-unknown-linux-gnu__aarch64-unknown-linux-gnu")
    );
    assert_exact_archive_cap_boundaries();
    let mut strsz_overflow_elf = craft_elf64_phdr(Some(b"lib.so"), None, true);
    let dyn_off = 64 + 2 * 56;
    strsz_overflow_elf[dyn_off + 32 + 8..dyn_off + 48].copy_from_slice(&u64::MAX.to_le_bytes());
    assert_eq!(
        inspect_elf_soname(&strsz_overflow_elf),
        ElfSoname::Malformed
    );

    assert!(matches!(
        store.ensure_runtime(&RuntimeDeps {
            bundle_sha256: Sha256Digest::from_bytes(b"missing"),
            ..deps_b.clone()
        }),
        Err(RuntimeStoreError::NotFound { .. })
    ));
    assert!(matches!(
        store.ensure_runtime(&RuntimeDeps {
            bundle_sha256: Sha256Digest::from_bytes(b"missing"),
            url: Some("file://missing.bin".to_owned()),
            ..deps_b.clone()
        }),
        Err(RuntimeStoreError::NotFound { .. })
    ));
    assert_eq!(
        store.ensure_runtime(deps_b).unwrap(),
        store.runtime_dir(TEST_ABI_HASH, sha_b)
    );
    assert!(matches!(
        store.install_verified_bytes(deps_b, b"wrong-bytes"),
        Err(RuntimeStoreError::Sha256Mismatch { .. })
    ));
    let mut wrong_abi_arch = RuntimeArchive::new("fedcba9876543210").unwrap();
    wrong_abi_arch
        .add_file(SafeRelPath::parse("libstd-b.so").unwrap(), b"MZ".to_vec())
        .unwrap();
    let (wrong_abi_bytes, wrong_abi_sha) = wrong_abi_arch.encode().unwrap();
    assert!(matches!(
        store.install_verified_bytes(
            &RuntimeDeps {
                bundle_sha256: wrong_abi_sha,
                ..deps_b.clone()
            },
            &wrong_abi_bytes
        ),
        Err(RuntimeStoreError::InvalidArchive(_))
    ));
    let raw_lib = b"MZ-raw-single-lib";
    let raw_deps = RuntimeDeps {
        bundle_sha256: Sha256Digest::from_bytes(raw_lib),
        sdk_filename: Some(SafeRelPath::parse("libstd-b.so").unwrap()),
        sdk_soname: None,
        ..deps_b.clone()
    };
    assert_eq!(
        store.install_verified_bytes(&raw_deps, raw_lib).unwrap(),
        store.runtime_dir(TEST_ABI_HASH, &raw_deps.bundle_sha256)
    );
    assert!(store.is_installed_complete(&raw_deps).unwrap());

    let empty_tmp = tempfile::tempdir().unwrap();
    assert!(
        !RuntimeStore::new(empty_tmp.path().join("nonexistent"))
            .is_installed_complete(deps_b)
            .unwrap()
    );
    assert_eq!(
        RuntimeStore::new(empty_tmp.path().join("nonexistent"))
            .gc(&HashSet::new())
            .unwrap()
            .removed
            .len(),
        0
    );
    assert_eq!(
        RuntimeStore::new(empty_tmp.path())
            .gc(&HashSet::new())
            .unwrap()
            .removed
            .len(),
        0
    );
    let file_as_root = empty_tmp.path().join("not_a_dir");
    fs::write(&file_as_root, b"x").unwrap();
    assert!(
        RuntimeStore::new(&file_as_root)
            .is_installed_complete(deps_b)
            .is_err()
    );
    assert!(
        RuntimeStore::new(&file_as_root)
            .gc(&HashSet::new())
            .is_err()
    );

    let raw_rt_dir = store.runtime_dir(TEST_ABI_HASH, &raw_deps.bundle_sha256);
    fs::write(raw_rt_dir.join("oversized_sdk.so"), [0x7fu8; 64]).unwrap();
    assert!(
        RuntimeStore::new(store.root())
            .with_max_fetch_bytes(32)
            .is_installed_complete(&RuntimeDeps {
                sdk_filename: Some(SafeRelPath::parse("oversized_sdk.so").unwrap()),
                ..raw_deps.clone()
            })
            .is_err()
    );

    let held_raw_lock = open_advisory_lock_file_nofollow(&store.root().join(".locks").join(
        format!("{TEST_ABI_HASH}-{}.lock", raw_deps.bundle_sha256.as_hex()),
    ))
    .unwrap();
    held_raw_lock.try_lock().unwrap();
    let non_abi_parent = store.root().join("runtimes/not_an_abi");
    fs::create_dir_all(non_abi_parent.join("sub")).unwrap();
    fs::create_dir_all(abi_dir.join(".tmp-nonhex_orphan")).unwrap();
    fs::create_dir_all(abi_dir.join(".tmp-badhex-123")).unwrap();
    fs::create_dir_all(abi_dir.join("legacy_unhashed_dir")).unwrap();
    fs::create_dir_all(non_abi_parent.join(sha_b.as_hex())).unwrap();
    let held_unmanaged =
        open_advisory_lock_file_nofollow(&store.root().join(".locks/unmanaged-gc.lock")).unwrap();
    held_unmanaged.try_lock().unwrap();
    let guarded_sweep = store.gc(&HashSet::new()).unwrap();
    assert!(
        !guarded_sweep
            .removed
            .contains(&format!("{TEST_ABI_HASH}/legacy_unhashed_dir"))
    );
    assert!(
        !guarded_sweep
            .removed
            .contains(&format!("not_an_abi/{}", sha_b.as_hex()))
    );
    drop(held_unmanaged);
    let sweep = store.gc(&HashSet::new()).unwrap();
    assert!(
        sweep
            .removed
            .contains(&format!("{TEST_ABI_HASH}/legacy_unhashed_dir"))
    );
    assert!(sweep.removed.contains(&"not_an_abi/sub".to_owned()));
    assert!(!non_abi_parent.exists());
    assert!(raw_rt_dir.is_dir());
    drop(held_raw_lock);
    let sweep2 = store.gc(&HashSet::new()).unwrap();
    assert!(sweep2.removed.contains(&format!(
        "{TEST_ABI_HASH}/{}",
        raw_deps.bundle_sha256.as_hex()
    )));

    assert!(open_advisory_lock_file_nofollow(Path::new("/")).is_err());
    let lock_dir_collision = empty_tmp.path().join("dir.lock");
    fs::create_dir_all(&lock_dir_collision).unwrap();
    assert!(matches!(
        open_advisory_lock_file_nofollow(&lock_dir_collision),
        Err(SafeFsError::NotRegularFile { .. })
    ));
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt as _;
        use std::os::unix::fs::{PermissionsExt as _, symlink};

        let sym_lock = empty_tmp.path().join("sym.lock");
        symlink(&file_as_root, &sym_lock).unwrap();
        assert!(matches!(
            open_advisory_lock_file_nofollow(&sym_lock),
            Err(SafeFsError::SymlinkOrEscape { .. })
        ));
        let fifo_lock = empty_tmp.path().join("fifo.lock");
        let c_fifo = CString::new(fifo_lock.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
        assert!(matches!(
            open_advisory_lock_file_nofollow(&fifo_lock),
            Err(SafeFsError::NotRegularFile { .. })
        ));
        let ro_lock = empty_tmp.path().join("ro.lock");
        fs::write(&ro_lock, b"").unwrap();
        fs::set_permissions(&ro_lock, fs::Permissions::from_mode(0o000)).unwrap();
        let ro_res = open_advisory_lock_file_nofollow(&ro_lock);
        fs::set_permissions(&ro_lock, fs::Permissions::from_mode(0o600)).unwrap();
        let sealed_parent = empty_tmp.path().join("sealed_parent");
        fs::create_dir_all(sealed_parent.join("store")).unwrap();
        fs::set_permissions(&sealed_parent, fs::Permissions::from_mode(0o000)).unwrap();
        let sealed_gc_res = RuntimeStore::new(sealed_parent.join("store")).gc(&HashSet::new());
        let sealed_chk_res =
            RuntimeStore::new(sealed_parent.join("store")).is_installed_complete(deps_b);
        fs::set_permissions(&sealed_parent, fs::Permissions::from_mode(0o700)).unwrap();
        let unreadable_sdk_dir = store.runtime_dir(TEST_ABI_HASH, sha_b);
        fs::create_dir_all(&unreadable_sdk_dir).unwrap();
        fs::write(
            unreadable_sdk_dir.join(deps_b.filename.as_path()),
            craft_elf64_phdr(Some(b"libstd-b.so"), None, true),
        )
        .unwrap();
        let unreadable_sdk = unreadable_sdk_dir.join("unreadable_sdk.so");
        fs::write(&unreadable_sdk, b"MZ").unwrap();
        fs::set_permissions(&unreadable_sdk, fs::Permissions::from_mode(0o000)).unwrap();
        let unreadable_sdk_res = store.is_installed_complete(&RuntimeDeps {
            sdk_filename: Some(SafeRelPath::parse("unreadable_sdk.so").unwrap()),
            ..deps_b.clone()
        });
        fs::set_permissions(&unreadable_sdk, fs::Permissions::from_mode(0o600)).unwrap();
        let _ = fs::remove_dir_all(&unreadable_sdk_dir);
        if unsafe { libc::geteuid() } != 0 {
            assert!(matches!(ro_res, Err(SafeFsError::Io { .. })));
            assert!(matches!(sealed_gc_res, Err(RuntimeStoreError::Io(_))));
            assert!(matches!(sealed_chk_res, Err(RuntimeStoreError::SafeFs(_))));
            assert!(matches!(
                unreadable_sdk_res,
                Err(RuntimeStoreError::SafeFs(_))
            ));
        }

        fs::create_dir_all(abi_dir).unwrap();
        let inner_dir = abi_dir.join("legacy_with_symlink");
        fs::create_dir_all(&inner_dir).unwrap();
        symlink(&file_as_root, inner_dir.join("escaped_link")).unwrap();
        assert!(matches!(
            store.gc(&HashSet::new()),
            Err(RuntimeStoreError::SafeFs(
                SafeFsError::SymlinkOrEscape { .. }
            ))
        ));
    }
}

fn craft_elf64_be_shdr(soname: &[u8]) -> Vec<u8> {
    let mut dynstr = vec![0u8];
    let soname_off = dynstr.len() as u64;
    dynstr.extend_from_slice(soname);
    dynstr.push(0);
    let mut dynamic = Vec::new();
    dynamic.extend_from_slice(&14u64.to_be_bytes());
    dynamic.extend_from_slice(&soname_off.to_be_bytes());
    dynamic.extend_from_slice(&[0u8; 16]);

    let dyn_off = 64usize;
    let dynstr_off = dyn_off + dynamic.len();
    let shoff = (dynstr_off + dynstr.len() + 7) & !7;
    let mut buf = vec![0u8; shoff + 3 * 64];
    buf[0..7].copy_from_slice(b"\x7fELF\x02\x02\x01");
    buf[16..18].copy_from_slice(&3u16.to_be_bytes());
    buf[18..20].copy_from_slice(&43u16.to_be_bytes());
    buf[20..24].copy_from_slice(&1u32.to_be_bytes());
    buf[40..48].copy_from_slice(&(shoff as u64).to_be_bytes());
    buf[52..54].copy_from_slice(&64u16.to_be_bytes());
    buf[58..60].copy_from_slice(&64u16.to_be_bytes());
    buf[60..62].copy_from_slice(&3u16.to_be_bytes());
    buf[dyn_off..dyn_off + dynamic.len()].copy_from_slice(&dynamic);
    buf[dynstr_off..dynstr_off + dynstr.len()].copy_from_slice(&dynstr);

    let b1 = shoff + 64;
    buf[b1 + 4..b1 + 8].copy_from_slice(&6u32.to_be_bytes());
    buf[b1 + 24..b1 + 32].copy_from_slice(&(dyn_off as u64).to_be_bytes());
    buf[b1 + 32..b1 + 40].copy_from_slice(&(dynamic.len() as u64).to_be_bytes());
    buf[b1 + 40..b1 + 44].copy_from_slice(&2u32.to_be_bytes());
    buf[b1 + 56..b1 + 64].copy_from_slice(&16u64.to_be_bytes());

    let b2 = shoff + 128;
    buf[b2 + 4..b2 + 8].copy_from_slice(&3u32.to_be_bytes());
    buf[b2 + 24..b2 + 32].copy_from_slice(&(dynstr_off as u64).to_be_bytes());
    buf[b2 + 32..b2 + 40].copy_from_slice(&(dynstr.len() as u64).to_be_bytes());
    buf
}

fn assert_exact_archive_cap_boundaries() {
    let mut hdr_arch = cordis_bundle::RuntimeArchive::new(TEST_ABI_HASH).unwrap();
    let seg = "a".repeat(250);
    for idx in 0..1014usize {
        hdr_arch
            .add_file(
                SafeRelPath::parse(&format!("{seg}/{seg}/{seg}/{seg}/f_{idx:04}.bin")).unwrap(),
                Vec::new(),
            )
            .unwrap();
    }
    let (probe_wire, _) = hdr_arch.encode().unwrap();
    let rem = cordis_bundle::MAX_ARCHIVE_HEADER_BYTES - (probe_wire.len() - 13);
    let target_name_len = rem - 20;
    let mut pad_name = String::with_capacity(target_name_len);
    while target_name_len - pad_name.len() > 200 {
        pad_name.push_str(&"p".repeat(199));
        pad_name.push('/');
    }
    pad_name.push_str(&"z".repeat(target_name_len - pad_name.len()));
    assert_eq!(pad_name.len(), target_name_len);
    hdr_arch
        .add_file(SafeRelPath::parse(&pad_name).unwrap(), Vec::new())
        .unwrap();
    let (exact_hdr_wire, _) = hdr_arch.encode().unwrap();
    assert_eq!(
        exact_hdr_wire.len() - 13,
        cordis_bundle::MAX_ARCHIVE_HEADER_BYTES
    );

    let mut wire_arch = cordis_bundle::RuntimeArchive::new(TEST_ABI_HASH).unwrap();
    wire_arch
        .add_file(
            SafeRelPath::parse("exact.bin").unwrap(),
            vec![0u8; (cordis_bundle::DEFAULT_MAX_FETCH_BYTES as usize) - 91],
        )
        .unwrap();
    let (exact_total_wire, _) = wire_arch.encode().unwrap();
    assert_eq!(
        exact_total_wire.len() as u64,
        cordis_bundle::DEFAULT_MAX_FETCH_BYTES
    );
}
