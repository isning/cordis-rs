//! 1,000-Plugin Mixed Integration & `< 100 MB` RSS Gate (`#29` Phase 4 S2).
//!
//! Mounts **1,000 active plugins** simultaneously in a single `cordis-core` `Context` host:
//! - **350 Static Rust** plugins (services + event observers)
//! - **250 Native Stabby** plugins (`StabbyExecutor` backed by a `RuntimeStore` `PreloadedRuntime` lease)
//! - **120 Live Wasm** plugins (`WasmtimeExecutor` with `Weak<Component>` dedup, tight `WasmResourceLimits`, and `epoch_interruption`)
//! - **160 Hibernated Wasm** plugins (loaded in batches of 16, hibernated immediately via `hibernate_idle_plugins`)
//! - **120 Native C-ABI** plugins (`CAbiExecutor` sharing 1 `Arc<LoadedCAbiLibrary>`)
//! - **0 `embedded_bun` domains started**
//!
//! Runs high-frequency cross-plugin RPC calls and event dispatches across all lanes,
//! reads live `/proc/self/status` `VmRSS` on Linux, asserts steady-state `VmRSS < 100 MB`
//! (`102,400 KiB`), and prints the exact measured `VmRSS` in MiB.

use std::borrow::Cow;
use std::env::consts::{DLL_PREFIX, DLL_SUFFIX};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use cordis_core::event::{
    Event, OpaqueWirePayload, QueryOutcome, Routing, WireBytes, observer_sync,
};
use cordis_core::service::{PortableContract, Service, ServiceName};
use cordis_core::{Context as CoreContext, FiberState, Plugin, PreparedPlugin};
use cordis_executor::{
    AbiHashInputs, CAbiDefinition, CAbiExecutor, CAbiUnloadPolicy, CodecId, CodecSet,
    ForeignContext, ForeignInstance, ForeignPlugin, NativeAbiTable, PluginExecutor, RuntimeArchive,
    RuntimeDeps, RuntimeStore, StabbyExecutor, StabbyUnloadPolicy, StagePolicy,
    WasmComponentDefinition, WasmResourceLimits, WasmtimeExecutor, bind_codec_service,
    install_native_bridge,
};
use cordis_loader::routing::HostRuntimeEnv;
use parking_lot::Mutex;
use serde_json::json;

fn standard_gate_authority(plugin_id: &str) -> Arc<cordis_permissions::PluginAuthority> {
    let policy = cordis_permissions::PermissionPolicyConfig {
        preset: cordis_permissions::PermissionPreset::Standard,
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
    .expect("compile standard gate authority");
    Arc::new(cordis_permissions::PluginAuthority::from_grant(grant))
}

const STATIC_COUNT: usize = 350;
const NATIVE_COUNT: usize = 250;
const WASM_LIVE_COUNT: usize = 120;
const WASM_HIBERNATED_COUNT: usize = 160;
const WASM_HIBERNATE_BATCH: usize = 16;
const C_ABI_COUNT: usize = 120;
const TOTAL_PLUGINS: usize =
    STATIC_COUNT + NATIVE_COUNT + WASM_LIVE_COUNT + WASM_HIBERNATED_COUNT + C_ABI_COUNT;
const RSS_BUDGET_KIB: u64 = 100 * 1024; // 100 MiB = 102,400 KiB

// --- Static Rust plugin & service ---

#[derive(Clone)]
struct StaticEchoService {
    id: usize,
    hits: Arc<AtomicUsize>,
}

impl Service for StaticEchoService {
    const NAME: &'static str = "gate.static.echo";
}

impl StaticEchoService {
    fn ping(&self, seq: usize) -> usize {
        self.hits.fetch_add(1, Ordering::Relaxed);
        self.id.wrapping_add(seq)
    }
}

struct GateTickEvent;

impl Event for GateTickEvent {
    const NAME: &'static str = "gate.tick";
    type Args = usize;
    type Output = ();
}

#[derive(Clone)]
struct StaticGatePlugin {
    idx: usize,
    provide_root_service: bool,
    service_hits: Arc<AtomicUsize>,
    event_hits: Arc<AtomicUsize>,
}

impl Plugin for StaticGatePlugin {
    type Config = ();
    type Input = ();
    type PrepareError = std::convert::Infallible;
    type ApplyError = std::convert::Infallible;

    fn name(&self) -> Cow<'_, str> {
        Cow::Borrowed("gate.static")
    }

    fn prepare(&self, _: ()) -> Result<(), Self::PrepareError> {
        Ok(())
    }

    async fn apply(&self, ctx: CoreContext, _: &()) -> Result<(), Self::ApplyError> {
        let idx = self.idx;
        let provide_root_service = self.provide_root_service;
        let service_hits = Arc::clone(&self.service_hits);
        let event_hits = Arc::clone(&self.event_hits);
        if provide_root_service {
            let _ = ctx.provide(Arc::new(StaticEchoService {
                id: idx,
                hits: service_hits,
            }));
        }
        let _ = ctx.on::<GateTickEvent, _>(observer_sync(move |_ctx, seq: usize| {
            let _ = seq;
            event_hits.fetch_add(1, Ordering::Relaxed);
            Ok::<(), std::convert::Infallible>(())
        }));
        Ok(())
    }
}

