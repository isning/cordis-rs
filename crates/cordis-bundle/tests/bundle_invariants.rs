//! Forward & invariant tests for `cordis-bundle`.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::Path;
use std::sync::Arc;

use cordis_bundle::{
    AbiHashInputs, ArtifactEntry, ArtifactKind, BUNDLE_SCHEMA_VERSION, BundleManifest,
    DenyAllUrlPolicy, FetchError, HOST_TARGET_TRIPLE, HostCompatReq, LocalMirrorFetcher,
    OwnershipPolicy, PublicIpOnlyPolicy, RuntimeArchive, RuntimeDeps, RuntimeFetcher, RuntimeStore,
    RuntimeStoreError, SafeFsError, SafeRelPath, SdkMetaManifest, Sha256Digest, TargetTriple,
    UrlAccessPolicy, WasmBundleExtension, is_non_public_ip, mkdir_confined, open_confined_dir,
    open_confined_file, read_confined_file_bounded, read_elf_soname, verify_elf_soname,
    verify_open_dir_security, verify_open_file_security,
};
use cordis_permissions_contract::PermissionEntitlements;

fn valid_sha() -> Sha256Digest {
    Sha256Digest::from_bytes(b"cordis-bundle-test-payload")
}

fn minimal_manifest() -> BundleManifest {
    BundleManifest {
        bundle_schema: BUNDLE_SCHEMA_VERSION,
        plugin_id: "acme.demo".to_owned(),
        version: "1.2.3".to_owned(),
        host_compat: HostCompatReq::default(),
        locales: Some(SafeRelPath::parse("locales").unwrap()),
        permissions: PermissionEntitlements::default(),
        artifacts: vec![ArtifactEntry {
            kind: ArtifactKind::Wasm,
            abi: "wasm-component-v1".to_owned(),
            triple: TargetTriple::parse("wasm32-wasip2").unwrap(),
            entry: SafeRelPath::parse("artifacts/plugin.wasm").unwrap(),
            artifact_digest: valid_sha(),
            required_caps: vec!["cordis.abi.v1".to_owned()],
            runtime_deps: None,
        }],
        extensions: BTreeMap::new(),
    }
}

