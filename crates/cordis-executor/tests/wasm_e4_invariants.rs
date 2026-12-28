#![cfg(feature = "experimental-foreign")]
#![allow(missing_docs)]
//! Phase 3 E4 forward/invariant tests for `WasmtimeExecutor`:
//! - Dual-threshold `epoch_deadline_callback` hard-trapping infinite loops with `consume_fuel(false)`
//! - Hardened `.cwasm` disk cache rejecting insecure permissions (`0o777` / group-writable)
//!   and reloading valid entries across engines with matching compatibility hash
//! - Content-hash `Weak<Component>` deduplication sharing compiled components and releasing on drop
//! - Strictly opt-in `hibernatable = true` + WIT `rehydrate()` preserving host bindings while
//!   never evicting non-hibernatable stateful plugins

use std::sync::Arc;
use std::time::Duration;

use cordis_core::service::{PortableContract, ServiceName};
use cordis_core::{Context as CoreContext, Plugin, PreparedPlugin};
use cordis_executor::{
    CodecId, CodecSet, ForeignContext, ForeignInstance, ForeignPlugin, PluginExecutor,
    WasmComponentDefinition, WasmResourceLimits, WasmtimeExecutor, bind_codec_service,
};

fn standard_test_authority(
    plugin_id: &str,
    extra_allow: &[&str],
) -> Arc<cordis_permissions::PluginAuthority> {
    let allow: std::collections::BTreeSet<String> = ["event:query", "event:waterfall"]
        .into_iter()
        .chain(extra_allow.iter().copied())
        .map(str::to_owned)
        .collect();
    let policy = cordis_permissions::PermissionPolicyConfig {
        preset: cordis_permissions::PermissionPreset::Standard,
        allow,
        ..Default::default()
    };
    let grant = cordis_permissions::PermissionGrant::compile(
        plugin_id,
        &cordis_plugin_abi::v1::PermissionEntitlements::default(),
        None,
        &policy,
        cordis_plugin_abi::v1::ContainerDirs {
            data_dir: std::path::PathBuf::new(),
            cache_dir: std::path::PathBuf::new(),
            tmp_dir: std::path::PathBuf::new(),
        },
    )
    .expect("compile standard test grant");
    Arc::new(cordis_permissions::PluginAuthority::from_grant(grant))
}

use parking_lot::Mutex;

#[derive(Clone, Default)]
struct HostBridgeExecutor;

struct HostBridgeInstance {
    slot: Arc<Mutex<Option<ForeignContext>>>,
}

impl ForeignInstance for HostBridgeInstance {
    type Error = std::convert::Infallible;

    fn activate<'a>(
        &'a mut self,
        context: ForeignContext,
    ) -> cordis_executor::ExecutorFuture<'a, Result<(), Self::Error>> {
        let slot = Arc::clone(&self.slot);
        Box::pin(async move {
            context.bind_portable_execution_domain(
                cordis_core::__internal::PortableExecutionDomain::reentrant(),
            ).unwrap();
            *slot.lock() = Some(context);
            Ok(())
        })
    }

    fn close(self) -> cordis_executor::ExecutorFuture<'static, Result<(), Self::Error>> {
        Box::pin(async { Ok(()) })
    }
}

#[derive(Clone)]
struct CaptureContextDef(Arc<Mutex<Option<ForeignContext>>>);

impl PluginExecutor for HostBridgeExecutor {
    type Config = CaptureContextDef;
    type Definition = CaptureContextDef;
    type Instance = HostBridgeInstance;
    type Error = std::convert::Infallible;

    fn prepare(&self, config: Self::Config) -> Result<Self::Definition, Self::Error> {
        Ok(config)
    }

    fn instantiate<'a>(
        &'a self,
        definition: Self::Definition,
    ) -> cordis_executor::ExecutorFuture<'a, Result<Self::Instance, Self::Error>> {
        Box::pin(async move { Ok(HostBridgeInstance { slot: definition.0 }) })
    }
}