// --- Host ForeignContext capture bridge for calling Wasm portable services ---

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
            context
                .bind_portable_execution_domain(
                    cordis_core::__internal::PortableExecutionDomain::reentrant(),
                )
                .unwrap();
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

// --- Shared WIT Wasm component (identical bytes across all 120 Wasm plugins -> 100% Weak<Component> dedup) ---

fn build_dedup_wit_component() -> Vec<u8> {
    let wat_src = r#"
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

    (global $calls (mut i32) (i32.const 0))

    (data (i32.const 0) "gate-wasm-plugin")
    (data (i32.const 20) "Gate Wasm Plugin")
    (data (i32.const 40) "0.3.0")
    (data (i32.const 160) "\00")
    (data (i32.const 180) "ping")

    (func (export "descriptor") (result i32)
      (i32.store (i32.const 600) (i32.const 0))
      (i32.store (i32.const 604) (i32.const 16))
      (i32.store (i32.const 608) (i32.const 20))
      (i32.store (i32.const 612) (i32.const 16))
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

    ;; Uses the passed config UTF-8 bytes directly as the unique service name!
    (func (export "activate") (param $ctx i32) (param $codec i32) (param $cfg_ptr i32) (param $cfg_len i32) (result i32)
      (call $host_provide_service
        (local.get $ctx)
        (local.get $cfg_ptr) (local.get $cfg_len)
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
      (i32.store8 (i32.const 940) (global.get $calls))
      (i32.store8 (i32.const 960) (i32.const 0))
      (i32.store8 (i32.const 964) (local.get $codec))
      (i32.store (i32.const 968) (i32.const 180))
      (i32.store (i32.const 972) (i32.const 4))
      (i32.store (i32.const 976) (i32.const 940))
      (i32.store (i32.const 980) (i32.const 1))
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

    (func (export "rehydrate") (result i32)
      (i32.store8 (i32.const 1120) (i32.const 0))
      (i32.const 1120)
    )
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
  (func $l_rehydrate (result (result (error $t-plugin-error)))
    (canon lift (core func $guest_inst "rehydrate") (memory $mem) (realloc $realloc))
  )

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
    (export "rehydrate" (func $l_rehydrate))
  )
  (export "cordis:plugin/guest@0.3.0" (instance $guest_export))
)
"#;
    wat::parse_str(wat_src).expect("valid dedup WIT component WAT")
}

// --- Native fixture builder ---

fn build_executor_fixture(dir_name: &str, crate_stem: &str) -> PathBuf {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../cordis-executor/fixtures")
        .join(dir_name)
        .join("Cargo.toml");
    let target_root = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target"));
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let status = Command::new(cargo)
        .args(["build", "--offline", "--manifest-path"])
        .arg(&manifest)
        .arg("--target-dir")
        .arg(&target_root)
        .status()
        .expect("invoke cargo build for native fixture");
    assert!(status.success(), "building fixture `{dir_name}` failed");

    let mut target_dir = target_root;
    if let Some(build_target) = std::env::var_os("CARGO_BUILD_TARGET")
        && !build_target.is_empty()
    {
        target_dir.push(build_target);
    }
    target_dir.push("debug");
    let path = target_dir.join(format!("{DLL_PREFIX}{crate_stem}{DLL_SUFFIX}"));
    assert!(path.exists(), "expected cdylib at {}", path.display());
    path
}

fn lifecycle_so_path() -> PathBuf {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| {
        build_executor_fixture("stabby-lifecycle-fixture", "stabby_lifecycle_fixture")
    })
    .clone()
}

