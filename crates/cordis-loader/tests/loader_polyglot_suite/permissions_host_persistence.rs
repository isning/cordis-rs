//! Four-section specification tests for `HostPermissionsConfig::from_toml_file` and
//! `HostPermissionStore` atomic `0o600` persistence, rollback, and no-follow confinement.

use crate::harness;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;

use cordis_loader::permissions_host::{
    HostPermissionStore, HostPermissionsConfig, PermissionHostError,
};
use cordis_permissions::PermissionPreset;
use cordis_permissions_contract::{LocalizedText, PermissionEntitlements, PermissionRequirement};

// === 1. Runner & Rig ===

fn assert_table_clean(table_name: &str, failures: Vec<String>) {
    assert!(
        failures.is_empty(),
        "{table_name} failed ({} case(s)):\n  - {}",
        failures.len(),
        failures.join("\n  - ")
    );
}

fn sample_entitlements() -> PermissionEntitlements {
    let mut ent = PermissionEntitlements::default();
    ent.required.push(PermissionRequirement::FsRead {
        targets: vec!["data/settings.json".to_owned()],
        reason: LocalizedText::default(),
    });
    ent
}

// === 2. Positive & Single-Field Perturbation Table ===

struct HostTomlAndStoreCase {
    name: &'static str,
    toml_body: &'static str,
    expected_preset: PermissionPreset,
    lockfile_rel: &'static str,
}

const HOST_TOML_AND_STORE_CASES: &[HostTomlAndStoreCase] = &[
    HostTomlAndStoreCase {
        name: "restricted_toml_file_and_flat_0600_lockfile_save",
        toml_body: "[permissions]\npreset = \"restricted\"\n",
        expected_preset: PermissionPreset::Restricted,
        lockfile_rel: "cordis.permissions.lock.json",
    },
    HostTomlAndStoreCase {
        name: "standard_toml_file_and_nested_parent_lockfile_save",
        toml_body: "[permissions]\npreset = \"standard\"\n",
        expected_preset: PermissionPreset::Standard,
        lockfile_rel: "nested/state/locks/cordis.permissions.lock.json",
    },
];

fn run_positive_case(case: &HostTomlAndStoreCase) -> Result<(), String> {
    let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
    let toml_path = tmp.path().join("cordis.toml");
    fs::write(&toml_path, case.toml_body).map_err(|e| e.to_string())?;

    let cfg = HostPermissionsConfig::from_toml_file(&toml_path).map_err(|e| e.to_string())?;
    if cfg.preset != case.expected_preset {
        return Err(format!(
            "expected preset {:?}, got {:?}",
            case.expected_preset, cfg.preset
        ));
    }

    let lockfile_path = tmp.path().join(case.lockfile_rel);
    let mut store = HostPermissionStore::open(&lockfile_path, cfg).map_err(|e| e.to_string())?;
    let ent = sample_entitlements();
    store
        .approve_and_persist(
            "org.example.hoststore",
            Some(
                "sha256:1111111111111111111111111111111111111111111111111111111111111111"
                    .parse()
                    .map_err(|e: cordis_permissions_contract::Sha256DigestParseError| {
                        e.to_string()
                    })?,
            ),
            &ent,
        )
        .map_err(|e| e.to_string())?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = fs::symlink_metadata(&lockfile_path)
            .map_err(|e| e.to_string())?
            .permissions()
            .mode()
            & 0o777;
        if mode != 0o600 {
            return Err(format!("expected 0o600 lockfile mode, got {mode:#o}"));
        }
    }

    let reopened = HostPermissionStore::open(&lockfile_path, HostPermissionsConfig::default())
        .map_err(|e| e.to_string())?;
    if !reopened
        .lockfile()
        .plugins
        .contains_key("org.example.hoststore")
    {
        return Err("reopened lockfile missing persisted plugin entry".to_owned());
    }
    Ok(())
}

crate::harness::cordis_test! {
    async fn positive_host_toml_and_store_persistence_table_holds() {
        let mut failures = Vec::new();
        for case in HOST_TOML_AND_STORE_CASES {
            if let Err(detail) = run_positive_case(case) {
                failures.push(format!("[{}] {detail}", case.name));
            }
        }
        assert_table_clean("positive_host_toml_and_store_persistence_table", failures);
    }
}

// === 3. Boundary & Fail-Closed Table ===

