//! Native library lease and unload policy invariants:
//! - `HostOwnedAbiBytes` lease keeps the backing `LoadedNativeLibraryHandle` mapped
//!   across provider hot-reload/unload and executes `AbiBytes` drop cleanly
//!   before the library lease releases (no UAF).
//! - `ABI_FLAG_SAFE_UNLOAD` strictly gates `NativeUnloadPolicy::UnloadOnDrop`
//!   (standalone `cdylib`s without `ABI_FLAG_SAFE_UNLOAD` fall back to
//!   `RetainMapping`).
//! - Shared `Arc<StagedFileLease>` enables single-stage loading via
//!   `spawn_blocking`, cleans up on failed load / `UnloadOnDrop`, and retains
//!   backing files under `RetainMapping`.

#[path = "../../../tests/support/harness.rs"]
mod harness;
use harness::cordis_test;

use std::env::consts::{DLL_PREFIX, DLL_SUFFIX};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use cordis_core::Context as CoreContext;
use cordis_core::event::{OpaqueWirePayload, QueryOutcome, Routing, WireBytes};
use cordis_executor::{
    NativeUnloadPolicy, StabbyExecutor, StabbyLoadError, StabbyLoadOptions, StagedFileLease,
};
use cordis_plugin_abi::bytes::{AbiBytes, AbiBytesVtable};
use cordis_plugin_abi::stabby_v1::ABI_FLAG_SAFE_UNLOAD;
use serde_json::json;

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

fn lifecycle_so_path() -> PathBuf {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| build_fixture("stabby-lifecycle-fixture", "stabby_lifecycle_fixture"))
        .clone()
}

fn provider_so_path() -> PathBuf {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| build_fixture("stabby-provider-fixture", "stabby_provider_fixture"))
        .clone()
}

#[test]
fn abi_flag_safe_unload_strictly_gates_unload_on_drop_policy() {
    // Standalone plugins without ABI_FLAG_SAFE_UNLOAD fall back to RetainMapping.
    assert_eq!(
        NativeUnloadPolicy::UnloadOnDrop.effective_for_flags(0),
        NativeUnloadPolicy::RetainMapping
    );
    // Only plugins explicitly advertising ABI_FLAG_SAFE_UNLOAD may use UnloadOnDrop.
    assert_eq!(
        NativeUnloadPolicy::UnloadOnDrop.effective_for_flags(ABI_FLAG_SAFE_UNLOAD),
        NativeUnloadPolicy::UnloadOnDrop
    );
    // Explicit RetainMapping is respected even if ABI_FLAG_SAFE_UNLOAD is set.
    assert_eq!(
        NativeUnloadPolicy::RetainMapping.effective_for_flags(ABI_FLAG_SAFE_UNLOAD),
        NativeUnloadPolicy::RetainMapping
    );
    assert_eq!(
        NativeUnloadPolicy::RetainMapping.effective_for_flags(0),
        NativeUnloadPolicy::RetainMapping
    );
}

