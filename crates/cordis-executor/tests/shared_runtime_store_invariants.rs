//! Shared `RuntimeStore` and `PreloadedRuntime` invariants:
//! - Non-circular `abi_hash` (16-hex build-input hash) + `bundle_sha256` (64-hex archive content hash)
//!   and `(host_triple, target_triple)`-keyed `sdk-meta/manifest.json` metadata.
//! - `RuntimeStore` auto-fetch (`file://` local mirror), strict SHA-256 verification
//!   (rejecting tampered bytes before store commit), and `RuntimeStore::gc` reclaiming
//!   unreferenced runtime directories while preserving active/referenced hashes.
//! - Tampered/non-ELF disk artifacts fail closed during `verify_elf_soname_on_disk` preload.
//! - Dual-hash runtime coexistence: two native Stabby plugins loaded against two
//!   distinct `(abi_hash, bundle_sha256)` runtime entries (`RTLD_NOW | RTLD_LOCAL`
//!   preload with `DT_SONAME` verification on Linux) coexisting in one Host process
//!   and exchanging `AbiBytes` RPC cleanly.

#[path = "../../../tests/support/harness.rs"]
mod harness;
use harness::cordis_test;

use std::collections::HashSet;
use std::env::consts::{DLL_PREFIX, DLL_SUFFIX};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, OnceLock};

use cordis_bundle::{SafeRelPath, Sha256Digest, TargetTriple};
use cordis_core::{Context as CoreContext, FiberState};
use cordis_executor::{
    AbiHashInputs, NativeAbiTable, NativeUnloadPolicy, RuntimeArchive, RuntimeDeps, RuntimeStore,
    RuntimeStoreError, SdkMetaCrateEntry, SdkMetaManifest, StabbyExecutor, StabbyLoadOptions,
    install_native_bridge,
};
use serde_json::json;
use stabby_interop_contract::ConsumerReport;

fn build_fixture(dir_name: &str, crate_stem: &str) -> PathBuf {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures")
        .join(dir_name)
        .join("Cargo.toml");
    let target_root = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .or_else(|| option_env!("CARGO_TARGET_TMPDIR").map(PathBuf::from))
        .unwrap_or_else(|| {
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("fixtures")
                .join(dir_name)
                .join("target")
        });
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let status = Command::new(cargo)
        .args(["build", "--offline", "--locked", "--manifest-path"])
        .arg(&manifest)
        .arg("--target-dir")
        .arg(&target_root)
        .status()
        .expect("failed to invoke cargo build for fixture");
    assert!(status.success(), "building fixture `{dir_name}` failed");

    let mut target_dir = target_root;
    if let Some(build_target) = std::env::var_os("CARGO_BUILD_TARGET")
        && !build_target.is_empty()
    {
        target_dir.push(build_target);
    }
    target_dir.push("debug");
    let lib_name = format!("{DLL_PREFIX}{crate_stem}{DLL_SUFFIX}");
    let path = target_dir.join(lib_name);
    assert!(path.exists(), "expected cdylib at {}", path.display());
    path
}

fn provider_so_path() -> PathBuf {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| build_fixture("stabby-provider-fixture", "stabby_provider_fixture"))
        .clone()
}

fn consumer_so_path() -> PathBuf {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| build_fixture("stabby-consumer-fixture", "stabby_consumer_fixture"))
        .clone()
}

/// Locates the host toolchain's real shared `libstd-*.so`/`.dylib`/`.dll` via `rustc --print target-libdir`.
fn find_host_libstd() -> PathBuf {
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let out = Command::new(rustc)
        .args(["--print", "target-libdir"])
        .output()
        .expect("invoke rustc --print target-libdir");
    assert!(out.status.success(), "rustc --print target-libdir failed");
    let libdir = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
    for entry in fs::read_dir(&libdir).expect("read target-libdir") {
        let path = entry.expect("dir entry").path();
        if let Some(name) = path.file_name().and_then(|s| s.to_str())
            && name.starts_with(&format!("{DLL_PREFIX}std-"))
            && name.ends_with(DLL_SUFFIX)
        {
            return path;
        }
    }
    panic!("could not locate shared libstd in {}", libdir.display());
}