#[derive(Clone, Copy)]
enum HostFaultKind {
    MissingTomlFile,
    #[cfg(unix)]
    SymlinkTomlFile,
    DirectoryLockfileSave,
    #[cfg(unix)]
    SymlinkParentLockfileSave,
    #[cfg(unix)]
    ReadOnlyParentLockfileSave,
}

struct HostFailClosedCase {
    name: &'static str,
    fault: HostFaultKind,
}

const HOST_FAIL_CLOSED_CASES: &[HostFailClosedCase] = &[
    HostFailClosedCase {
        name: "from_toml_file_missing_path_returns_io_err",
        fault: HostFaultKind::MissingTomlFile,
    },
    #[cfg(unix)]
    HostFailClosedCase {
        name: "from_toml_file_symlink_rejected_nofollow",
        fault: HostFaultKind::SymlinkTomlFile,
    },
    HostFailClosedCase {
        name: "store_save_onto_directory_rolls_back_and_maps_invalid_input",
        fault: HostFaultKind::DirectoryLockfileSave,
    },
    #[cfg(unix)]
    HostFailClosedCase {
        name: "store_save_under_symlink_parent_rolls_back_and_never_touches_outside",
        fault: HostFaultKind::SymlinkParentLockfileSave,
    },
    #[cfg(unix)]
    HostFailClosedCase {
        name: "store_save_under_readonly_parent_maps_io_error",
        fault: HostFaultKind::ReadOnlyParentLockfileSave,
    },
];

fn run_fail_closed_case(case: &HostFailClosedCase) -> Result<(), String> {
    let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
    match case.fault {
        HostFaultKind::MissingTomlFile => {
            let missing = tmp.path().join("absent.toml");
            let err = HostPermissionsConfig::from_toml_file(&missing)
                .expect_err("missing toml must fail");
            if !matches!(err, PermissionHostError::Io { ref path, .. } if path == &missing) {
                return Err(format!(
                    "expected PermissionHostError::Io for missing toml, got {err:?}"
                ));
            }
        }
        #[cfg(unix)]
        HostFaultKind::SymlinkTomlFile => {
            let real = tmp.path().join("real.toml");
            fs::write(&real, "[permissions]\npreset = \"strict\"\n").map_err(|e| e.to_string())?;
            let link = tmp.path().join("link.toml");
            std::os::unix::fs::symlink(&real, &link).map_err(|e| e.to_string())?;
            let err = HostPermissionsConfig::from_toml_file(&link)
                .expect_err("symlink toml must fail closed");
            if !matches!(err, PermissionHostError::Io { ref path, .. } if path == &link) {
                return Err(format!(
                    "expected PermissionHostError::Io for symlink toml, got {err:?}"
                ));
            }
        }
        HostFaultKind::DirectoryLockfileSave => {
            let lock_path = tmp.path().join("lock.json");
            let mut store = HostPermissionStore::open(&lock_path, HostPermissionsConfig::default())
                .map_err(|e| e.to_string())?;
            fs::create_dir_all(&lock_path).map_err(|e| e.to_string())?;
            let err = store
                .approve_and_persist(
                    "org.example.rollback",
                    Some(
                        "sha256:2222222222222222222222222222222222222222222222222222222222222222"
                            .parse()
                            .map_err(|e: cordis_permissions_contract::Sha256DigestParseError| {
                                e.to_string()
                            })?,
                    ),
                    &sample_entitlements(),
                )
                .expect_err("directory lockfile target must fail");
            if !matches!(err, PermissionHostError::Io { .. }) {
                return Err(format!("expected PermissionHostError::Io, got {err:?}"));
            }
            if store
                .lockfile()
                .plugins
                .contains_key("org.example.rollback")
            {
                return Err("failed save must roll back in-memory approval".to_owned());
            }
        }
        #[cfg(unix)]
        HostFaultKind::SymlinkParentLockfileSave => {
            let outside = tmp.path().join("outside");
            fs::create_dir_all(&outside).map_err(|e| e.to_string())?;
            let link_parent = tmp.path().join("link_parent");
            let store = HostPermissionStore::open(
                link_parent.join("lock.json"),
                HostPermissionsConfig::default(),
            )
            .map_err(|e| e.to_string())?;
            std::os::unix::fs::symlink(&outside, &link_parent).map_err(|e| e.to_string())?;
            let err = store.save().expect_err("symlink parent save must fail");
            if !matches!(err, PermissionHostError::Io { .. }) {
                return Err(format!("expected PermissionHostError::Io, got {err:?}"));
            }
            if outside.join("lock.json").exists() {
                return Err("lockfile escaped into symlinked parent directory!".to_owned());
            }
        }
        #[cfg(unix)]
        HostFaultKind::ReadOnlyParentLockfileSave => {
            use std::os::unix::fs::PermissionsExt as _;
            let ro_dir = tmp.path().join("ro_dir");
            fs::create_dir_all(&ro_dir).map_err(|e| e.to_string())?;
            let lock_path: PathBuf = ro_dir.join("sub/lock.json");
            let store = HostPermissionStore::open(&lock_path, HostPermissionsConfig::default())
                .map_err(|e| e.to_string())?;
            fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o500))
                .map_err(|e| e.to_string())?;
            // Skip when running under uid 0 / CAP_DAC_OVERRIDE where 0o500 remains writable.
            if fs::create_dir(ro_dir.join("dac_probe")).is_ok() {
                let _ = fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o700));
                return Ok(());
            }
            let res = store.save();
            let _ = fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o700));
            let err = res.expect_err("readonly parent save must fail");
            if !matches!(err, PermissionHostError::Io { .. }) {
                return Err(format!("expected PermissionHostError::Io, got {err:?}"));
            }
        }
    }
    Ok(())
}