/// Builds a minimal valid 64-bit little-endian ELF binary containing a `.dynamic`
/// section with a single `DT_SONAME` entry pointing into `.dynstr`.
fn craft_minimal_elf64_with_soname(soname: &str) -> Vec<u8> {
    let mut dynstr = Vec::new();
    dynstr.push(0); // index 0 = empty string
    let soname_offset = dynstr.len() as u64;
    dynstr.extend_from_slice(soname.as_bytes());
    dynstr.push(0);

    let mut shstrtab = Vec::new();
    shstrtab.push(0);
    let dyn_name_off = shstrtab.len() as u32;
    shstrtab.extend_from_slice(b".dynamic\0");
    let dynstr_name_off = shstrtab.len() as u32;
    shstrtab.extend_from_slice(b".dynstr\0");
    let shstrtab_name_off = shstrtab.len() as u32;
    shstrtab.extend_from_slice(b".shstrtab\0");

    // 2 Elf64_Dyn entries (16 bytes each): DT_SONAME (14) + DT_NULL (0)
    let mut dynamic = Vec::with_capacity(32);
    dynamic.extend_from_slice(&14u64.to_le_bytes()); // DT_SONAME
    dynamic.extend_from_slice(&soname_offset.to_le_bytes());
    dynamic.extend_from_slice(&0u64.to_le_bytes()); // DT_NULL
    dynamic.extend_from_slice(&0u64.to_le_bytes());

    let ehdr_size = 64usize;
    let dyn_off = ehdr_size;
    let dynstr_off = dyn_off + dynamic.len();
    let shstrtab_off = dynstr_off + dynstr.len();
    let shoff = (shstrtab_off + shstrtab.len() + 7) & !7;

    let mut buf = vec![0u8; shoff + 4 * 64];

    // ELF64 header
    buf[0..4].copy_from_slice(b"\x7fELF");
    buf[4] = 2; // ELFCLASS64
    buf[5] = 1; // ELFDATA2LSB
    buf[6] = 1; // EV_CURRENT
    buf[16..18].copy_from_slice(&3u16.to_le_bytes()); // ET_DYN
    buf[18..20].copy_from_slice(&62u16.to_le_bytes()); // EM_X86_64
    buf[20..24].copy_from_slice(&1u32.to_le_bytes()); // EV_CURRENT
    buf[40..48].copy_from_slice(&(shoff as u64).to_le_bytes()); // e_shoff
    buf[52..54].copy_from_slice(&64u16.to_le_bytes()); // e_ehsize
    buf[58..60].copy_from_slice(&64u16.to_le_bytes()); // e_shentsize
    buf[60..62].copy_from_slice(&4u16.to_le_bytes()); // e_shnum
    buf[62..64].copy_from_slice(&3u16.to_le_bytes()); // e_shstrndx

    // Section payloads
    buf[dyn_off..dyn_off + dynamic.len()].copy_from_slice(&dynamic);
    buf[dynstr_off..dynstr_off + dynstr.len()].copy_from_slice(&dynstr);
    buf[shstrtab_off..shstrtab_off + shstrtab.len()].copy_from_slice(&shstrtab);

    // Helper to write Elf64_Shdr at index `idx`
    let write_shdr = |buf: &mut [u8],
                      idx: usize,
                      sh_name: u32,
                      sh_type: u32,
                      sh_offset: u64,
                      sh_size: u64,
                      sh_link: u32,
                      sh_entsize: u64| {
        let base = shoff + idx * 64;
        buf[base..base + 4].copy_from_slice(&sh_name.to_le_bytes());
        buf[base + 4..base + 8].copy_from_slice(&sh_type.to_le_bytes());
        buf[base + 24..base + 32].copy_from_slice(&sh_offset.to_le_bytes());
        buf[base + 32..base + 40].copy_from_slice(&sh_size.to_le_bytes());
        buf[base + 40..base + 44].copy_from_slice(&sh_link.to_le_bytes());
        buf[base + 56..base + 64].copy_from_slice(&sh_entsize.to_le_bytes());
    };

    // Section 1: .dynamic (SHT_DYNAMIC = 6, sh_link = 2 -> .dynstr)
    write_shdr(
        &mut buf,
        1,
        dyn_name_off,
        6,
        dyn_off as u64,
        dynamic.len() as u64,
        2,
        16,
    );
    // Section 2: .dynstr (SHT_STRTAB = 3)
    write_shdr(
        &mut buf,
        2,
        dynstr_name_off,
        3,
        dynstr_off as u64,
        dynstr.len() as u64,
        0,
        0,
    );
    // Section 3: .shstrtab (SHT_STRTAB = 3)
    write_shdr(
        &mut buf,
        3,
        shstrtab_name_off,
        3,
        shstrtab_off as u64,
        shstrtab.len() as u64,
        0,
        0,
    );

    buf
}

#[test]
fn host_target_triple_is_full_rust_triple_and_rejects_two_part_native() {
    let host = TargetTriple::host();
    assert_eq!(host.as_str(), HOST_TARGET_TRIPLE);
    let segments: Vec<&str> = host.as_str().split('-').collect();
    assert!(
        (3..=4).contains(&segments.len()),
        "expected full 3/4-part Rust target triple, got `{host}`"
    );

    assert!(TargetTriple::parse("x86_64-unknown-linux-gnu").is_ok());
    assert!(TargetTriple::parse("aarch64-apple-darwin").is_ok());
    assert!(TargetTriple::parse("wasm32-wasip2").is_ok());
    assert!(TargetTriple::parse("wasm32-unknown-unknown").is_ok());

    // Truncated 2-part native "arch-os" triples must be rejected fail-closed.
    assert!(TargetTriple::parse("x86_64-linux").is_err());
    assert!(TargetTriple::parse("aarch64-macos").is_err());
    assert!(TargetTriple::parse("").is_err());
    assert!(TargetTriple::parse("x86_64-unknown-linux-gnu/evil").is_err());
}