#[test]
fn non_circular_abi_hash_and_sdk_meta_archive_roundtrip() {
    let _fd_guard =
        harness::FdLeakGuard::capture("non_circular_abi_hash_and_sdk_meta_archive_roundtrip");
    let inputs_a = AbiHashInputs {
        rustc_version: "rustc 1.98.1 (test-a)".to_owned(),
        std_svh: "1122334455667788".to_owned(),
        target_triple: TargetTriple::parse("x86_64-unknown-linux-gnu").unwrap(),
        panic_mode: "unwind".to_owned(),
        sdk_lockfile_sha256: "a".repeat(64),
    };
    let inputs_b = AbiHashInputs {
        std_svh: "8877665544332211".to_owned(),
        ..inputs_a.clone()
    };

    let abi_a = inputs_a.compute_abi_hash();
    let abi_b = inputs_b.compute_abi_hash();
    assert_eq!(abi_a.len(), 16);
    assert_eq!(abi_b.len(), 16);
    assert_ne!(abi_a, abi_b);
    assert_eq!(abi_a, inputs_a.compute_abi_hash());

    let mut archive = RuntimeArchive::new(&abi_a).expect("new archive");
    archive
        .add_file(
            SafeRelPath::parse("libstd-1122334455667788.so").unwrap(),
            b"std-bytes".to_vec(),
        )
        .unwrap();
    archive
        .add_file(
            SafeRelPath::parse(&format!("libcordis_plugin_sdk-{abi_a}.so")).unwrap(),
            b"sdk-bytes".to_vec(),
        )
        .unwrap();
    let (archive_bytes, bundle_sha256) = archive.encode().expect("encode archive");
    assert_eq!(bundle_sha256.as_hex().len(), 64);
    assert_eq!(
        bundle_sha256.as_hex(),
        Sha256Digest::from_bytes(&archive_bytes).as_hex()
    );

    let dev_meta = SdkMetaManifest {
        host_triple: TargetTriple::parse("x86_64-unknown-linux-gnu").unwrap(),
        target_triple: TargetTriple::parse("x86_64-unknown-linux-gnu").unwrap(),
        abi_hash: abi_a.clone(),
        bundle_sha256: bundle_sha256.clone(),
        rustc_version: inputs_a.rustc_version.clone(),
        std_soname: "libstd-1122334455667788.so".to_owned(),
        sdk_soname: Some(format!("libcordis_plugin_sdk-{abi_a}.so")),
        sdk_import_lib: Some(
            SafeRelPath::parse(&format!("cordis_plugin_sdk_{abi_a}.dll.lib")).unwrap(),
        ),
        crates: vec![
            SdkMetaCrateEntry {
                crate_name: "cordis_plugin_sdk".to_owned(),
                kind: "dylib".to_owned(),
                version: "0.6.1".to_owned(),
                features: vec!["shared-runtime".to_owned()],
                artifact_filename: SafeRelPath::parse(&format!("libcordis_plugin_sdk-{abi_a}.so"))
                    .unwrap(),
            },
            SdkMetaCrateEntry {
                crate_name: "cordis_plugin_macros".to_owned(),
                kind: "proc-macro".to_owned(),
                version: "0.6.1".to_owned(),
                features: vec![],
                artifact_filename: SafeRelPath::parse("libcordis_plugin_macros-abcd.so").unwrap(),
            },
        ],
    };
    assert_eq!(
        dev_meta.dev_archive_rel_dir(),
        PathBuf::from("sdk-meta/x86_64-unknown-linux-gnu__x86_64-unknown-linux-gnu")
    );

    let decoded = RuntimeArchive::decode(&archive_bytes).expect("decode archive");
    assert_eq!(decoded.abi_hash(), abi_a);
    assert_eq!(decoded.files().len(), 2);
}