async fn capture_foreign_context(root: &CoreContext) -> (cordis_core::FiberHandle, ForeignContext) {
    let slot = Arc::new(Mutex::new(None));
    let plugin = ForeignPlugin::new("e4-host-bridge", Arc::new(HostBridgeExecutor));
    let input = plugin.prepare(CaptureContextDef(Arc::clone(&slot))).unwrap();
    let prepared = PreparedPlugin::from_input(plugin, input);
    let fiber = root.spawn(prepared).await.expect("spawn host bridge");
    let ctx = slot.lock().clone().expect("captured ForeignContext");
    (fiber, ctx)
}

/// Build a minimal raw-WIT Wasm Component implementing `cordis:plugin@0.2.0`.
///
/// - Registers `service_name` (must be exactly 9 bytes, e.g. `"wasm.hib1"`) in `activate()`.
/// - Tracks two mutable globals: `$rehydrated` (0 initially, set to 1 by `rehydrate()`)
///   and `$calls` (incremented on every `invoke-service`).
/// - `invoke-service` returns a 2-byte payload `[rehydrated as u8, calls as u8]`.
/// - When `export_rehydrate` is `true`, exports `rehydrate: func() -> result<_, plugin-error>`
///   on `cordis:plugin/guest@0.2.0` (which sets `$rehydrated = 1` without re-calling host
///   `provide-service`).
fn build_stateful_wit_component(service_name: &str, export_rehydrate: bool) -> Vec<u8> {
    assert_eq!(
        service_name.len(),
        9,
        "test helper expects a 9-byte service name"
    );

    let rehydrate_core_fn = if export_rehydrate {
        r#"
    (func (export "rehydrate") (result i32)
      (global.set $rehydrated (i32.const 1))
      (i32.store8 (i32.const 1120) (i32.const 0))
      (i32.const 1120)
    )
"#
    } else {
        ""
    };

    let rehydrate_lift = if export_rehydrate {
        r#"
  (func $l_rehydrate (result (result (error $t-plugin-error)))
    (canon lift (core func $guest_inst "rehydrate") (memory $mem) (realloc $realloc))
  )
"#
    } else {
        ""
    };

    let rehydrate_export = if export_rehydrate {
        r#"    (export "rehydrate" (func $l_rehydrate))"#
    } else {
        ""
    };

    let wat_src = format!(
        r#"
(component
  (import "cordis:plugin/types@0.3.0" (instance $types
    (type $d-codec (enum "json" "cbor" "rkyv" "postcard"))
    (export "codec" (type $i-codec (eq $d-codec)))
    (type $d-status-code (enum
      "ok" "invalid-arg" "not-found" "permission-denied" "timeout" "cancelled"
      "backpressure-full" "quota-exceeded" "draining" "internal" "abi-mismatch"
      "unavailable" "codec-unsupported" "polled-after-completion" "codec-changed"
    ))
    (export "status-code" (type $i-status-code (eq $d-status-code)))
    (type $d-event-role (enum "observer" "responder" "mapper" "around"))
    (export "event-role" (type $i-event-role (eq $d-event-role)))
    (type $d-close-reason (enum "dispose" "rollback" "cancel" "trap"))
    (export "close-reason" (type $i-close-reason (eq $d-close-reason)))
    (type $d-service-envelope (record (field "codec" $i-codec) (field "method" string) (field "payload" (list u8))))
    (export "service-envelope" (type $i-service-envelope (eq $d-service-envelope)))
    (type $d-event-envelope (record (field "codec" $i-codec) (field "event-name" string) (field "payload" (list u8))))
    (export "event-envelope" (type $i-event-envelope (eq $d-event-envelope)))
    (type $d-plugin-error (record (field "status" $i-status-code) (field "code" string) (field "message" string)))
    (export "plugin-error" (type $i-plugin-error (eq $d-plugin-error)))
    (type $d-plugin-descriptor (record
      (field "id" string)
      (field "name" string)
      (field "version" string)
      (field "codecs" (list $i-codec))
      (field "inject" (list string))
      (field "permissions-json" string)
      (field "locales" string)
    ))
    (export "plugin-descriptor" (type $i-plugin-descriptor (eq $d-plugin-descriptor)))
  ))

  (alias export $types "codec" (type $t-codec))
  (alias export $types "event-role" (type $t-event-role))
  (alias export $types "close-reason" (type $t-close-reason))
  (alias export $types "service-envelope" (type $t-service-envelope))
  (alias export $types "event-envelope" (type $t-event-envelope))
  (alias export $types "plugin-error" (type $t-plugin-error))
  (alias export $types "plugin-descriptor" (type $t-plugin-descriptor))

  (import "cordis:plugin/host@0.3.0" (instance $host
    (export "codec" (type $h-codec (eq $t-codec)))
    (export "service-envelope" (type $h-service-envelope (eq $t-service-envelope)))
    (export "event-envelope" (type $h-event-envelope (eq $t-event-envelope)))
    (export "plugin-error" (type $h-plugin-error (eq $t-plugin-error)))

    (export "registration" (type $h-reg (sub resource)))
    (export "context" (type $h-ctx (sub resource)))

    (export "[method]context.provide-service" (func
      (param "self" (borrow $h-ctx))
      (param "service-name" string)
      (param "contract-fingerprint" u64)
      (param "codecs" (list $h-codec))
      (param "callback-id" u32)
      (result (result (own $h-reg) (error $h-plugin-error)))
    ))
  ))

  (alias export $host "context" (type $t-ctx))

  (core module $mem_mod
    (memory (export "memory") 2)
    (global $bump (mut i32) (i32.const 4096))

    (func (export "cabi_realloc") (param $old i32) (param $old_len i32) (param $align i32) (param $new_len i32) (result i32)
      (local $ptr i32)
      (local.set $ptr (global.get $bump))
      (global.set $bump (i32.add (local.get $ptr) (i32.and (i32.add (local.get $new_len) (i32.const 7)) (i32.const -8))))
      (local.get $ptr)
    )
  )
  (core instance $mem_inst (instantiate $mem_mod))
  (alias core export $mem_inst "memory" (core memory $mem))
  (alias core export $mem_inst "cabi_realloc" (core func $realloc))

  (alias export $host "[method]context.provide-service" (func $f_provide_service))
  (core func $c_provide_service (canon lower (func $f_provide_service) (memory $mem) (realloc $realloc)))

  (core module $guest_mod
    (import "env" "memory" (memory 2))
    (import "host" "provide-service" (func $host_provide_service (param i32 i32 i32 i64 i32 i32 i32 i32)))

    (global $rehydrated (mut i32) (i32.const 0))
    (global $calls (mut i32) (i32.const 0))

    (data (i32.const 0) "e4-wit-plugin")
    (data (i32.const 20) "E4 WIT Plugin")
    (data (i32.const 40) "0.3.0")
    (data (i32.const 120) "{service_name}")
    (data (i32.const 160) "\00")
    (data (i32.const 180) "ping")

    (func (export "descriptor") (result i32)
      (i32.store (i32.const 600) (i32.const 0))
      (i32.store (i32.const 604) (i32.const 13))
      (i32.store (i32.const 608) (i32.const 20))
      (i32.store (i32.const 612) (i32.const 13))
      (i32.store (i32.const 616) (i32.const 40))
      (i32.store (i32.const 620) (i32.const 5))
      (i32.store (i32.const 624) (i32.const 160))
      (i32.store (i32.const 628) (i32.const 1))
      (i32.store (i32.const 632) (i32.const 0))
      (i32.store (i32.const 636) (i32.const 0))
      (i32.store (i32.const 640) (i32.const 0))
      (i32.store (i32.const 644) (i32.const 0))
      (i32.store (i32.const 648) (i32.const 0))
      (i32.store (i32.const 652) (i32.const 0))
      (i32.const 600)
    )

    (func (export "activate") (param $ctx i32) (param $codec i32) (param $cfg_ptr i32) (param $cfg_len i32) (result i32)
      (call $host_provide_service
        (local.get $ctx)
        (i32.const 120) (i32.const 9)
        (i64.const 0)
        (i32.const 160) (i32.const 1)
        (i32.const 1)
        (i32.const 800))
      (i32.store8 (i32.const 900) (i32.const 0))
      (i32.const 900)
    )

    (func (export "invoke-service")
      (param $cb_id i32)
      (param $codec i32)
      (param $method_ptr i32)
      (param $method_len i32)
      (param $payload_ptr i32)
      (param $payload_len i32)
      (result i32)
      (global.set $calls (i32.add (global.get $calls) (i32.const 1)))
      ;; Write 2-byte response payload [rehydrated, calls] at offset 940
      (i32.store8 (i32.const 940) (global.get $rehydrated))
      (i32.store8 (i32.const 941) (global.get $calls))
      ;; Return Ok(service-envelope) at retptr 960
      (i32.store8 (i32.const 960) (i32.const 0))
      (i32.store8 (i32.const 964) (local.get $codec))
      (i32.store (i32.const 968) (i32.const 180))
      (i32.store (i32.const 972) (i32.const 4))
      (i32.store (i32.const 976) (i32.const 940))
      (i32.store (i32.const 980) (i32.const 2))
      (i32.const 960)
    )

    (func (export "invoke-event")
      (param $cb_id i32)
      (param $codec i32)
      (param $name_ptr i32)
      (param $name_len i32)
      (param $payload_ptr i32)
      (param $payload_len i32)
      (result i32)
      (i32.store8 (i32.const 1024) (i32.const 0))
      (i32.store8 (i32.const 1028) (i32.const 0))
      (i32.const 1024)
    )

    (func (export "dispose") (param $reason i32) (result i32)
      (i32.store8 (i32.const 1100) (i32.const 0))
      (i32.const 1100)
    )
    {rehydrate_core_fn}
  )

  (core instance $guest_inst (instantiate $guest_mod
    (with "env" (instance (export "memory" (memory $mem))))
    (with "host" (instance
      (export "provide-service" (func $c_provide_service))
    ))
  ))

  (func $l_descriptor (result $t-plugin-descriptor)
    (canon lift (core func $guest_inst "descriptor") (memory $mem) (realloc $realloc))
  )
  (func $l_activate (param "ctx" (own $t-ctx)) (param "config-codec" $t-codec) (param "config" (list u8)) (result (result (error $t-plugin-error)))
    (canon lift (core func $guest_inst "activate") (memory $mem) (realloc $realloc))
  )
  (func $l_invoke_service (param "callback-id" u32) (param "request" $t-service-envelope) (result (result $t-service-envelope (error $t-plugin-error)))
    (canon lift (core func $guest_inst "invoke-service") (memory $mem) (realloc $realloc))
  )
  (func $l_invoke_event (param "callback-id" u32) (param "event" $t-event-envelope) (result (result (option $t-event-envelope) (error $t-plugin-error)))
    (canon lift (core func $guest_inst "invoke-event") (memory $mem) (realloc $realloc))
  )
  (func $l_dispose (param "reason" $t-close-reason) (result (result (error $t-plugin-error)))
    (canon lift (core func $guest_inst "dispose") (memory $mem) (realloc $realloc))
  )
  {rehydrate_lift}

  (instance $guest_export
    (export "context" (type $t-ctx))
    (export "codec" (type $t-codec))
    (export "close-reason" (type $t-close-reason))
    (export "service-envelope" (type $t-service-envelope))
    (export "event-envelope" (type $t-event-envelope))
    (export "plugin-descriptor" (type $t-plugin-descriptor))
    (export "plugin-error" (type $t-plugin-error))
    (export "descriptor" (func $l_descriptor))
    (export "activate" (func $l_activate))
    (export "invoke-service" (func $l_invoke_service))
    (export "invoke-event" (func $l_invoke_event))
    (export "dispose" (func $l_dispose))
    {rehydrate_export}
  )
  (export "cordis:plugin/guest@0.3.0" (instance $guest_export))
)
"#
    );

    wat::parse_str(&wat_src).expect("valid WIT component WAT")
}