#[test]
fn safe_rel_path_and_digest_and_host_compat_invariants() {
    assert!(SafeRelPath::parse("artifacts/plugin.wasm").is_ok());
    assert!(SafeRelPath::parse_single_filename("libstd-abc.so").is_ok());
    assert!(SafeRelPath::parse_single_filename("sub/libstd-abc.so").is_err());

    for bad in [
        "",
        "/abs/path",
        "../escape",
        "a/../b",
        "a/./b",
        "a\\b",
        "C:drive",
        "a//b",
        "a/",
        "bad\0name",
    ] {
        assert!(
            SafeRelPath::parse(bad).is_err(),
            "expected SafeRelPath::parse({bad:?}) to fail"
        );
    }

    let digest = Sha256Digest::from_bytes(b"hello");
    assert_eq!(digest.as_hex().len(), 64);
    assert!(digest.to_prefixed_string().starts_with("sha256:"));
    assert_eq!(
        Sha256Digest::parse_prefixed(&digest.to_prefixed_string()).unwrap(),
        digest
    );
    assert!(Sha256Digest::parse_prefixed(digest.as_hex()).is_err());
    assert!(Sha256Digest::parse_hex(&digest.as_hex().to_uppercase()).is_err());

    let compat = HostCompatReq::parse(">=0.6.0, <1.0.0").unwrap();
    assert!(compat.matches_str("0.6.1").unwrap());
    assert!(!compat.matches_str("1.0.0").unwrap());
    assert!(HostCompatReq::parse(">=0.6.0 <1.0.0").is_err());
    assert!(HostCompatReq::parse("").is_err());
    assert!(HostCompatReq::parse("   ").is_err());
    assert!(HostCompatReq::parse("not-a-semver-req").is_err());
}

#[test]
fn bundle_manifest_validates_fail_closed_and_ignores_unknown_extensions() {
    let mut manifest = minimal_manifest();
    manifest
        .extensions
        .insert("future_vendor_ext".to_owned(), serde_json::json!({"k": 1}));
    let wasm_ext = WasmBundleExtension {
        hibernatable: true,
        cache_compiled_module: true,
        cwasm_cache_subdir: Some(SafeRelPath::parse("v1/plugins").unwrap()),
        ..WasmBundleExtension::default()
    };
    manifest.set_wasm_extension(&wasm_ext).unwrap();
    assert!(manifest.validate().is_ok());
    assert!(manifest.check_host_compat("0.6.1").is_ok());
    assert!(manifest.check_host_compat("2.0.0").is_err());

    let json = serde_json::to_string(&manifest).unwrap();
    let parsed = BundleManifest::from_json_str(&json).unwrap();
    assert_eq!(parsed.wasm_extension().unwrap(), Some(wasm_ext));

    // Higher schema version must fail closed.
    let mut bad_schema = manifest.clone();
    bad_schema.bundle_schema = BUNDLE_SCHEMA_VERSION + 1;
    assert!(bad_schema.validate().is_err());

    // Invalid SemVer version must fail closed.
    let mut bad_ver = manifest.clone();
    bad_ver.version = " 1.0.0 ".to_owned();
    assert!(bad_ver.validate().is_err());

    // Mismatched ABI/target must fail closed.
    let mut bad_abi = manifest.clone();
    bad_abi.artifacts[0].abi = "stabby-v1".to_owned();
    assert!(bad_abi.validate().is_err());

    // runtime_deps on a Wasm artifact must fail closed.
    let mut bad_rd = manifest.clone();
    bad_rd.artifacts[0].runtime_deps = Some(RuntimeDeps {
        abi_hash: "0123456789abcdef".to_owned(),
        bundle_sha256: valid_sha(),
        soname: "libstd.so".to_owned(),
        filename: SafeRelPath::parse_single_filename("libstd.so").unwrap(),
        sdk_soname: None,
        sdk_filename: None,
        url: None,
    });
    assert!(bad_rd.validate().is_err());

    // Invalid extensions.wasm must fail closed.
    let mut bad_ext = manifest.clone();
    bad_ext.extensions.insert(
        "wasm".to_owned(),
        serde_json::json!({"stack_size_bytes": 0, "opt_level": "z", "max_memory_bytes": 65536}),
    );
    assert!(bad_ext.validate().is_err());
}