#[test]
fn runtime_deps_auto_fetch_sha256_verification_soname_tamper_rejection_and_gc() {
    let _fd_guard = harness::FdLeakGuard::capture(
        "runtime_deps_auto_fetch_sha256_verification_soname_tamper_rejection_and_gc",
    );
    let tmp = tempfile::tempdir().expect("tempdir");
    let mirror = tmp.path().join("mirror");
    fs::create_dir_all(&mirror).unwrap();
    let store = RuntimeStore::new(tmp.path().join("store")).with_fetcher(Arc::new(
        cordis_bundle::fetcher::LocalMirrorFetcher::new(&mirror),
    ));

    let abi_a = "aaaa1111aaaa1111";
    let abi_b = "bbbb2222bbbb2222";

    let mut arch_a = RuntimeArchive::new(abi_a).unwrap();
    arch_a
        .add_file(
            SafeRelPath::parse("libstd-a.so").unwrap(),
            b"runtime-a-libstd-payload".to_vec(),
        )
        .unwrap();
    arch_a
        .add_file(
            SafeRelPath::parse(&format!("libcordis_plugin_sdk-{abi_a}.so")).unwrap(),
            b"runtime-a-sdk-payload".to_vec(),
        )
        .unwrap();
    let (bytes_a, sha_a) = arch_a.encode().unwrap();
    let mirror_a = mirror.join("rt_a.cordisrt");
    fs::write(&mirror_a, &bytes_a).unwrap();

    let mut arch_b = RuntimeArchive::new(abi_b).unwrap();
    arch_b
        .add_file(
            SafeRelPath::parse("libstd-b.so").unwrap(),
            b"runtime-b-libstd-payload".to_vec(),
        )
        .unwrap();
    let (bytes_b, sha_b) = arch_b.encode().unwrap();
    let mirror_b = mirror.join("rt_b.cordisrt");
    fs::write(&mirror_b, &bytes_b).unwrap();

    let deps_a = RuntimeDeps {
        abi_hash: abi_a.to_owned(),
        bundle_sha256: sha_a.clone(),
        soname: "libstd-a.so".to_owned(),
        filename: SafeRelPath::parse("libstd-a.so").unwrap(),
        sdk_soname: Some(format!("libcordis_plugin_sdk-{abi_a}.so")),
        sdk_filename: Some(
            SafeRelPath::parse(&format!("libcordis_plugin_sdk-{abi_a}.so")).unwrap(),
        ),
        url: Some(format!("file://{}", mirror_a.display())),
    };
    let deps_b = RuntimeDeps {
        abi_hash: abi_b.to_owned(),
        bundle_sha256: sha_b.clone(),
        soname: "libstd-b.so".to_owned(),
        filename: SafeRelPath::parse("libstd-b.so").unwrap(),
        sdk_soname: None,
        sdk_filename: None,
        url: Some(format!("file://{}", mirror_b.display())),
    };

    // Tampered archive MUST be rejected before atomic commit into store.
    let tampered_mirror = mirror.join("tampered.cordisrt");
    let mut bad_bytes = bytes_a.clone();
    *bad_bytes.last_mut().unwrap() ^= 0xff;
    fs::write(&tampered_mirror, &bad_bytes).unwrap();
    let mut bad_deps = deps_a.clone();
    bad_deps.url = Some(format!("file://{}", tampered_mirror.display()));
    let err = store
        .ensure_runtime(&bad_deps)
        .expect_err("tampered bytes must fail SHA-256 verification");
    assert!(
        matches!(
            err,
            RuntimeStoreError::Bundle(
                cordis_bundle::runtime_store::RuntimeStoreError::Sha256Mismatch { .. }
            )
        ),
        "unexpected err: {err:?}"
    );
    assert!(!store.runtime_dir(abi_a, &sha_a).exists());

    // Valid auto-fetch installs both archives into `<store>/runtimes/<abi_hash>/<bundle_sha256>/`.
    let dir_a = store.ensure_runtime(&deps_a).expect("auto-fetch A");
    let dir_b = store.ensure_runtime(&deps_b).expect("auto-fetch B");
    assert_eq!(dir_a, store.runtime_dir(abi_a, &sha_a));
    assert_eq!(dir_b, store.runtime_dir(abi_b, &sha_b));
    assert!(dir_a.join("libstd-a.so").is_file());
    assert!(
        dir_a
            .join(format!("libcordis_plugin_sdk-{abi_a}.so"))
            .is_file()
    );
    assert!(dir_b.join("libstd-b.so").is_file());

    // Non-ELF / corrupted library payload installed in store fails closed on `preload`.
    assert!(
        store.preload(&deps_b).is_err(),
        "non-ELF fake payload must fail closed on preload"
    );

    // GC keeping only A reclaims B while preserving A.
    let mut referenced = HashSet::new();
    referenced.insert(sha_a.as_hex().to_owned());
    let gc = store.gc(&referenced).expect("gc");
    assert_eq!(gc.preserved, vec![format!("{abi_a}/{}", sha_a.as_hex())]);
    assert_eq!(gc.removed, vec![format!("{abi_b}/{}", sha_b.as_hex())]);
    assert!(gc.reclaimed_bytes > 0);
    assert!(dir_a.is_dir());
    assert!(!dir_b.exists());
}