cordis_test!(
    timeout_ms = 180_000,
    async fn host_owned_abi_bytes_survives_executor_drop_and_drops_cleanly() {
        static CUSTOM_DROPS: AtomicUsize = AtomicUsize::new(0);

        let so_path = lifecycle_so_path();
        let executor = StabbyExecutor::load_async(
            &so_path,
            StabbyLoadOptions::new().with_unload_policy(NativeUnloadPolicy::UnloadOnDrop),
        )
        .await
        .expect("async load stabby lifecycle cdylib");

        // Standalone cdylib does not advertise ABI_FLAG_SAFE_UNLOAD -> gated to RetainMapping.
        assert!(!executor.is_safe_unload());
        assert_eq!(
            executor.effective_unload_policy(),
            NativeUnloadPolicy::RetainMapping
        );
        assert_eq!(executor.library_lease_count(), 1);

        let staged_lease = Arc::clone(
            executor
                .staged_lease()
                .expect("loaded cdylib must hold StagedFileLease"),
        );
        let staged_path = staged_lease.path().to_path_buf();
        let stage_dir = staged_lease.dir_to_remove().map(Path::to_path_buf);

        static CUSTOM_VTABLE: AbiBytesVtable = AbiBytesVtable {
            clone_fn: {
                extern "C" fn noop_clone(_ptr: std::ptr::NonNull<u8>) {}
                noop_clone
            },
            drop_fn: {
                extern "C" fn custom_vtable_drop(_ptr: std::ptr::NonNull<u8>) {
                    CUSTOM_DROPS.fetch_add(1, Ordering::SeqCst);
                }
                custom_vtable_drop
            },
        };
        let payload_data = b"guest-allocated-lease-guarded-payload".to_vec();
        let boxed: &'static [u8] = Box::leak(payload_data.clone().into_boxed_slice());
        let abi_bytes = unsafe {
            AbiBytes::from_raw_parts(
                std::ptr::NonNull::new(boxed.as_ptr() as *mut u8).unwrap(),
                boxed.len(),
                std::ptr::NonNull::from(&CUSTOM_VTABLE),
            )
        };

        let drops_before = CUSTOM_DROPS.load(Ordering::SeqCst);
        let host_owned = executor.wrap_owned_bytes(abi_bytes);
        assert_eq!(executor.library_lease_count(), 2);

        let wire_bytes: WireBytes = host_owned.into_wire_bytes();
        assert!(matches!(wire_bytes, WireBytes::Owned(_)));

        // Simulate provider unload/hot-reload by dropping StabbyExecutor while
        // `wire_bytes` is still held by a consumer.
        drop(executor);

        // Backing staged file is still alive and payload remains safely readable.
        assert!(staged_path.exists());
        assert_eq!(wire_bytes.as_slice(), payload_data.as_slice());
        assert_eq!(CUSTOM_DROPS.load(Ordering::SeqCst), drops_before);

        // Dropping the last `WireBytes::Owned` invokes `AbiBytes` drop first,
        // then drops `LoadedNativeLibraryHandle` (marking `staged_lease` retained under RetainMapping).
        drop(wire_bytes);
        assert_eq!(CUSTOM_DROPS.load(Ordering::SeqCst), drops_before + 1);
        assert!(
            staged_lease.is_retained(),
            "RetainMapping must mark StagedFileLease retained on drop"
        );
        drop(staged_lease);
        assert!(
            staged_path.exists(),
            "retained backing file must remain on disk"
        );

        // Clean up test temp file.
        let _ = std::fs::remove_file(&staged_path);
        if let Some(dir) = stage_dir {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
);

cordis_test!(
    timeout_ms = 180_000,
    async fn real_cdylib_responder_wire_bytes_owned_survives_provider_disposal() {
        let provider_so = provider_so_path();
        let grant = cordis_permissions::PermissionGrant::compile(
            "lease-provider",
            &cordis_permissions::PermissionEntitlements::default(),
            None,
            &cordis_permissions::PermissionPolicyConfig {
                preset: cordis_permissions::PermissionPreset::Standard,
                ..Default::default()
            },
            None,
        )
        .expect("compile trusted grant");
        let authority = std::sync::Arc::new(cordis_permissions::PluginAuthority::from_grant(grant));
        let executor = Arc::new(
            StabbyExecutor::load_async(
                &provider_so,
                StabbyLoadOptions::new().with_unload_policy(NativeUnloadPolicy::UnloadOnDrop),
            )
            .await
            .expect("load provider cdylib")
            .with_authority(authority),
        );

        let root = CoreContext::new();
        let prepared = executor
            .prepare_plugin(json!({ "tag": "lease-so", "global_events": true }))
            .expect("prepare provider");
        let handle = root.spawn(prepared).await.expect("spawn provider");

        // Query a wire event handled by the cdylib's responder, returning
        // `WireBytes::Owned(Arc<HostOwnedAbiBytes>)` holding a lease on the cdylib.
        let req_bytes =
            serde_json::to_vec(&json!({ "text": "ping:hello-lease" })).expect("serialize req");
        let outcome = root
            .query_wire(
                "sdk.interop.query",
                Routing::Unscoped,
                OpaqueWirePayload {
                    codec: cordis_core::event::WireCodecId::from_bit(1).unwrap(),
                    bytes: WireBytes::Shared(Arc::from(req_bytes)),
                    origin_tag: None,
                },
            )
            .await
            .expect("query cdylib wire responder");

        let answer = match outcome {
            QueryOutcome::Answer(payload) => payload,
            QueryOutcome::Miss => panic!("expected cdylib responder to answer sdk.interop.query"),
        };
        assert!(
            matches!(answer.bytes, WireBytes::Owned(_)),
            "cdylib responder payload must cross into Core as lease-guarded WireBytes::Owned"
        );

        // Dispose the provider Fiber and drop the executor completely while the
        // consumer still holds `answer` (`HostOwnedAbiBytes`).
        handle.dispose().await.expect("dispose provider fiber");
        let staged_lease = Arc::clone(executor.staged_lease().expect("staged lease"));
        let staged_path = staged_lease.path().to_path_buf();
        let stage_dir = staged_lease.dir_to_remove().map(Path::to_path_buf);
        drop(executor);

        // Consumer can still read and drop the guest-allocated bytes without UAF.
        let decoded: serde_json::Value =
            serde_json::from_slice(answer.bytes.as_slice()).expect("parse guest response JSON");
        assert!(
            decoded == json!("pong:lease-so:ping:hello-lease"),
            "expected response to contain echoed input, got {decoded}"
        );
        drop(answer);
        drop(staged_lease);

        // Clean up retained temp copy from standalone cdylib.
        let _ = std::fs::remove_file(&staged_path);
        if let Some(dir) = stage_dir {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
);

cordis_test!(
    timeout_ms = 180_000,
    async fn staged_file_lease_single_stage_load_and_failure_cleanup() {
        let temp = tempfile::tempdir().expect("tempdir");

        // 1. Failed load via `load_from_lease_async` does not mark retained;
        //    dropping the lease cleans up both file and private dir.
        let bad_dir = temp.path().join("bad-stage");
        std::fs::create_dir_all(&bad_dir).expect("create bad-stage");
        let bad_file = bad_dir.join("libcorrupt.so");
        std::fs::write(&bad_file, b"not-a-valid-shared-library").expect("write corrupt");
        let bad_lease = StagedFileLease::new(bad_file.clone(), Some(bad_dir.clone()));

        let err = StabbyExecutor::load_from_lease_async(
            Arc::clone(&bad_lease),
            StabbyLoadOptions::new().with_unload_policy(NativeUnloadPolicy::UnloadOnDrop),
        )
        .await
        .err()
        .expect("corrupt library must fail to load");
        assert!(matches!(err, StabbyLoadError::LibraryLoad { .. }));
        assert!(!bad_lease.is_retained());
        assert!(bad_file.exists(), "caller still holds lease");

        drop(bad_lease);
        assert!(
            !bad_file.exists() && !bad_dir.exists(),
            "dropping failed lease must clean up staged file and dir"
        );

        // 2. Successful single-stage load shares the exact same `Arc<StagedFileLease>`.
        let good_dir = temp.path().join("good-stage");
        std::fs::create_dir_all(&good_dir).expect("create good-stage");
        let good_file = good_dir.join(format!("{DLL_PREFIX}single_stage{DLL_SUFFIX}"));
        std::fs::copy(lifecycle_so_path(), &good_file).expect("copy fixture");
        let shared_lease = StagedFileLease::new(good_file.clone(), Some(good_dir.clone()));

        let exec = StabbyExecutor::load_from_lease_async(
            Arc::clone(&shared_lease),
            StabbyLoadOptions::new().with_unload_policy(NativeUnloadPolicy::RetainMapping),
        )
        .await
        .expect("single-stage load must succeed");
        assert!(
            Arc::ptr_eq(
                exec.staged_lease().expect("executor holds lease"),
                &shared_lease
            ),
            "single-stage load must share the caller's exact Arc<StagedFileLease>"
        );

        drop(exec);
        assert!(
            shared_lease.is_retained(),
            "RetainMapping must mark shared lease retained"
        );
        drop(shared_lease);
        assert!(good_file.exists(), "retained file must stay on disk");
    }
);