#[test]
fn safe_fs_enforces_confinement_bounds_and_fstat_permissions() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();

    let sub = SafeRelPath::parse("nested/cache").unwrap();
    let created = mkdir_confined(root, &sub).unwrap();
    assert!(created.is_dir());

    let file_rel = SafeRelPath::parse("nested/cache/data.bin").unwrap();
    fs::write(root.join(file_rel.as_path()), b"0123456789").unwrap();

    let bytes = read_confined_file_bounded(root, &file_rel, 10).unwrap();
    assert_eq!(bytes, b"0123456789");

    let err = read_confined_file_bounded(root, &file_rel, 9).unwrap_err();
    assert!(matches!(err, SafeFsError::TooLarge { max_bytes: 9, .. }));

    let (dir_path, dir_file) = open_confined_dir(root, &sub).unwrap();
    verify_open_dir_security(&dir_file, &dir_path, OwnershipPolicy::private_owner_only()).unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::{PermissionsExt as _, symlink};

        // fstat permission checks on open file descriptor.
        let file_path = root.join(file_rel.as_path());
        fs::set_permissions(&file_path, fs::Permissions::from_mode(0o600)).unwrap();
        let (p, f) = open_confined_file(root, &file_rel).unwrap();
        verify_open_file_security(&f, &p, OwnershipPolicy::private_owner_only()).unwrap();

        fs::set_permissions(&file_path, fs::Permissions::from_mode(0o644)).unwrap();
        let (p, f) = open_confined_file(root, &file_rel).unwrap();
        assert!(matches!(
            verify_open_file_security(&f, &p, OwnershipPolicy::private_owner_only()),
            Err(SafeFsError::InsecurePermissions { .. })
        ));
        verify_open_file_security(&f, &p, OwnershipPolicy::owner_writable_only()).unwrap();

        fs::set_permissions(&file_path, fs::Permissions::from_mode(0o666)).unwrap();
        let (p, f) = open_confined_file(root, &file_rel).unwrap();
        assert!(matches!(
            verify_open_file_security(&f, &p, OwnershipPolicy::owner_writable_only()),
            Err(SafeFsError::InsecurePermissions { .. })
        ));

        // Symlink leaf rejection.
        let outside = tempfile::NamedTempFile::new().unwrap();
        fs::write(outside.path(), b"secret").unwrap();
        symlink(outside.path(), root.join("nested/cache/link.bin")).unwrap();
        let link_rel = SafeRelPath::parse("nested/cache/link.bin").unwrap();
        assert!(matches!(
            open_confined_file(root, &link_rel),
            Err(SafeFsError::SymlinkOrEscape { .. })
        ));

        // Symlink intermediate directory rejection.
        let outside_dir = tempfile::tempdir().unwrap();
        fs::write(outside_dir.path().join("x.bin"), b"secret").unwrap();
        symlink(outside_dir.path(), root.join("nested/escape_dir")).unwrap();
        let dir_link_rel = SafeRelPath::parse("nested/escape_dir/x.bin").unwrap();
        assert!(matches!(
            open_confined_file(root, &dir_link_rel),
            Err(SafeFsError::SymlinkOrEscape { .. })
        ));
    }
}