crate::harness::cordis_test! {
    async fn boundary_and_fail_closed_host_store_table_holds() {
        let mut failures = Vec::new();
        for case in HOST_FAIL_CLOSED_CASES {
            if let Err(detail) = run_fail_closed_case(case) {
                failures.push(format!("[{}] {detail}", case.name));
            }
        }
        assert_table_clean("boundary_and_fail_closed_host_store_table", failures);
    }
}

// === 4. Concurrency Probe ===

crate::harness::cordis_test! {
    async fn concurrent_lockfile_readers_observe_only_valid_atomic_snapshots() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let lock_path = Arc::new(tmp.path().join("cordis.permissions.lock.json"));
        let mut writer_store =
            HostPermissionStore::open(&*lock_path, HostPermissionsConfig::default()).expect("open");
        writer_store
            .approve_and_persist(
                "org.example.snap",
                Some(
                    "sha256:3333333333333333333333333333333333333333333333333333333333333333"
                        .parse()
                        .expect("digest"),
                ),
                &sample_entitlements(),
            )
            .expect("initial approve");

        let reader_path = Arc::clone(&lock_path);
        let reader = thread::spawn(move || {
            for _ in 0..32 {
                let opened = HostPermissionStore::open(&*reader_path, HostPermissionsConfig::default())
                    .expect("atomic snapshot must always parse cleanly");
                assert!(opened.lockfile().plugins.contains_key("org.example.snap"));
            }
        });

        for idx in 0..16u8 {
            let digest = format!("sha256:{:064x}", u64::from(idx) + 1)
                .parse()
                .expect("digest");
            writer_store
                .approve_and_persist("org.example.snap", Some(digest), &sample_entitlements())
                .expect("atomic overwrite");
        }
        reader.join().expect("reader join");
    }
}

crate::harness::cordis_test! {
    async fn unsealed_to_unsealed_and_unsealed_to_sealed_allowed_but_sealed_to_unsealed_rejected() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let lock_path = tmp.path().join("permissions.lock");
        let mut store =
            HostPermissionStore::open(&lock_path, HostPermissionsConfig::default()).expect("open");
        let ent = sample_entitlements();
        let sealed = Some(cordis_bundle::sha256_of(b"sealed-artifact"));

        // None -> None succeeds.
        store
            .approve_and_persist("org.example.dev", None, &ent)
            .expect("approve unsealed");
        store
            .evaluate_hot_reload_upgrade("org.example.dev", None, &ent, None)
            .expect("unsealed -> unsealed reload");

        // None -> Some(d) succeeds.
        store
            .evaluate_hot_reload_upgrade("org.example.dev", sealed, &ent, None)
            .expect("unsealed -> sealed upgrade");

        // Persist sealed digest; subsequent Some(d) -> None MUST fail closed.
        store
            .approve_and_persist("org.example.dev", sealed, &ent)
            .expect("approve sealed");
        let err = store
            .evaluate_hot_reload_upgrade("org.example.dev", None, &ent, None)
            .expect_err("sealed -> unsealed downgrade must be rejected");
        assert!(
            err.to_string().contains("unsealed downgrade"),
            "unexpected error: {err}"
        );
    }
}
