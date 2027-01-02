//! DSH web composition and host binary edge tests moved from `v8_runtime_suite`.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::harness::{self, cordis_test};
use cordis_backend_v8::V8EnvironmentProfile;
use cordis_dsh_host::{
    DshWebComposition, V8ActorExecutor, V8CompatibilityDomainId, V8CompatibilityDomainOptions,
};
use serde_json::json;
use sha2::{Digest, Sha256};

static NEXT_SCRATCH_ID: AtomicUsize = AtomicUsize::new(0);

#[cfg(unix)]
#[test]
fn node_host_open_files_table_accepts_regular_and_rejects_symlink_and_fifo_nonblocking() {
    harness::with_serialized_fd_guard(
        "node_host_open_files_table_accepts_regular_and_rejects_symlink_and_fifo_nonblocking",
        || {},
        || {
            let cases = [
                ("regular_file_accepted", "regular", true),
                ("symlink_target_rejected", "symlink", false),
                ("fifo_rejected_without_blocking", "fifo", false),
            ];
            let seq = NEXT_SCRATCH_ID.fetch_add(1, Ordering::Relaxed);
            let base =
                std::env::temp_dir().join(format!("cordis-nh-files-{}-{seq}", std::process::id()));
            let pkg_dir = base.join("pkg");
            std::fs::create_dir_all(&pkg_dir).unwrap();
            std::fs::write(
                pkg_dir.join("package.json"),
                r#"{"name":"nh-files","type":"module","exports":"./index.js"}"#,
            )
            .unwrap();
            std::fs::write(
                pkg_dir.join("index.js"),
                "import 'cordis'; export function apply(_ctx, cfg){if(typeof cfg?.fd!=='number')throw new Error('missing fd')}",
            )
            .unwrap();
            let bin = env!("CARGO_BIN_EXE_cordis-rs-node-host");
            for (name, kind, expect_ok) in cases {
                let dir = base.join(name);
                std::fs::create_dir_all(&dir).unwrap();
                let target = dir.join("entry.dat");
                match kind {
                    "regular" => std::fs::write(&target, b"ok").unwrap(),
                    "symlink" => {
                        let real = dir.join("real.dat");
                        std::fs::write(&real, b"ok").unwrap();
                        std::os::unix::fs::symlink(&real, &target).unwrap();
                    }
                    "fifo" => {
                        let c_path = std::ffi::CString::new(target.to_str().unwrap()).unwrap();
                        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
                    }
                    _ => unreachable!(),
                }
                let cfg = json!({ "plugin": {}, "files": { "fd": target.to_str().unwrap() } })
                    .to_string();
                let out = std::process::Command::new(bin)
                    .arg(&pkg_dir)
                    .arg(&cfg)
                    .output()
                    .unwrap();
                assert_eq!(
                    out.status.success(),
                    expect_ok,
                    "case `{name}`: stderr={}",
                    String::from_utf8_lossy(&out.stderr)
                );
            }
            let _ = std::fs::remove_dir_all(&base);
        },
    );
}