#[tokio::test]
async fn infinite_loop_hard_traps_via_dual_threshold_epoch_callback_without_fuel() {
    // Verify default executor uses consume_fuel(false) and tight low-footprint caps.
    let default_exec = WasmtimeExecutor::new().expect("create default WasmtimeExecutor");
    assert!(
        default_exec.limits().fuel_budget.is_none(),
        "default WasmtimeExecutor must disable fuel consumption"
    );
    assert!(
        default_exec.limits().fuel_async_yield_interval.is_none(),
        "default WasmtimeExecutor must not require fuel async yield"
    );
    assert!(
        default_exec.limits().max_memory_bytes <= 2 * 1024 * 1024,
        "default low-footprint profile must enforce a 1-2 MiB linear memory cap"
    );

    let wat = r#"
        (module
            (memory (export "memory") 1)
            (func (export "cordis_alloc") (param i32) (result i32) (i32.const 1024))
            (func (export "cordis_free") (param i32 i32))
            (func (export "cordis_plugin_entry") (param i32 i32) (result i32)
                (loop $spin
                    (br $spin)
                )
                (i32.const 0)
            )
        )
    "#;
    let wasm = wat::parse_str(wat).expect("valid core wasm WAT");

    let limits = WasmResourceLimits {
        max_memory_bytes: 2 * 1024 * 1024,
        fuel_budget: None,
        fuel_async_yield_interval: None,
        epoch_deadline_ticks: Some(4),
        ..WasmResourceLimits::default()
    };
    let executor = WasmtimeExecutor::with_limits(limits)
        .expect("create epoch-interrupted executor")
        .with_soft_yield_ticks(1)
        .with_epoch_tick_interval(Duration::from_millis(5)).expect("epoch tick interval");

    let def = WasmComponentDefinition::from_bytes("e4.epoch.spin", "e4.epoch.spin", wasm)
        .expect("valid core wasm definition");
    let prepared = executor.prepare_plugin(def).expect("prepare plugin");

    let root = CoreContext::new();
    let err = tokio::time::timeout(Duration::from_secs(5), root.spawn(prepared))
        .await
        .expect("epoch deadline callback must terminate infinite loop promptly")
        .expect_err("infinite loop guest must hard-trap on epoch deadline");

    let msg = err.to_string();
    assert!(
        msg.contains("deadline exceeded") || msg.contains("epoch"),
        "expected epoch hard-deadline trap diagnostic, got: {msg}"
    );
    assert!(
        executor.current_epoch() >= 4,
        "mirrored epoch counter must have advanced at least 4 ticks, got {}",
        executor.current_epoch()
    );
    assert_eq!(
        executor.live_store_count(),
        0,
        "trapped Wasm Store must be dropped cleanly with zero leaks"
    );
    assert!(
        executor.metrics().snapshot().traps_total >= 1,
        "trap counter must record epoch hard-trap"
    );
}