fn provider_so_path() -> PathBuf {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| {
        build_executor_fixture("stabby-provider-fixture", "stabby_provider_fixture")
    })
    .clone()
}

fn c_abi_so_path() -> PathBuf {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| build_executor_fixture("c-abi-rss-fixture", "c_abi_rss_fixture"))
        .clone()
}

fn find_host_libstd() -> PathBuf {
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let out = Command::new(rustc)
        .args(["--print", "target-libdir"])
        .output()
        .expect("invoke rustc --print target-libdir");
    assert!(out.status.success());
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
    panic!("could not locate host libstd in {}", libdir.display());
}

/// Reads live `VmRSS` in KiB from `/proc/self/status` on Linux.
#[cfg(target_os = "linux")]
fn read_proc_self_vm_rss_kib() -> u64 {
    let status = fs::read_to_string("/proc/self/status").expect("read /proc/self/status");
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            let num = rest.split_whitespace().next().expect("VmRSS numeric value");
            return num.parse::<u64>().expect("parse VmRSS KiB");
        }
    }
    panic!("VmRSS line not found in /proc/self/status");
}

#[tokio::test]
async fn thousand_plugin_mixed_polyglot_host_stays_under_100mb_rss() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = CoreContext::new();
    let _bridge = install_native_bridge(&root).expect("install native bridge");

    // Capture a ForeignContext handle for invoking Wasm portable services.
    let bridge_slot = Arc::new(Mutex::new(None));
    let bridge_plugin = ForeignPlugin::new("gate-host-bridge", Arc::new(HostBridgeExecutor));
    let bridge_input = bridge_plugin
        .prepare(CaptureContextDef(Arc::clone(&bridge_slot)))
        .unwrap();
    let bridge_fiber = root
        .spawn(PreparedPlugin::from_input(bridge_plugin, bridge_input))
        .await
        .expect("spawn host bridge");
    let foreign_ctx = bridge_slot.lock().clone().expect("captured ForeignContext");

    let mut handles = Vec::with_capacity(TOTAL_PLUGINS);
    let static_service_hits = Arc::new(AtomicUsize::new(0));
    let static_event_hits = Arc::new(AtomicUsize::new(0));

    // =========================================================================
    // Tier 1: 350 Static Rust plugins
    // =========================================================================
    for i in 0..STATIC_COUNT {
        let plugin = StaticGatePlugin {
            idx: i,
            provide_root_service: i == 0,
            service_hits: Arc::clone(&static_service_hits),
            event_hits: Arc::clone(&static_event_hits),
        };
        let prepared = PreparedPlugin::from_input(plugin, ());
        let fiber = root.spawn(prepared).await.expect("spawn static plugin");
        assert_eq!(fiber.ready().await.unwrap(), FiberState::Active);
        handles.push(fiber);
    }

    // =========================================================================
    // Tier 2: 250 Native plugins (shared RuntimeStore PreloadedRuntime + Stabby)
    // =========================================================================
    let store = RuntimeStore::new(tmp.path().join("runtime_store"));
    let host_std = find_host_libstd();
    let std_name = host_std.file_name().unwrap().to_string_lossy().into_owned();
    let std_bytes = fs::read(&host_std).expect("read host libstd");
    #[cfg(target_os = "linux")]
    let std_soname = cordis_executor::runtime_store::read_elf_soname(&std_bytes)
        .unwrap_or_else(|| std_name.clone());
    #[cfg(not(target_os = "linux"))]
    let std_soname = std_name.clone();

    let abi_hash = AbiHashInputs {
        rustc_version: "rustc 1.98.1".to_owned(),
        std_svh: "gate-shared".to_owned(),
        target_triple: cordis_bundle::TargetTriple::host(),
        panic_mode: "unwind".to_owned(),
        sdk_lockfile_sha256: "f".repeat(64),
    }
    .compute_abi_hash();
    let mut rt_arch = RuntimeArchive::new(&abi_hash).unwrap();
    let std_rel = cordis_bundle::SafeRelPath::parse(&std_name).unwrap();
    rt_arch.add_file(std_rel.clone(), std_bytes).unwrap();
    let (rt_bytes, rt_sha) = rt_arch.encode().unwrap();
    let rt_mirror = tmp.path().join("shared_rt.cordisrt");
    fs::write(&rt_mirror, &rt_bytes).unwrap();
    let rt_deps = RuntimeDeps {
        abi_hash,
        bundle_sha256: rt_sha,
        soname: std_soname,
        filename: std_rel,
        sdk_soname: None,
        sdk_filename: None,
        url: Some(format!("file://{}", rt_mirror.display())),
    };
    store
        .install_verified_bytes(&rt_deps, &rt_bytes)
        .expect("install shared native runtime");
    let preloaded_rt = store
        .preload(&rt_deps)
        .expect("preload shared native runtime");

    let shared_native_table = Arc::new(NativeAbiTable::new());
    let native_provider_exec = Arc::new(
        StabbyExecutor::load_with_runtime(
            provider_so_path(),
            StabbyUnloadPolicy::RetainMapping,
            Arc::clone(&preloaded_rt),
        )
        .expect("load stabby provider")
        .with_native_abi_table(Arc::clone(&shared_native_table))
        .with_authority({
            let policy = cordis_permissions::PermissionPolicyConfig {
                preset: cordis_permissions::PermissionPreset::Standard,
                ..Default::default()
            };
            let grant = cordis_permissions::PermissionGrant::compile(
                "gate.native.provider",
                &cordis_permissions::PermissionEntitlements::default(),
                None,
                &policy,
                cordis_permissions::ContainerDirs::new("", "", ""),
            )
            .expect("compile standard gate authority");
            Arc::new(cordis_permissions::PluginAuthority::from_grant(grant))
        }),
    );
    let native_lifecycle_exec = Arc::new(
        StabbyExecutor::load_with_runtime(
            lifecycle_so_path(),
            StabbyUnloadPolicy::RetainMapping,
            Arc::clone(&preloaded_rt),
        )
        .expect("load stabby lifecycle")
        .with_native_abi_table(Arc::clone(&shared_native_table)),
    );

    // 1 Native provider + 249 Native lifecycle instances = 250 active Native plugins
    let dev_null = if cfg!(windows) { "NUL" } else { "/dev/null" };
    let provider_fiber = root
        .spawn(
            native_provider_exec
                .prepare_plugin(json!({
                    "tag": "gate-native",
                    "log_path": dev_null,
                    "global_events": false
                }))
                .expect("prepare native provider"),
        )
        .await
        .expect("spawn native provider");
    assert_eq!(provider_fiber.ready().await.unwrap(), FiberState::Active);
    handles.push(provider_fiber);

    for i in 1..NATIVE_COUNT {
        let fiber = root
            .spawn(
                native_lifecycle_exec
                    .prepare_plugin(json!({
                        "label": format!("n{i:03}"),
                        "log_path": dev_null
                    }))
                    .expect("prepare native lifecycle plugin"),
            )
            .await
            .expect("spawn native lifecycle plugin");
        assert_eq!(fiber.ready().await.unwrap(), FiberState::Active);
        handles.push(fiber);
    }

    // =========================================================================
    // Tier 3: 120 Live Wasm plugins (Weak<Component> dedup + tight StoreLimits + epoch_interruption)
    // =========================================================================
    let wasm_limits = WasmResourceLimits {
        max_memory_bytes: 256 * 1024, // 256 KiB tight cap per Wasm plugin
        max_table_elements: 256,
        max_instances: 4,
        max_tables: 4,
        max_memories: 2,
        max_resource_table_entries: 1024,
        fuel_budget: None,
        fuel_async_yield_interval: None,
        epoch_deadline_ticks: Some(200),
        allocation_mode: Default::default(),
    };
    let wasm_exec =
        Arc::new(WasmtimeExecutor::with_limits(wasm_limits).expect("create WasmtimeExecutor"));
    let shared_wasm_bytes = build_dedup_wit_component();
    for i in 0..WASM_LIVE_COUNT {
        let svc_name = format!("wasm.s{i:03}");
        let def = WasmComponentDefinition::from_bytes(
            format!("gate.wasm.live.{i:03}"),
            format!("gate.wasm.live.{i:03}"),
            shared_wasm_bytes.clone(),
        )
        .expect("create WasmComponentDefinition")
        .with_authority(standard_gate_authority(&format!("gate.wasm.live.{i:03}")))
        .with_hibernatable(false)
        .with_config(CodecId::Json, svc_name.into_bytes());
        let prepared = wasm_exec
            .prepare_plugin(def)
            .expect("prepare live Wasm component");
        let fiber = root.spawn(prepared).await.expect("spawn live Wasm plugin");
        assert_eq!(fiber.ready().await.unwrap(), FiberState::Active);
        handles.push(fiber);
    }

    // =========================================================================
    // Tier 4: 160 Hibernated Wasm plugins (16/batch, hibernate immediately)
    // =========================================================================
    for batch_start in (0..WASM_HIBERNATED_COUNT).step_by(WASM_HIBERNATE_BATCH) {
        let batch_end = (batch_start + WASM_HIBERNATE_BATCH).min(WASM_HIBERNATED_COUNT);
        for i in batch_start..batch_end {
            let svc_name = format!("wasm.h{i:03}");
            let def = WasmComponentDefinition::from_bytes(
                format!("gate.wasm.hib.{i:03}"),
                format!("gate.wasm.hib.{i:03}"),
                shared_wasm_bytes.clone(),
            )
            .expect("create hibernatable WasmComponentDefinition")
            .with_authority(standard_gate_authority(&format!("gate.wasm.hib.{i:03}")))
            .with_hibernatable(true)
            .with_config(CodecId::Json, svc_name.into_bytes());
            let prepared = wasm_exec
                .prepare_plugin(def)
                .expect("prepare hibernatable Wasm component");
            let fiber = root
                .spawn(prepared)
                .await
                .expect("spawn hibernatable Wasm plugin");
            assert_eq!(fiber.ready().await.unwrap(), FiberState::Active);
            handles.push(fiber);
        }
        let evicted = wasm_exec.hibernate_idle_plugins(Duration::ZERO).await;
        assert_eq!(
            evicted,
            batch_end - batch_start,
            "every plugin in the hibernatable batch must hibernate immediately"
        );
    }
    assert_eq!(
        wasm_exec.hibernated_plugin_count(),
        WASM_HIBERNATED_COUNT,
        "all 160 hibernatable Wasm plugins must be in hibernated state"
    );
    // Verify Weak<Component> deduplication compiled the shared Wasm component exactly once!
    assert_eq!(
        wasm_exec.cached_component_count(),
        1,
        "all 280 Wasm plugins (120 live + 160 hibernated) must share 1 deduplicated Weak<Component>"
    );

    // =========================================================================
    // Tier 5: 120 C-ABI plugins (shared Arc<LoadedCAbiLibrary>) + 0 embedded_bun domains
    // =========================================================================
    let c_abi_exec = Arc::new(CAbiExecutor::new());
    let shared_c_abi_lib = CAbiExecutor::load_library(
        c_abi_so_path(),
        StagePolicy::StageCopy,
        CAbiUnloadPolicy::RetainMapping,
    )
    .expect("load shared C-ABI fixture once");
    for i in 0..C_ABI_COUNT {
        let def =
            CAbiDefinition::from_loaded(format!("gate.cabi.{i:03}"), Arc::clone(&shared_c_abi_lib))
                .with_authority(standard_gate_authority(&format!("gate.cabi.{i:03}")))
                .with_config_bytes(b"{}".to_vec());
        let prepared = c_abi_exec
            .prepare_plugin(def)
            .expect("prepare C-ABI plugin");
        let fiber = root.spawn(prepared).await.expect("spawn C-ABI plugin");
        assert_eq!(fiber.ready().await.unwrap(), FiberState::Active);
        handles.push(fiber);
    }

    let host_env = HostRuntimeEnv::new();
    assert_eq!(handles.len(), TOTAL_PLUGINS);
    assert_eq!(c_abi_exec.live_instance_count(), C_ABI_COUNT);
    assert_eq!(
        host_env.embedded_bun_domains_started(),
        0,
        "Default <100MB profile MUST start 0 embedded_bun domains"
    );

    // =========================================================================
    // High-frequency cross-plugin RPC calls & event dispatches across all 4 tiers
    // =========================================================================
    // 1. Static Rust service RPCs (1,400 calls)
    let static_svc = root
        .try_service::<StaticEchoService>()
        .expect("static service must be active");
    for seq in 0..(STATIC_COUNT * 4) {
        assert_eq!(static_svc.ping(seq), seq);
    }
    assert_eq!(
        static_service_hits.load(Ordering::Relaxed),
        STATIC_COUNT * 4
    );

    // 2. High-frequency event fanout across 350 Static observers (10 dispatches = 3,500 deliveries)
    for seq in 0..10usize {
        root.emit_parallel::<GateTickEvent>(Routing::Unscoped, seq)
            .await
            .expect("parallel GateTickEvent");
    }
    assert_eq!(static_event_hits.load(Ordering::Relaxed), STATIC_COUNT * 10);

    // 3. Cross-plugin RPC into Native Stabby provider via wire query seam
    let query_outcome = root
        .query_wire(
            "sdk.interop.query",
            Routing::Unscoped,
            OpaqueWirePayload {
                codec: cordis_core::event::WireCodecId::from_bit(
                    cordis_plugin_abi::c_abi_v1::CODEC_JSON,
                )
                .expect("valid JSON codec"),
                bytes: WireBytes::Shared(Arc::from(&br#"{"text":"ping:42"}"#[..])),
                origin_tag: None,
            },
        )
        .await
        .expect("wire query into native Stabby provider");
    assert!(
        matches!(query_outcome, QueryOutcome::Answer(_)),
        "native Stabby provider must respond to wire query"
    );

    // 4. Cross-plugin RPC into Wasm services (all 120 Wasm plugins x 2 calls = 240 Wasm RPCs)
    for i in 0..WASM_LIVE_COUNT {
        let svc_str = format!("wasm.s{i:03}");
        let wasm_contract =
            PortableContract::new("cordis.portable", "codec-v1", &svc_str, "1.0.0", [0u8; 32])
                .expect("valid PortableContract");
        let svc_name = ServiceName::from(svc_str);
        let bound = bind_codec_service(
            &foreign_ctx,
            &svc_name,
            &wasm_contract,
            &CodecSet::new([CodecId::Json]),
        )
        .await
        .expect("bind Wasm service");
        for call_n in 1u8..=2u8 {
            let resp = bound
                .call("ping", b"{}".to_vec())
                .await
                .expect("Wasm RPC must succeed");
            assert_eq!(resp, vec![call_n]);
        }
    }

    // =========================================================================
    // Measure steady-state live VmRSS on Linux and enforce `< 100 MB` gate
    // =========================================================================
    #[cfg(target_os = "linux")]
    {
        let rss_kib = read_proc_self_vm_rss_kib();
        let rss_mib = rss_kib as f64 / 1024.0;
        println!(
            "[1,000-Plugin RSS Gate] active_plugins={} (350 static + 250 stabby + 120 live wasm + 160 hibernated wasm + 120 c-abi, {} embedded_bun) | VmRSS = {} KiB ({:.2} MiB) | Budget < 100.00 MiB",
            handles.len(),
            host_env.embedded_bun_domains_started(),
            rss_kib,
            rss_mib
        );
        assert!(
            rss_kib < RSS_BUDGET_KIB,
            "1,000-plugin steady-state VmRSS {rss_kib} KiB ({rss_mib:.2} MiB) exceeded 100 MiB ({RSS_BUDGET_KIB} KiB) gate!"
        );
    }

    // Clean disposal of all 1,000 plugins + host bridge
    for fiber in handles.into_iter().rev() {
        let _ = fiber.dispose().await;
    }
    let _ = bridge_fiber.dispose().await;
}
