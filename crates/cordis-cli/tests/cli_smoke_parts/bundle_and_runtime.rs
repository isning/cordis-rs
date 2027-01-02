use super::*;

#[test]
fn cli_build_wires_wasm_bundle_extension_and_shared_runtime_fails_closed() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let base = tmp.path();

    let out = Command::new(cordis_bin())
        .args(["new", "demo.wave5a", "--template", "rust", "--out"])
        .arg(base)
        .output()
        .unwrap();
    assert!(out.status.success());

    let plugin_dir = base.join("demo.wave5a");
    let dist_dir = base.join("dist");
    let fake_wasm = base.join("demo_wave5a.wasm");
    std::fs::write(&fake_wasm, b"\0asm\x01\0\0\0wave5a").unwrap();

    // 1. WasmBundleExtension flags populate extensions.wasm cleanly.
    let build_wasm = Command::new(cordis_bin())
        .args([
            "build",
            "--target",
            "wasm",
            "--wasm-stack-size",
            "65536",
            "--wasm-opt-level",
            "2",
            "--wasm-max-memory",
            "1048576",
            "--cwasm-cache-subdir",
            "v1/cache",
            "--hibernatable",
            "--manifest",
        ])
        .arg(&plugin_dir)
        .args(["--out"])
        .arg(&dist_dir)
        .args(["--artifact"])
        .arg(&fake_wasm)
        .output()
        .unwrap();
    assert!(
        build_wasm.status.success(),
        "wasm build with extensions failed: {}",
        String::from_utf8_lossy(&build_wasm.stderr)
    );
    let bundle_val: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(dist_dir.join("cordis.bundle.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(bundle_val["extensions"]["wasm"]["stack_size_bytes"], 65536);
    assert_eq!(bundle_val["extensions"]["wasm"]["opt_level"], "2");
    assert_eq!(
        bundle_val["extensions"]["wasm"]["max_memory_bytes"],
        1_048_576
    );
    assert_eq!(
        bundle_val["extensions"]["wasm"]["cache_compiled_module"],
        true
    );
    assert_eq!(
        bundle_val["extensions"]["wasm"]["cwasm_cache_subdir"],
        "v1/cache"
    );
    assert_eq!(bundle_val["extensions"]["wasm"]["hibernatable"], true);

    // 2. --shared-runtime MUST fail closed when sdk-meta/manifest.json is missing (never fabricate or fall back).
    let fake_native = base.join("libdemo_wave5a.so");
    std::fs::write(&fake_native, b"\x7fELFnative").unwrap();
    let empty_store = base.join("runtime-store");
    let fail_missing_meta = Command::new(cordis_bin())
        .args([
            "build",
            "--target",
            "native",
            "--shared-runtime",
            "--abi-hash",
            "0123456789abcdef",
            "--bundle-sha256",
            &"a".repeat(64),
            "--runtime-store",
        ])
        .arg(&empty_store)
        .args(["--manifest"])
        .arg(&plugin_dir)
        .args(["--out"])
        .arg(&dist_dir)
        .args(["--artifact"])
        .arg(&fake_native)
        .output()
        .unwrap();
    assert!(
        !fail_missing_meta.status.success(),
        "expected --shared-runtime without sdk-meta to fail closed"
    );
    let stderr = String::from_utf8_lossy(&fail_missing_meta.stderr);
    assert!(
        stderr.contains("sdk-meta") && stderr.contains("refusing to silently fall back"),
        "unexpected stderr: {stderr}"
    );
}

#[test]
fn cli_runtime_fetch_from_local_mirror_and_gc_reclaims_unreferenced() {
    use cordis_bundle::{RuntimeArchive, SafeRelPath};

    let tmp = tempfile::tempdir().expect("create tempdir");
    let base = tmp.path();
    let mirror_root = base.join("mirror");
    let store_root = base.join("store");
    std::fs::create_dir_all(&mirror_root).unwrap();

    let abi_hash = "0123456789abcdef";
    let mut archive = RuntimeArchive::new(abi_hash).unwrap();
    archive
        .add_file(
            SafeRelPath::parse_single_filename("libstd-test.so").unwrap(),
            b"fake-std-bytes".to_vec(),
        )
        .unwrap();
    let (archive_bytes, bundle_sha256) = archive.encode().unwrap();
    let archive_path = mirror_root.join("rt.cordisrt");
    std::fs::write(&archive_path, &archive_bytes).unwrap();

    let bundle_path = base.join("cordis.bundle.json");
    let bundle_json = serde_json::json!({
        "bundle_schema": 1,
        "plugin_id": "demo.rt",
        "version": "0.1.0",
        "host_compat": ">=0.6.0, <1.0.0",
        "permissions": {
            "schema_version": 1,
            "defines": [],
            "required": [],
            "optional": []
        },
        "artifacts": [
            {
                "target": "native",
                "abi": "stabby-v1",
                "triple": "x86_64-unknown-linux-gnu",
                "entry": "artifacts/native/libdemo_rt.so",
                "artifact_digest": format!("sha256:{}", "c".repeat(64)),
                "required_caps": [],
                "runtime_deps": {
                    "abi_hash": abi_hash,
                    "bundle_sha256": bundle_sha256.as_hex(),
                    "soname": "libstd-test.so",
                    "filename": "libstd-test.so",
                    "url": "file://rt.cordisrt"
                }
            }
        ]
    });
    std::fs::write(
        &bundle_path,
        serde_json::to_string_pretty(&bundle_json).unwrap(),
    )
    .unwrap();

    // 1. Fetch from confined local mirror into RuntimeStore.
    let fetch_out = Command::new(cordis_bin())
        .args(["runtime", "fetch"])
        .arg(&bundle_path)
        .args(["--store"])
        .arg(&store_root)
        .args(["--mirror-root"])
        .arg(&mirror_root)
        .output()
        .unwrap();
    assert!(
        fetch_out.status.success(),
        "cordis runtime fetch failed: stdout={} stderr={}",
        String::from_utf8_lossy(&fetch_out.stdout),
        String::from_utf8_lossy(&fetch_out.stderr)
    );
    assert!(
        store_root
            .join("runtimes")
            .join(abi_hash)
            .join(bundle_sha256.as_hex())
            .join("libstd-test.so")
            .is_file()
    );

    // 2. GC with bundle referenced preserves the runtime; GC with no references reclaims it.
    let gc_keep = Command::new(cordis_bin())
        .args(["runtime", "gc", "--json", "--store"])
        .arg(&store_root)
        .args(["--bundle"])
        .arg(&bundle_path)
        .output()
        .unwrap();
    assert!(gc_keep.status.success());
    let keep_report: serde_json::Value =
        serde_json::from_slice(&gc_keep.stdout).expect("parse gc keep json");
    assert_eq!(keep_report["preserved"].as_array().unwrap().len(), 1);
    assert_eq!(keep_report["removed"].as_array().unwrap().len(), 0);

    // Bare `runtime gc` without --bundle / --manifests-dir / --prune-all must fail closed.
    let gc_bare = Command::new(cordis_bin())
        .args(["runtime", "gc", "--json", "--store"])
        .arg(&store_root)
        .output()
        .unwrap();
    assert!(
        !gc_bare.status.success(),
        "bare runtime gc must fail closed"
    );

    let gc_sweep = Command::new(cordis_bin())
        .args(["runtime", "gc", "--json", "--prune-all", "--store"])
        .arg(&store_root)
        .output()
        .unwrap();
    assert!(gc_sweep.status.success());
    let sweep_report: serde_json::Value =
        serde_json::from_slice(&gc_sweep.stdout).expect("parse gc sweep json");
    assert_eq!(sweep_report["preserved"].as_array().unwrap().len(), 0);
    assert_eq!(sweep_report["removed"].as_array().unwrap().len(), 1);
}