#[tokio::test]
async fn cwasm_disk_cache_rejects_insecure_permissions_and_reloads_valid_entries() {
    let component_bytes: Arc<[u8]> = Arc::from(build_stateful_wit_component("wasm.cws1", false));

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;

        // 1. Insecure 0o777 and group-writable 0o770 directories must be rejected.
        let world_writable = tempfile::tempdir().expect("create temp dir");
        std::fs::set_permissions(
            world_writable.path(),
            std::fs::Permissions::from_mode(0o777),
        )
        .expect("chmod 0777");
        assert!(
            WasmtimeExecutor::validate_cwasm_cache_dir(world_writable.path()).is_err(),
            "0o777 cwasm cache directory must be rejected"
        );

        let group_writable = tempfile::tempdir().expect("create temp dir");
        std::fs::set_permissions(
            group_writable.path(),
            std::fs::Permissions::from_mode(0o770),
        )
        .expect("chmod 0770");
        assert!(
            WasmtimeExecutor::validate_cwasm_cache_dir(group_writable.path()).is_err(),
            "0o770 group-writable cwasm cache directory must be rejected"
        );

        // Executor configured with an insecure directory must reject disk cache
        // and safely fall back to fresh compilation.
        let insecure_exec = WasmtimeExecutor::new()
            .expect("create executor")
            .with_cwasm_cache_dir(world_writable.path());
        let _compiled = insecure_exec
            .get_or_compile_component(Arc::clone(&component_bytes))
            .await
            .expect("safe fallback to fresh compile on insecure cache dir");
        assert_eq!(insecure_exec.cwasm_cache_hits(), 0);
        assert!(
            insecure_exec.cwasm_cache_rejections() >= 1,
            "insecure cache dir must increment rejection counter"
        );
    }

    // 2. Hardened 0o700 cache directory populates atomically on miss and reloads
    //    across a second WasmtimeExecutor with matching compatibility hash.
    let cache_root = tempfile::tempdir().expect("create cache root");
    let hardened_dir = cache_root.path().join("cwasm-cache");
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&hardened_dir)
            .expect("create 0700 cache dir");
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(&hardened_dir).expect("create cache dir");
    }
    WasmtimeExecutor::validate_cwasm_cache_dir(&hardened_dir)
        .expect("0o700 cache dir must pass validation");

    let exec_a = WasmtimeExecutor::new()
        .expect("create executor A")
        .with_cwasm_cache_dir(&hardened_dir);
    let comp_a = exec_a
        .get_or_compile_component(Arc::clone(&component_bytes))
        .await
        .expect("compile component on engine A");
    assert_eq!(exec_a.cwasm_cache_misses(), 1);
    assert_eq!(exec_a.cwasm_cache_hits(), 0);
    assert_eq!(exec_a.cwasm_cache_rejections(), 0);
    drop(comp_a);

    // Verify a `.cwasm` file was persisted with owner-only permissions.
    let mut cwasm_files: Vec<_> = std::fs::read_dir(&hardened_dir)
        .expect("read cache dir")
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("cwasm"))
        .collect();
    assert_eq!(cwasm_files.len(), 1, "expected 1 persisted .cwasm entry");
    let cwasm_file = cwasm_files.pop().unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let mode = std::fs::symlink_metadata(&cwasm_file)
            .expect("stat cwasm")
            .mode()
            & 0o777;
        assert_eq!(
            mode & 0o077,
            0,
            "persisted .cwasm file must be owner-only, got {mode:#05o}"
        );
    }

    // Engine B (separate Engine, matching compatibility hash) must hit the disk cache.
    let exec_b = WasmtimeExecutor::new()
        .expect("create executor B")
        .with_cwasm_cache_dir(&hardened_dir);
    let def_b = WasmComponentDefinition::from_bytes(
        "e4.cwasm.reload",
        "e4.cwasm.reload",
        component_bytes.to_vec(),
    )
    .expect("valid component def")
    .with_authority(standard_test_authority("e4.cwasm.reload", &[]));
    let prepared_b = exec_b.prepare_plugin(def_b).expect("prepare plugin B");
    let root = CoreContext::new();
    let handle = root.spawn(prepared_b).await.expect("spawn from .cwasm cache");
    assert_eq!(
        exec_b.cwasm_cache_hits(),
        1,
        "second engine with matching compatibility hash must deserialize from .cwasm cache"
    );
    assert_eq!(exec_b.cwasm_cache_rejections(), 0);

    // Verify the deserialized component actually executes its service cleanly.
    let (_bridge_fiber, host_ctx) = capture_foreign_context(&root).await;
    let contract = PortableContract::new("cordis.portable", "codec-v1", "wasm.cws1", "1.0.0", [0u8; 32])
        .expect("valid contract");
    let svc = bind_codec_service(
        &host_ctx,
        &ServiceName::new("wasm.cws1"),
        &contract,
        &CodecSet::new([CodecId::Json]),
    )
    .await
    .expect("bind service from deserialized component");
    let reply = svc.call("ping", b"{}".to_vec()).await.expect("invoke service");
    assert_eq!(reply, vec![0, 1]);

    handle.dispose().await.expect("dispose reloaded plugin");
    assert_eq!(exec_b.live_store_count(), 0);

    // 3. Relaxing file permissions on the cached `.cwasm` file must cause Engine C
    //    to reject deserialization and safely fall back to fresh compilation.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&cwasm_file, std::fs::Permissions::from_mode(0o644))
            .expect("chmod 0644 on cwasm file");
        let exec_c = WasmtimeExecutor::new()
            .expect("create executor C")
            .with_cwasm_cache_dir(&hardened_dir);
        let _comp_c = exec_c
            .get_or_compile_component(Arc::clone(&component_bytes))
            .await
            .expect("safe fallback on insecure .cwasm file");
        assert_eq!(exec_c.cwasm_cache_hits(), 0);
        assert!(exec_c.cwasm_cache_rejections() >= 1);
    }
}

