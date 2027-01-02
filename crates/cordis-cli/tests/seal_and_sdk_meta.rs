//! Integration tests for `--seal`, unsealed `inspect` output, and fail-closed `sdk-meta` discovery.

use std::process::Command;

use cordis_bundle::{AbiHashInputs, RuntimeStore, SdkMetaManifest, TargetTriple, sha256_of};

fn cordis_bin() -> &'static str {
    env!("CARGO_BIN_EXE_cordis")
}

#[test]
fn build_default_is_unsealed_and_seal_flag_records_sha256() {
    let dir = tempfile::tempdir().expect("tempdir");
    let plugin_dir = dir.path().join("plugin");
    std::fs::create_dir_all(&plugin_dir).expect("mkdir");
    std::fs::write(
        plugin_dir.join("cordis.plugin.json"),
        r#"{
  "plugin_id": "demo.seal",
  "version": "0.1.0",
  "permissions": {
    "schema_version": 1,
    "defines": [],
    "required": [],
    "optional": []
  }
}"#,
    )
    .expect("write manifest");
    let fake_wasm = dir.path().join("plugin.wasm");
    std::fs::write(&fake_wasm, b"\0asm\x01\x00\x00\x00").expect("write wasm");

    // 1. Default dev build omits artifact_digest and inspect prints "unsealed".
    let dev_out = dir.path().join("dist-dev");
    let status = Command::new(cordis_bin())
        .args(["build", "--target", "wasm", "--manifest"])
        .arg(&plugin_dir)
        .args(["--out"])
        .arg(&dev_out)
        .args(["--artifact"])
        .arg(&fake_wasm)
        .output()
        .expect("run dev build");
    assert!(
        status.status.success(),
        "{}",
        String::from_utf8_lossy(&status.stderr)
    );
    let dev_bundle: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(dev_out.join("cordis.bundle.json")).unwrap())
            .unwrap();
    assert!(dev_bundle["artifacts"][0].get("artifact_digest").is_none());

    let inspect_dev = Command::new(cordis_bin())
        .args(["plugin", "inspect"])
        .arg(dev_out.join("cordis.bundle.json"))
        .output()
        .expect("run inspect");
    assert!(inspect_dev.status.success());
    let inspect_stdout = String::from_utf8_lossy(&inspect_dev.stdout);
    assert!(
        inspect_stdout.contains("unsealed"),
        "expected 'unsealed' in inspect output, got:\n{inspect_stdout}"
    );

    // 2. `--seal` records sha256:<64-hex> without needing --release.
    let sealed_out = dir.path().join("dist-sealed");
    let status_sealed = Command::new(cordis_bin())
        .args(["build", "--target", "wasm", "--seal", "--manifest"])
        .arg(&plugin_dir)
        .args(["--out"])
        .arg(&sealed_out)
        .args(["--artifact"])
        .arg(&fake_wasm)
        .output()
        .expect("run sealed build");
    assert!(
        status_sealed.status.success(),
        "{}",
        String::from_utf8_lossy(&status_sealed.stderr)
    );
    let sealed_bundle: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(sealed_out.join("cordis.bundle.json")).unwrap(),
    )
    .unwrap();
    let digest = sealed_bundle["artifacts"][0]["artifact_digest"]
        .as_str()
        .expect("sealed artifact_digest");
    assert!(digest.starts_with("sha256:") && digest.len() == 71);
}

fn write_sdk_meta(store: &RuntimeStore, tag: &[u8], host: &TargetTriple, target: &TargetTriple) {
    let abi_hash = AbiHashInputs {
        rustc_version: format!("rustc 1.98.1-{}", String::from_utf8_lossy(tag)),
        std_svh: "deadbeef12345678".to_owned(),
        target_triple: target.clone(),
        panic_mode: "unwind".to_owned(),
    }
    .compute_abi_hash();
    let bundle_sha256 = sha256_of(tag);
    let dir = store.sdk_meta_dir(&abi_hash, &bundle_sha256, host, target);
    std::fs::create_dir_all(&dir).expect("mkdir sdk-meta");
    let manifest = SdkMetaManifest {
        host_triple: host.clone(),
        target_triple: target.clone(),
        abi_hash,
        bundle_sha256,
        rustc_version: format!("rustc 1.98.1-{}", String::from_utf8_lossy(tag)),
        sdk_import_lib: None,
        std_soname: "libstd-deadbeef12345678.so".to_owned(),
        sdk_soname: Some("libcordis_plugin_sdk-1.so".to_owned()),
        crates: Vec::new(),
    };
    std::fs::write(
        dir.join("manifest.json"),
        serde_json::to_vec_pretty(&manifest).expect("serialize sdk-meta"),
    )
    .expect("write sdk-meta manifest");
}

#[test]
fn discover_unique_sdk_meta_enforces_zero_one_and_many_fail_closed() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let store = RuntimeStore::new(tmp.path());
    let host = TargetTriple::parse(cordis_bundle::HOST_TARGET_TRIPLE).expect("host triple");

    // 0 matches -> fail closed
    let err0 = store
        .discover_unique_sdk_meta(&host, &host)
        .expect_err("0 matches must fail closed");
    assert!(err0.to_string().contains("sdk-meta"));
    assert!(err0.to_string().contains("refusing to silently fall back"));

    // 1 match -> succeeds
    write_sdk_meta(&store, b"one", &host, &host);
    let (_abi, _sha, meta, _dir) = store
        .discover_unique_sdk_meta(&host, &host)
        .expect("unique match must succeed");
    assert_eq!(meta.target_triple, host);

    // 2 matches -> fail closed
    write_sdk_meta(&store, b"two", &host, &host);
    let err2 = store
        .discover_unique_sdk_meta(&host, &host)
        .expect_err(">1 matches must fail closed");
    assert!(err2.to_string().contains("sdk-meta"));
    assert!(err2.to_string().contains("refusing to silently fall back"));
}