#[test]
fn runtime_store_verifies_sha_soname_sdk_completeness_and_gc() {
    let inputs = AbiHashInputs {
        rustc_version: "rustc 1.98.1".to_owned(),
        std_svh: "deadbeef01234567".to_owned(),
        target_triple: TargetTriple::host(),
        panic_mode: "unwind".to_owned(),
        sdk_lockfile_sha256: "a".repeat(64),
    };
    let abi_hash = inputs.compute_abi_hash();
    assert_eq!(abi_hash.len(), 16);

    let std_elf = craft_minimal_elf64_with_soname("libstd-test.so");
    let sdk_elf = craft_minimal_elf64_with_soname("libcordis_sdk_test.so");
    assert_eq!(read_elf_soname(&std_elf).as_deref(), Some("libstd-test.so"));
    assert!(verify_elf_soname(&std_elf, "libstd-test.so", Path::new("libstd-test.so")).is_ok());
    assert!(matches!(
        verify_elf_soname(&std_elf, "libstd-wrong.so", Path::new("libstd-test.so")),
        Err(RuntimeStoreError::SonameMismatch { .. })
    ));

    let mut archive = RuntimeArchive::new(&abi_hash).unwrap();
    archive
        .add_file(
            SafeRelPath::parse_single_filename("libstd-test.so").unwrap(),
            std_elf.clone(),
        )
        .unwrap()
        .add_file(
            SafeRelPath::parse_single_filename("libcordis_sdk_test.so").unwrap(),
            sdk_elf,
        )
        .unwrap();
    let (archive_bytes, bundle_sha) = archive.encode().unwrap();

    // Put archive in a confined local mirror.
    let mirror_dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(mirror_dir.path().join("runtimes")).unwrap();
    let archive_path = mirror_dir.path().join("runtimes/rt.cordisrt");
    fs::write(&archive_path, &archive_bytes).unwrap();

    let store_dir = tempfile::tempdir().unwrap();
    let fetcher = Arc::new(LocalMirrorFetcher::new(mirror_dir.path()));
    let store = RuntimeStore::new(store_dir.path()).with_fetcher(fetcher);

    let deps_std_only = RuntimeDeps {
        abi_hash: abi_hash.clone(),
        bundle_sha256: bundle_sha.clone(),
        soname: "libstd-test.so".to_owned(),
        filename: SafeRelPath::parse_single_filename("libstd-test.so").unwrap(),
        sdk_soname: None,
        sdk_filename: None,
        url: Some("file://runtimes/rt.cordisrt".to_owned()),
    };
    let deps_with_sdk = RuntimeDeps {
        sdk_soname: Some("libcordis_sdk_test.so".to_owned()),
        sdk_filename: Some(SafeRelPath::parse_single_filename("libcordis_sdk_test.so").unwrap()),
        ..deps_std_only.clone()
    };
    assert_ne!(deps_std_only.cache_key(), deps_with_sdk.cache_key());

    // Fetch & install via LocalMirrorFetcher.
    let installed_dir = store.ensure_runtime(&deps_with_sdk).unwrap();
    assert!(installed_dir.join("libstd-test.so").is_file());
    assert!(installed_dir.join("libcordis_sdk_test.so").is_file());
    assert!(store.is_installed_complete(&deps_with_sdk).unwrap());

    // Wrong expected sdk_soname must fail integrity verification.
    let bad_sdk_soname = RuntimeDeps {
        sdk_soname: Some("libcordis_sdk_wrong.so".to_owned()),
        ..deps_with_sdk.clone()
    };
    assert!(matches!(
        store.is_installed_complete(&bad_sdk_soname),
        Err(RuntimeStoreError::SonameMismatch { .. })
    ));

    // SdkMetaManifest host validation.
    let sdk_meta = SdkMetaManifest {
        host_triple: TargetTriple::host(),
        target_triple: TargetTriple::host(),
        abi_hash: abi_hash.clone(),
        bundle_sha256: bundle_sha.clone(),
        rustc_version: "rustc 1.98.1".to_owned(),
        std_soname: "libstd-test.so".to_owned(),
        sdk_soname: Some("libcordis_sdk_test.so".to_owned()),
        sdk_import_lib: None,
        crates: Vec::new(),
    };
    assert!(sdk_meta.validate_for_host(&TargetTriple::host()).is_ok());

    // GC preserves referenced entry and removes unreferenced entry.
    let mut keep = HashSet::new();
    keep.insert(bundle_sha.as_hex().to_owned());
    let report = store.gc(&keep).unwrap();
    assert_eq!(report.preserved.len(), 1);
    assert!(report.removed.is_empty());

    let report2 = store.gc(&HashSet::new()).unwrap();
    assert!(report2.preserved.is_empty());
    assert_eq!(report2.removed.len(), 1);
    assert!(report2.reclaimed_bytes > 0);
}

#[test]
fn local_mirror_and_url_policy_enforce_ssrf_and_confinement() {
    let mirror = tempfile::tempdir().unwrap();
    let outside = tempfile::NamedTempFile::new().unwrap();
    fs::write(outside.path(), b"outside-secret").unwrap();

    let fetcher = LocalMirrorFetcher::new(mirror.path());
    assert!(matches!(
        fetcher.fetch("https://example.com/rt.bin", 1024),
        Err(FetchError::UnsupportedScheme { .. })
    ));
    let outside_url = format!("file://{}", outside.path().display());
    assert!(matches!(
        fetcher.fetch(&outside_url, 1024),
        Err(FetchError::Denied { .. })
    ));
    assert!(matches!(
        fetcher.fetch("file://../escape.bin", 1024),
        Err(FetchError::Denied { .. })
    ));

    // PublicIpOnlyPolicy rejects private/loopback/CGNAT/link-local/IPv4-mapped IPv6.
    for ip in [
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
        IpAddr::V4(Ipv4Addr::new(172, 16, 0, 1)),
        IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1)),
        IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1)),
        IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)),
        IpAddr::V6(Ipv6Addr::LOCALHOST),
        IpAddr::V6("fc00::1".parse().unwrap()),
        IpAddr::V6("fe80::1".parse().unwrap()),
        IpAddr::V4(Ipv4Addr::new(0, 1, 2, 3)),
        IpAddr::V4(Ipv4Addr::new(192, 0, 0, 1)),
        IpAddr::V6("::ffff:127.0.0.1".parse().unwrap()),
        IpAddr::V6("::ffff:10.0.0.1".parse().unwrap()),
        IpAddr::V6("fec0::1".parse().unwrap()),
        IpAddr::V6("100::1".parse().unwrap()),
        IpAddr::V6("64:ff9b:1::1".parse().unwrap()),
        IpAddr::V6("64:ff9b::169.254.169.254".parse().unwrap()),
        IpAddr::V6("2002:a9fe:a9fe::".parse().unwrap()),
        IpAddr::V6("2001::1".parse().unwrap()),
        IpAddr::V6("::169.254.169.254".parse().unwrap()),
        IpAddr::V6("2001:db8::1".parse().unwrap()),
        IpAddr::V6("::ffff:0:127.0.0.1".parse().unwrap()),
        IpAddr::V6("2001:2::1".parse().unwrap()),
        IpAddr::V6("2001:10::1".parse().unwrap()),
        IpAddr::V6("2001:20::1".parse().unwrap()),
        IpAddr::V6("3fff::1".parse().unwrap()),
        IpAddr::V6("5f00::1".parse().unwrap()),
    ] {
        assert!(is_non_public_ip(ip), "expected {ip} to be non-public");
        assert!(
            PublicIpOnlyPolicy
                .check_connect("example.test", 443, true, &[SocketAddr::new(ip, 443)])
                .is_err()
        );
    }
    let public_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)), 443);
    assert!(
        PublicIpOnlyPolicy
            .check_connect("example.com", 443, true, &[public_addr])
            .is_ok()
    );
    assert!(
        DenyAllUrlPolicy
            .check_connect("example.com", 443, true, &[public_addr])
            .is_err()
    );
}