cordis_test! {
    timeout_ms = 180_000,
    async fn verified_dsh_occurrence_and_manifest_mismatch_and_binary_rejection_edges_hold() {
        let root_tmp = tempfile::tempdir().unwrap();

        // 1. Verified DSH occurrence preparation.
        let dsh_dir = root_tmp.path().join("verified-dsh");
        std::fs::create_dir_all(dsh_dir.join("vendor/loader/lib")).unwrap();
        std::fs::create_dir_all(dsh_dir.join("packages/util/home-paths/lib")).unwrap();
        std::fs::write(
            dsh_dir.join("vendor/loader/lib/index.js"),
            "export function interpolate(_c, v){return v;}\n",
        )
        .unwrap();
        std::fs::write(
            dsh_dir.join("packages/util/home-paths/lib/index.js"),
            "export {};\n",
        )
        .unwrap();
        let pkg_dir = dsh_dir.join("packages/demo");
        std::fs::create_dir_all(&pkg_dir).unwrap();
        let pkg_bytes = br#"{"name":"@dsh/demo","version":"1.0.0","type":"module"}"#;
        let idx_bytes = b"export function apply() {}\n";
        std::fs::write(pkg_dir.join("package.json"), pkg_bytes).unwrap();
        std::fs::write(pkg_dir.join("index.js"), idx_bytes).unwrap();
        let pkg_sha = format!("{:x}", Sha256::digest(pkg_bytes));
        let idx_sha = format!("{:x}", Sha256::digest(idx_bytes));
        let inv = json!({
            "schemaVersion": 1,
            "generatedFrom": {
                "revision": "fcc0ad462172522aaf5c93a7b2e01f6b9f0b0159",
                "profile": "web"
            },
            "counts": { "entries": 1 },
            "inventorySha256": idx_sha,
            "packages": [{
                "name": "@dsh/demo",
                "manifestSha256": pkg_sha,
                "trackedContentSha256": idx_sha
            }],
            "entries": [{
                "order": 0,
                "id": "demo-verified",
                "module": "@dsh/demo",
                "package": "@dsh/demo",
                "packageVersion": "1.0.0",
                "packagePath": "packages/demo",
                "packageContentSha256": idx_sha,
                "hostExport": { "subpath": "." },
                "runtime": {
                    "modulePath": "packages/demo/index.js",
                    "inject": []
                },
                "source": {
                    "introducedBy": "baseline",
                    "lastModifiedBy": "t001"
                },
                "enablement": "enabled",
                "disabled": false,
                "rowInject": null
            }]
        });
        let domain = V8CompatibilityDomainId::new("dsh/verified-prep").unwrap();
        let executor = Arc::new(
            V8ActorExecutor::start_compatibility_domain(
                domain.clone(),
                V8CompatibilityDomainOptions::default()
                    .with_environment(V8EnvironmentProfile::WebCompat),
            )
            .unwrap(),
        );
        let comp = DshWebComposition::prepare(
            &dsh_dir,
            &serde_json::to_vec(&inv).unwrap(),
            domain.clone(),
            Arc::clone(&executor),
        )
        .expect("verified DshWebComposition prepare");
        assert_eq!(comp.failures().count(), 0);
        drop(comp);

        // 2. Manifest hash mismatch classification (`dsh_web.rs`).
        let bad_dir = root_tmp.path().join("synthetic-dsh");
        let sub_pkg = bad_dir.join("packages/demo");
        std::fs::create_dir_all(&sub_pkg).unwrap();
        std::fs::write(sub_pkg.join("package.json"), r#"{"name":"@dsh/demo"}"#).unwrap();
        std::fs::write(sub_pkg.join("index.js"), "export function apply(){}\n").unwrap();
        let bad_inv = json!({
            "counts": { "entries": 1 },
            "packages": [{
                "name": "@dsh/demo",
                "manifestSha256": "0000000000000000000000000000000000000000000000000000000000000000",
                "trackedContentSha256": "1111111111111111111111111111111111111111111111111111111111111111"
            }],
            "entries": [{
                "id": "demo-row",
                "order": 0,
                "enablement": "enabled",
                "package": "@dsh/demo",
                "packagePath": "packages/demo",
                "packageContentSha256": "1111111111111111111111111111111111111111111111111111111111111111",
                "module": "@dsh/demo",
                "hostExport": { "subpath": "." },
                "runtime": {
                    "modulePath": "packages/demo/index.js",
                    "inject": []
                }
            }]
        });
        if let Ok(bad_comp) = DshWebComposition::prepare(
            &bad_dir,
            &serde_json::to_vec(&bad_inv).unwrap(),
            domain,
            Arc::clone(&executor),
        ) {
            assert_eq!(bad_comp.failures().count(), 1);
        }

        executor.shutdown().await.unwrap();

        // 3. Host binary CLI rejection when invoked without required arguments/root.
        for bin in [
            env!("CARGO_BIN_EXE_cordis-rs-node-host"),
            env!("CARGO_BIN_EXE_cordis-rs-dsh-host"),
        ] {
            assert!(
                !std::process::Command::new(bin)
                    .env_remove("CORDIS_T067_DSH_ROOT")
                    .status()
                    .unwrap()
                    .success()
            );
        }
    }
}