cordis_test!(
    timeout_ms = 180_000,
    async fn dual_hash_runtime_coexistence_and_cross_plugin_abi_owned_bytes_rpc() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mirror = tmp.path().join("mirror");
        fs::create_dir_all(&mirror).unwrap();
        let store = RuntimeStore::new(tmp.path().join("store")).with_fetcher(Arc::new(
            cordis_bundle::fetcher::LocalMirrorFetcher::new(&mirror),
        ));

        // Package two distinct hash-addressed runtime archives backed by the real host libstd.
        let host_libstd_path = find_host_libstd();
        let libstd_filename = host_libstd_path
            .file_name()
            .expect("libstd filename")
            .to_string_lossy()
            .into_owned();
        let libstd_bytes = fs::read(&host_libstd_path).expect("read host libstd");

        #[cfg(target_os = "linux")]
        let expected_soname = cordis_bundle::runtime_store::read_elf_soname(&libstd_bytes)
            .unwrap_or_else(|| libstd_filename.clone());
        #[cfg(not(target_os = "linux"))]
        let expected_soname = libstd_filename.clone();

        let abi_a = AbiHashInputs {
            rustc_version: "rustc 1.98.1".to_owned(),
            std_svh: "hash-a".to_owned(),
            target_triple: TargetTriple::host(),
            panic_mode: "unwind".to_owned(),
            sdk_lockfile_sha256: "1".repeat(64),
        }
        .compute_abi_hash();
        let abi_b = AbiHashInputs {
            rustc_version: "rustc 1.98.1".to_owned(),
            std_svh: "hash-b".to_owned(),
            target_triple: TargetTriple::host(),
            panic_mode: "unwind".to_owned(),
            sdk_lockfile_sha256: "2".repeat(64),
        }
        .compute_abi_hash();
        assert_ne!(abi_a, abi_b);

        let mut arch_a = RuntimeArchive::new(&abi_a).unwrap();
        arch_a
            .add_file(
                SafeRelPath::parse(&libstd_filename).unwrap(),
                libstd_bytes.clone(),
            )
            .unwrap();
        arch_a
            .add_file(
                SafeRelPath::parse("metadata.json").unwrap(),
                br#"{"runtime":"A"}"#.to_vec(),
            )
            .unwrap();
        let (bytes_a, sha_a) = arch_a.encode().unwrap();
        let url_a = mirror.join("rt_a.cordisrt");
        fs::write(&url_a, &bytes_a).unwrap();

        let mut arch_b = RuntimeArchive::new(&abi_b).unwrap();
        arch_b
            .add_file(SafeRelPath::parse(&libstd_filename).unwrap(), libstd_bytes)
            .unwrap();
        arch_b
            .add_file(
                SafeRelPath::parse("metadata.json").unwrap(),
                br#"{"runtime":"B"}"#.to_vec(),
            )
            .unwrap();
        let (bytes_b, sha_b) = arch_b.encode().unwrap();
        let url_b = mirror.join("rt_b.cordisrt");
        fs::write(&url_b, &bytes_b).unwrap();
        assert_ne!(sha_a, sha_b);

        let deps_a = RuntimeDeps {
            abi_hash: abi_a.clone(),
            bundle_sha256: sha_a.clone(),
            soname: expected_soname.clone(),
            filename: SafeRelPath::parse(&libstd_filename).unwrap(),
            sdk_soname: None,
            sdk_filename: None,
            url: Some(format!("file://{}", url_a.display())),
        };
        let deps_b = RuntimeDeps {
            abi_hash: abi_b.clone(),
            bundle_sha256: sha_b.clone(),
            soname: expected_soname,
            filename: SafeRelPath::parse(&libstd_filename).unwrap(),
            sdk_soname: None,
            sdk_filename: None,
            url: Some(format!("file://{}", url_b.display())),
        };

        // Preload BOTH distinct runtimes via RTLD_NOW | RTLD_LOCAL (Linux) / platform loader.
        let preloaded_a = store.preload(&deps_a).expect("preload runtime A");
        let preloaded_b = store.preload(&deps_b).expect("preload runtime B");
        assert_ne!(preloaded_a.abi_hash(), preloaded_b.abi_hash());
        assert_ne!(preloaded_a.bundle_sha256(), preloaded_b.bundle_sha256());

        let shared_abi_table = Arc::new(NativeAbiTable::new());
        let mk_auth = |id: &str| {
            let grant = cordis_permissions::PermissionGrant::compile(
                id,
                &cordis_permissions::PermissionEntitlements::default(),
                None,
                &cordis_permissions::PermissionPolicyConfig {
                    preset: cordis_permissions::PermissionPreset::Standard,
                    ..Default::default()
                },
                None,
            )
            .expect("compile standard test authority");
            Arc::new(cordis_permissions::PluginAuthority::from_grant(grant))
        };
        let provider_exec = Arc::new(
            StabbyExecutor::load(
                provider_so_path(),
                StabbyLoadOptions::new()
                    .with_unload_policy(NativeUnloadPolicy::RetainMapping)
                    .with_preloaded_runtime(Arc::clone(&preloaded_a)),
            )
            .expect("load provider cdylib with runtime A")
            .with_native_abi_table(Arc::clone(&shared_abi_table))
            .with_authority(mk_auth("runtime.provider")),
        );
        let consumer_exec = Arc::new(
            StabbyExecutor::load(
                consumer_so_path(),
                StabbyLoadOptions::new()
                    .with_unload_policy(NativeUnloadPolicy::RetainMapping)
                    .with_preloaded_runtime(Arc::clone(&preloaded_b)),
            )
            .expect("load consumer cdylib with runtime B")
            .with_native_abi_table(shared_abi_table)
            .with_authority(mk_auth("runtime.consumer")),
        );

        assert_eq!(provider_exec.preloaded_runtime().unwrap().abi_hash(), abi_a);
        assert_eq!(consumer_exec.preloaded_runtime().unwrap().abi_hash(), abi_b);

        // Mount both dual-hash native plugins in ONE Host Context and exchange AbiBytes RPC.
        let root = CoreContext::new();
        let _bridge = install_native_bridge(&root).expect("install native bridge");
        let log_path = tmp.path().join("dual_hash_obs.log");
        let report_path = tmp.path().join("dual_hash_report.json");

        let provider = root
            .spawn(
                provider_exec
                    .prepare_plugin(json!({
                        "tag": "dual-hash-a",
                        "log_path": log_path.to_string_lossy(),
                        "global_events": false
                    }))
                    .expect("prepare provider"),
            )
            .await
            .expect("spawn provider");
        assert_eq!(provider.ready().await.unwrap(), FiberState::Active);

        let consumer = root
            .spawn(
                consumer_exec
                    .prepare_plugin(json!({
                        "report_path": report_path.to_string_lossy(),
                        "scoped_events": false
                    }))
                    .expect("prepare consumer"),
            )
            .await
            .expect("spawn consumer");
        assert_eq!(consumer.ready().await.unwrap(), FiberState::Active);

        let report: ConsumerReport =
            serde_json::from_str(&fs::read_to_string(&report_path).expect("read report"))
                .expect("parse ConsumerReport");
        assert_eq!(report.tag, "dual-hash-a");
        assert_eq!(report.borrowed_len, 604);
        assert_eq!(report.sum, 7);
        assert_eq!(report.scaled, 100);
        assert_eq!(
            report.query_answer.as_deref(),
            Some("pong:dual-hash-a:ping:42")
        );
        assert_eq!(
            report.pipeline_output,
            "around<dual-hash-a>([map:dual-hash-a]body)"
        );

        consumer.dispose().await.unwrap();
        provider.dispose().await.unwrap();
    }
);