#[cfg(feature = "http-fetch")]
mod http_fetch_tests {
    use std::io::{Read as _, Write as _};
    use std::net::{SocketAddr, TcpListener};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;

    use cordis_bundle::{
        FetchError, HttpRuntimeFetcher, PublicIpOnlyPolicy, RuntimeFetcher, UrlAccessPolicy,
    };

    struct CountingLoopbackPolicy(Arc<AtomicUsize>);

    impl UrlAccessPolicy for CountingLoopbackPolicy {
        fn check_connect(
            &self,
            _host: &str,
            _port: u16,
            is_https: bool,
            addrs: &[SocketAddr],
        ) -> Result<(), FetchError> {
            assert!(!is_https, "test server uses plaintext http://");
            self.0.fetch_add(1, Ordering::SeqCst);
            if addrs.iter().all(|a| a.ip().is_loopback()) {
                Ok(())
            } else {
                Err(FetchError::Denied {
                    url: "non-loopback".to_owned(),
                    reason: "test policy allows loopback only".to_owned(),
                })
            }
        }
    }

    #[test]
    fn http_fetcher_enforces_ssrf_policy_redirects_chunked_and_size_cap() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let server = thread::spawn(move || {
            for _ in 0..5 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut req_buf = [0u8; 1024];
                let n = stream.read(&mut req_buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&req_buf[..n]);
                if req.starts_with("GET /redirect ") {
                    let resp = "HTTP/1.1 302 Found\r\nLocation: /sub/.././chunked\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = stream.write_all(resp.as_bytes());
                } else if req.starts_with("GET /chunked ") {
                    let resp = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n";
                    let _ = stream.write_all(resp.as_bytes());
                } else if req.starts_with("GET /big ") {
                    let body = vec![b'x'; 64];
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(head.as_bytes());
                    let _ = stream.write_all(&body);
                } else if req.starts_with("GET /bad-chunk-line ") {
                    let long_ext = "a".repeat(5000);
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n5;{long_ext}\r\nhello\r\n0\r\n\r\n"
                    );
                    let _ = stream.write_all(resp.as_bytes());
                } else if req.starts_with("GET /bad-chunk-crlf ") {
                    let resp = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n5\r\nhelloXX0\r\n\r\n";
                    let _ = stream.write_all(resp.as_bytes());
                }
            }
        });

        // 1. PublicIpOnlyPolicy blocks loopback BEFORE connecting.
        let strict_fetcher =
            HttpRuntimeFetcher::new(Arc::new(PublicIpOnlyPolicy)).allow_insecure_http(true);
        assert!(matches!(
            strict_fetcher.fetch(&format!("http://{addr}/chunked"), 1024),
            Err(FetchError::Denied { .. })
        ));

        // 2. Redirect + chunked transfer-encoding invokes UrlAccessPolicy on every hop (2 hops).
        let checks = Arc::new(AtomicUsize::new(0));
        let fetcher = HttpRuntimeFetcher::new(Arc::new(CountingLoopbackPolicy(checks.clone())))
            .allow_insecure_http(true);
        let body = fetcher
            .fetch(&format!("http://{addr}/redirect"), 1024)
            .unwrap();
        assert_eq!(body, b"hello world");
        assert_eq!(checks.load(Ordering::SeqCst), 2);

        // 3. Size cap rejects oversized response fail-closed.
        let err = fetcher
            .fetch(&format!("http://{addr}/big"), 32)
            .unwrap_err();
        assert!(matches!(err, FetchError::TooLarge { max_bytes: 32, .. }));

        // 4. Oversized chunk header line (> 4096 bytes) fails closed with InvalidData.
        let err = fetcher
            .fetch(&format!("http://{addr}/bad-chunk-line"), 1024)
            .unwrap_err();
        assert!(
            matches!(err, FetchError::Io { ref source, .. } if source.kind() == std::io::ErrorKind::InvalidData),
            "expected InvalidData for oversized chunk header line, got {err:?}"
        );

        // 5. Malformed chunk payload terminator (!= CRLF) fails closed with InvalidData.
        let err = fetcher
            .fetch(&format!("http://{addr}/bad-chunk-crlf"), 1024)
            .unwrap_err();
        assert!(
            matches!(err, FetchError::Io { ref source, .. } if source.kind() == std::io::ErrorKind::InvalidData),
            "expected InvalidData for bad chunk CRLF, got {err:?}"
        );

        server.join().unwrap();
    }
}