#[tokio::test]
async fn content_hash_weak_dedup_shares_compiled_component_and_releases_on_drop() {
    let executor = WasmtimeExecutor::new().expect("create executor");
    let bytes: Arc<[u8]> = Arc::from(build_stateful_wit_component("wasm.ded1", false));

    assert_eq!(executor.cached_component_count(), 0);

    let comp1 = executor
        .get_or_compile_component(Arc::clone(&bytes))
        .await
        .expect("first compile");
    assert_eq!(executor.cached_component_count(), 1);

    let comp2 = executor
        .get_or_compile_component(Arc::clone(&bytes))
        .await
        .expect("second compile should hit Weak<Component> dedup cache");
    assert!(
        Arc::ptr_eq(&comp1, &comp2),
        "identical Wasm bytes must share one compiled Arc<Component>"
    );
    assert_eq!(executor.cached_component_count(), 1);

    drop(comp1);
    assert_eq!(
        executor.cached_component_count(),
        1,
        "component must remain cached while one Arc<Component> is still alive"
    );

    drop(comp2);
    assert_eq!(
        executor.cached_component_count(),
        0,
        "Weak<Component> dedup entry must release once all instances drop"
    );
}

#[tokio::test]
async fn opt_in_hibernation_and_rehydrate_preserves_host_bindings_while_protecting_stateful_plugins() {
    let executor = WasmtimeExecutor::new().expect("create executor");
    let root = CoreContext::new();

    // 1. Opt-in hibernatable plugin WITH WIT `rehydrate()` export.
    let hib_bytes = build_stateful_wit_component("wasm.hib1", true);
    let hib_def = WasmComponentDefinition::from_bytes("e4.hibernatable", "e4.hibernatable", hib_bytes)
        .expect("valid hibernatable def")
        .with_authority(standard_test_authority("e4.hibernatable", &[]))
        .with_hibernatable(true);

    // 2. Non-hibernatable stateful plugin (default `hibernatable = false`).
    let stateful_bytes = build_stateful_wit_component("wasm.stf1", true);
    let stateful_def =
        WasmComponentDefinition::from_bytes("e4.stateful", "e4.stateful", stateful_bytes)
            .expect("valid stateful def")
            .with_authority(standard_test_authority("e4.stateful", &[]));

    // 3. Plugin declaring `hibernatable = true` WITHOUT exporting `rehydrate()` — must NOT be evicted.
    let no_rehydrate_bytes = build_stateful_wit_component("wasm.nrh1", false);
    let no_rehydrate_def =
        WasmComponentDefinition::from_bytes("e4.no-rehydrate", "e4.no-rehydrate", no_rehydrate_bytes)
            .expect("valid no-rehydrate def")
            .with_authority(standard_test_authority("e4.no-rehydrate", &[]))
            .with_hibernatable(true);

    let hib_handle = root
        .spawn(executor.prepare_plugin(hib_def).expect("prepare hib"))
        .await
        .expect("spawn hib");
    let stateful_handle = root
        .spawn(
            executor
                .prepare_plugin(stateful_def)
                .expect("prepare stateful"),
        )
        .await
        .expect("spawn stateful");
    let no_rehydrate_handle = root
        .spawn(
            executor
                .prepare_plugin(no_rehydrate_def)
                .expect("prepare no_rehydrate"),
        )
        .await
        .expect("spawn no_rehydrate");

    assert_eq!(executor.live_store_count(), 3);
    assert_eq!(executor.hibernated_plugin_count(), 0);

    let (_bridge_fiber, host_ctx) = capture_foreign_context(&root).await;
    let hib_contract = PortableContract::new("cordis.portable", "codec-v1", "wasm.hib1", "1.0.0", [0u8; 32])
        .expect("valid contract");
    let stf_contract = PortableContract::new("cordis.portable", "codec-v1", "wasm.stf1", "1.0.0", [0u8; 32])
        .expect("valid contract");
    let nrh_contract = PortableContract::new("cordis.portable", "codec-v1", "wasm.nrh1", "1.0.0", [0u8; 32])
        .expect("valid contract");
    let hib_svc = bind_codec_service(
        &host_ctx,
        &ServiceName::new("wasm.hib1"),
        &hib_contract,
        &CodecSet::new([CodecId::Json]),
    )
    .await
    .expect("bind hibernatable service");
    let stateful_svc = bind_codec_service(
        &host_ctx,
        &ServiceName::new("wasm.stf1"),
        &stf_contract,
        &CodecSet::new([CodecId::Json]),
    )
    .await
    .expect("bind stateful service");
    let no_rehydrate_svc = bind_codec_service(
        &host_ctx,
        &ServiceName::new("wasm.nrh1"),
        &nrh_contract,
        &CodecSet::new([CodecId::Json]),
    )
    .await
    .expect("bind no-rehydrate service");

    // Pre-hibernation calls: all 3 are freshly activated (`rehydrated = 0`, `calls = 1`).
    assert_eq!(hib_svc.call("ping", b"{}".to_vec()).await.unwrap(), vec![0, 1]);
    assert_eq!(
        stateful_svc.call("ping", b"{}".to_vec()).await.unwrap(),
        vec![0, 1]
    );
    assert_eq!(
        no_rehydrate_svc.call("ping", b"{}".to_vec()).await.unwrap(),
        vec![0, 1]
    );

    // Trigger idle hibernation: ONLY the opt-in plugin with `rehydrate()` is evicted.
    let evicted = executor.hibernate_idle_plugins(Duration::ZERO).await;
    assert_eq!(
        evicted, 1,
        "only plugins with hibernatable=true AND WIT rehydrate() may be hibernated"
    );
    assert_eq!(executor.live_store_count(), 2);
    assert_eq!(executor.hibernated_plugin_count(), 1);

    // Non-hibernatable stateful plugin and plugin without `rehydrate()` kept their in-memory state.
    assert_eq!(
        stateful_svc.call("ping", b"{}".to_vec()).await.unwrap(),
        vec![0, 2],
        "non-hibernatable stateful plugin must NEVER be evicted"
    );
    assert_eq!(
        no_rehydrate_svc.call("ping", b"{}".to_vec()).await.unwrap(),
        vec![0, 2],
        "plugin without WIT rehydrate() must NEVER be evicted"
    );

    // Invoking the hibernated plugin's existing host service binding wakes it via `rehydrate()`.
    assert_eq!(
        hib_svc.call("ping", b"{}".to_vec()).await.unwrap(),
        vec![1, 1],
        "waking hibernated plugin must invoke rehydrate() and preserve host service bindings"
    );
    assert_eq!(executor.live_store_count(), 3);
    assert_eq!(executor.hibernated_plugin_count(), 0);

    // Subsequent call runs against the now-live rehydrated Store.
    assert_eq!(hib_svc.call("ping", b"{}".to_vec()).await.unwrap(), vec![1, 2]);

    // Second hibernate -> wake cycle works cleanly as well.
    assert_eq!(executor.hibernate_idle_plugins(Duration::ZERO).await, 1);
    assert_eq!(executor.live_store_count(), 2);
    assert_eq!(hib_svc.call("ping", b"{}".to_vec()).await.unwrap(), vec![1, 1]);

    hib_handle.dispose().await.expect("dispose hib");
    stateful_handle.dispose().await.expect("dispose stateful");
    no_rehydrate_handle
        .dispose()
        .await
        .expect("dispose no_rehydrate");
    assert_eq!(executor.live_store_count(), 0);
    assert_eq!(executor.hibernated_plugin_count(), 0);
}