#[cfg(unix)]
#[test]
fn runtime_store_gc_does_not_traverse_or_delete_symlinked_abi_dir() {
    use std::os::unix::fs::symlink;

    let store_dir = tempfile::tempdir().unwrap();
    let outside_dir = tempfile::tempdir().unwrap();
    let outside_bundle = outside_dir
        .path()
        .join("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
    fs::create_dir_all(&outside_bundle).unwrap();
    let sentinel = outside_bundle.join("precious.txt");
    fs::write(&sentinel, b"do-not-delete").unwrap();

    let runtimes_root = store_dir.path().join("runtimes");
    fs::create_dir_all(&runtimes_root).unwrap();
    symlink(outside_dir.path(), runtimes_root.join("symlinked_abi")).unwrap();

    let store = RuntimeStore::new(store_dir.path());
    let report = store.gc(&HashSet::new()).unwrap();
    assert!(report.removed.is_empty(), "gc must skip symlinked ABI dirs");
    assert_eq!(report.reclaimed_bytes, 0);
    assert!(
        sentinel.is_file(),
        "gc must never traverse into or delete files inside a symlinked ABI directory"
    );
    assert_eq!(fs::read(&sentinel).unwrap(), b"do-not-delete");

    // Incomplete installed directories (missing declared filename or sdk_filename) return Ok(false).
    let deps = RuntimeDeps {
        abi_hash: "0123456789abcdef".to_owned(),
        soname: "libstd-test.dylib".to_owned(),
        filename: SafeRelPath::parse_single_filename("libstd-test.dylib").unwrap(),
        sdk_soname: Some("libcordis_sdk.dylib".to_owned()),
        sdk_filename: Some(SafeRelPath::parse_single_filename("libcordis_sdk.dylib").unwrap()),
        bundle_sha256: valid_sha(),
        url: None,
    };
    let rt_dir = store.runtime_dir(&deps.abi_hash, &deps.bundle_sha256);
    assert!(!store.is_installed_complete(&deps).unwrap());
    fs::create_dir_all(rt_dir.parent().unwrap()).unwrap();
    symlink(outside_dir.path(), &rt_dir).unwrap();
    assert!(store.is_installed_complete(&deps).is_err());
    fs::remove_file(&rt_dir).unwrap();
    fs::create_dir_all(&rt_dir).unwrap();
    assert!(!store.is_installed_complete(&deps).unwrap());
    fs::write(rt_dir.join("libstd-test.dylib"), b"FAKE_MACH_O").unwrap();
    assert!(!store.is_installed_complete(&deps).unwrap());
    symlink(&sentinel, rt_dir.join("libcordis_sdk.dylib")).unwrap();
    assert!(store.is_installed_complete(&deps).is_err());
    fs::remove_file(rt_dir.join("libcordis_sdk.dylib")).unwrap();
    fs::write(rt_dir.join("libcordis_sdk.dylib"), b"FAKE_MACH_O").unwrap();
    assert!(store.is_installed_complete(&deps).unwrap());

    // Archive missing declared filename must fail `verify_staged_dir` during `install_verified_bytes`.
    let mut bad_arch = cordis_bundle::RuntimeArchive::new("0123456789abcdef").unwrap();
    bad_arch
        .add_file(
            SafeRelPath::parse_single_filename("unrelated.dylib").unwrap(),
            b"FAKE".to_vec(),
        )
        .unwrap();
    let (bad_arch_bytes, bad_sha) = bad_arch.encode().unwrap();
    let bad_deps = RuntimeDeps {
        bundle_sha256: bad_sha,
        ..deps.clone()
    };
    assert!(matches!(
        store.install_verified_bytes(&bad_deps, &bad_arch_bytes),
        Err(cordis_bundle::RuntimeStoreError::InvalidArchive(_))
    ));

    assert!(cordis_bundle::RuntimeArchive::decode(b"CORDISRT\x01\x01\x00\x00\x00{").is_err());
    let mut bad_manifest = cordis_bundle::BundleManifest {
        bundle_schema: 1,
        plugin_id: "Invalid_Upper".to_owned(),
        version: "0.1.0".to_owned(),
        host_compat: cordis_bundle::HostCompatReq::parse(">=0.1.0").unwrap(),
        permissions: Default::default(),
        locales: None,
        artifacts: vec![],
        extensions: Default::default(),
    };
    assert!(bad_manifest.validate().is_err());
    bad_manifest.plugin_id = "org.example.valid".to_owned();
    bad_manifest
        .permissions
        .defines
        .push(cordis_permissions_contract::PermissionDefinition {
            name: "fs:squatted".to_owned(),
            level: Default::default(),
            description: Default::default(),
        });
    assert!(bad_manifest.validate().is_err());

    let confined_rt = cordis_bundle::ConfinedDir::open_root(&rt_dir).unwrap();
    let (_, opened) = confined_rt
        .open_file(&SafeRelPath::parse_single_filename("libstd-test.dylib").unwrap())
        .unwrap();
    use std::os::fd::AsRawFd as _;
    assert_eq!(
        unsafe { libc::fcntl(opened.as_raw_fd(), libc::F_GETFL) } & libc::O_NONBLOCK,
        0
    );

    let ro_parent = store_dir.path().join("ro_parent");
    fs::create_dir_all(&ro_parent).unwrap();
    use std::os::unix::fs::PermissionsExt as _;
    fs::set_permissions(&ro_parent, fs::Permissions::from_mode(0o500)).unwrap();
    let ro_res = cordis_bundle::safe_fs::ensure_private_dir(&ro_parent.join("child"));
    let ro_atomic =
        cordis_bundle::safe_fs::write_file_atomic(&ro_parent.join("a.json"), b"x", 0o600);
    fs::set_permissions(rt_dir.parent().unwrap(), fs::Permissions::from_mode(0o000)).unwrap();
    let unreadable_rt = store.is_installed_complete(&deps);
    let _ = fs::set_permissions(rt_dir.parent().unwrap(), fs::Permissions::from_mode(0o700));
    let _ = fs::set_permissions(&ro_parent, fs::Permissions::from_mode(0o700));
    if unsafe { libc::geteuid() } != 0 {
        assert_eq!(
            ro_res.unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );
        assert!(matches!(
            ro_atomic,
            Err(cordis_bundle::SafeFsError::Io { ref source, .. })
                if source.kind() == std::io::ErrorKind::PermissionDenied
        ));
        assert!(matches!(
            unreadable_rt,
            Err(cordis_bundle::RuntimeStoreError::SafeFs(
                cordis_bundle::SafeFsError::Io { .. }
            ))
        ));
    }
    assert!(matches!(
        cordis_bundle::safe_fs::ensure_parent_dirs_nofollow(&sentinel.join("under_file.txt")),
        Err(cordis_bundle::SafeFsError::NotDirectory { .. })
    ));
    let bare = std::path::Path::new("Cargo.toml");
    assert!(
        !cordis_bundle::safe_fs::read_confined_target_bounded(bare, bare, 65536)
            .expect("bare Cargo.toml")
            .is_empty()
    );
    let top_regular = store_dir.path().join("runtimes").join("non_dir_sentinel");
    let abi_regular = rt_dir.parent().unwrap().join("non_dir_sentinel");
    fs::write(&top_regular, b"sentinel").unwrap();
    fs::write(&abi_regular, b"sentinel").unwrap();
    let keep_refs = std::collections::HashSet::from([deps.bundle_sha256.as_hex().to_owned()]);
    let gc_keep = store
        .gc(&keep_refs)
        .expect("gc skips non-directory regular files");
    assert_eq!(gc_keep.preserved.len(), 1);
    assert!(top_regular.is_file() && abi_regular.is_file());
    let _ = fs::remove_file(&top_regular);
    let _ = fs::remove_file(&abi_regular);
}
