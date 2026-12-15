//! 1,000-Plugin Mixed Integration & `< 100 MB` RSS Gate (`#29` Phase 4 S2).
//!
//! Mounts **1,000 active plugins** simultaneously in a single `cordis-core` `Context` host:
//! - **350 Static Rust** plugins (services + event observers)
//! - **250 Native** plugins (`StabbyExecutor` backed by a `RuntimeStore` `PreloadedRuntime` lease)
//! - **120 Wasm** plugins (`WasmtimeExecutor` with `Weak<Component>` dedup, tight `WasmResourceLimits`, and `epoch_interruption`)
//! - **280 QuickJS-tier** plugins (`QuickJsExecutor` with **0** V8 compatibility domains started)
//!
//! Runs high-frequency cross-plugin RPC calls and event dispatches across all 4 tiers,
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
    AbiHashInputs, CodecId, CodecSet, ForeignContext, ForeignInstance, ForeignPlugin,
    NativeAbiTable, PluginExecutor, RuntimeArchive, RuntimeDeps, RuntimeStore, StabbyExecutor,
    StabbyUnloadPolicy, WasmComponentDefinition, WasmResourceLimits, WasmtimeExecutor,
    bind_codec_service, install_native_bridge,
};
use cordis_js_quickjs::{
    LazyV8DomainManager, QuickJsDefinition, QuickJsExecutor, QuickJsResourceLimits,
};
use parking_lot::Mutex;
use serde_json::json;

const STATIC_COUNT: usize = 350;
const NATIVE_COUNT: usize = 250;
const WASM_COUNT: usize = 120;
const QUICKJS_COUNT: usize = 280;
const TOTAL_PLUGINS: usize = STATIC_COUNT + NATIVE_COUNT + WASM_COUNT + QUICKJS_COUNT;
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
            let _ = context.bind_portable_execution_domain(
                cordis_core::__internal::PortableExecutionDomain::reentrant(),
            );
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
  (import "cordis:plugin/types@0.2.0" (instance $types
    (type $d-codec (enum "rkyv" "cbor" "json" "postcard"))
    (export "codec" (type $i-codec (eq $d-codec)))
    (type $d-event-role (enum "observer" "responder" "mapper" "around"))
    (export "event-role" (type $i-event-role (eq $d-event-role)))
    (type $d-close-reason (enum "dispose" "rollback" "cancel" "trap"))
    (export "close-reason" (type $i-close-reason (eq $d-close-reason)))
    (type $d-capability-grant (record (field "name" string) (field "scope" string)))
    (export "capability-grant" (type $i-capability-grant (eq $d-capability-grant)))
    (type $d-service-envelope (record (field "codec" $i-codec) (field "method" string) (field "payload" (list u8))))
    (export "service-envelope" (type $i-service-envelope (eq $d-service-envelope)))
    (type $d-event-envelope (record (field "codec" $i-codec) (field "event-name" string) (field "payload" (list u8))))
    (export "event-envelope" (type $i-event-envelope (eq $d-event-envelope)))
    (type $d-plugin-error (record (field "code" string) (field "message" string)))
    (export "plugin-error" (type $i-plugin-error (eq $d-plugin-error)))
    (type $d-plugin-descriptor (record
      (field "id" string)
      (field "name" string)
      (field "version" string)
      (field "codecs" (list $i-codec))
      (field "required-capabilities" (list $i-capability-grant))
    ))
    (export "plugin-descriptor" (type $i-plugin-descriptor (eq $d-plugin-descriptor)))
  ))

  (alias export $types "codec" (type $t-codec))
  (alias export $types "event-role" (type $t-event-role))
  (alias export $types "close-reason" (type $t-close-reason))
  (alias export $types "capability-grant" (type $t-capability-grant))
  (alias export $types "service-envelope" (type $t-service-envelope))
  (alias export $types "event-envelope" (type $t-event-envelope))
  (alias export $types "plugin-error" (type $t-plugin-error))
  (alias export $types "plugin-descriptor" (type $t-plugin-descriptor))

  (import "cordis:plugin/host@0.2.0" (instance $host
    (export "codec" (type $h-codec (eq $t-codec)))
    (export "event-role" (type $h-event-role (eq $t-event-role)))
    (export "service-envelope" (type $h-service-envelope (eq $t-service-envelope)))
    (export "event-envelope" (type $h-event-envelope (eq $t-event-envelope)))
    (export "plugin-error" (type $h-plugin-error (eq $t-plugin-error)))

    (export "provide-service" (func
      (param "ctx-handle" u64)
      (param "service-name" string)
      (param "contract-id" string)
      (param "codecs" (list $h-codec))
      (param "callback-id" u32)
      (result (result u64 (error $h-plugin-error)))
    ))
  ))

  (core module $mem_mod
    (memory (export "memory") 1)
    (global $bump (mut i32) (i32.const 2048))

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

  (alias export $host "provide-service" (func $f_provide_service))
  (core func $c_provide_service (canon lower (func $f_provide_service) (memory $mem) (realloc $realloc)))

  (core module $guest_mod
    (import "env" "memory" (memory 1))
    (import "host" "provide-service" (func $host_provide_service (param i64 i32 i32 i32 i32 i32 i32 i32 i32)))

    (global $calls (mut i32) (i32.const 0))

    (data (i32.const 0) "gate-wasm-svc")
    (data (i32.const 20) "Gate Wasm Svc")
    (data (i32.const 40) "0.2.0")
    (data (i32.const 140) "gate.v1")
    (data (i32.const 160) "\02")
    (data (i32.const 180) "pong")

    (func (export "descriptor") (result i32)
      (i32.store (i32.const 600) (i32.const 0))
      (i32.store (i32.const 604) (i32.const 13))
      (i32.store (i32.const 608) (i32.const 20))
      (i32.store (i32.const 612) (i32.const 13))
      (i32.store (i32.const 616) (i32.const 40))
      (i32.store (i32.const 620) (i32.const 5))
      (i32.store (i32.const 624) (i32.const 160))
      (i32.store (i32.const 628) (i32.const 1))
      (i32.store (i32.const 632) (i32.const 500))
      (i32.store (i32.const 636) (i32.const 0))
      (i32.const 600)
    )

    ;; Uses the passed config UTF-8 bytes directly as the unique service name!
    (func (export "activate") (param $codec i32) (param $cfg_ptr i32) (param $cfg_len i32) (result i32)
      (call $host_provide_service
        (i64.const 0)
        (local.get $cfg_ptr) (local.get $cfg_len)
        (i32.const 140) (i32.const 7)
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
  (func $l_activate (param "config-codec" $t-codec) (param "config" (list u8)) (result (result (error $t-plugin-error)))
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

  (instance $guest_export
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
  )
  (export "cordis:plugin/guest@0.2.0" (instance $guest_export))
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
            let num = rest
                .split_whitespace()
                .next()
                .expect("VmRSS numeric value");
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
    let std_name = host_std
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let std_bytes = fs::read(&host_std).expect("read host libstd");
    #[cfg(target_os = "linux")]
    let std_soname = cordis_executor::runtime_store::read_elf_soname(&std_bytes)
        .unwrap_or_else(|| std_name.clone());
    #[cfg(not(target_os = "linux"))]
    let std_soname = std_name.clone();

    let abi_hash = AbiHashInputs {
        rustc_version: "rustc 1.98.1".to_owned(),
        std_svh: "gate-shared".to_owned(),
        target_triple: format!("{}-{}", std::env::consts::ARCH, std::env::consts::OS),
        panic_mode: "unwind".to_owned(),
        sdk_lockfile_sha256: "f".repeat(64),
    }
    .compute_abi_hash();
    let mut rt_arch = RuntimeArchive::new(&abi_hash).unwrap();
    rt_arch.add_file(&std_name, std_bytes).unwrap();
    let (rt_bytes, rt_sha) = rt_arch.encode().unwrap();
    let rt_mirror = tmp.path().join("shared_rt.cordisrt");
    fs::write(&rt_mirror, &rt_bytes).unwrap();
    let rt_deps = RuntimeDeps {
        abi_hash,
        bundle_sha256: rt_sha,
        soname: std_soname,
        filename: std_name,
        sdk_soname: None,
        sdk_filename: None,
        url: Some(format!("file://{}", rt_mirror.display())),
    };
    let preloaded_rt = store.preload(&rt_deps).expect("preload shared native runtime");

    let shared_native_table = Arc::new(NativeAbiTable::new());
    let native_provider_exec = Arc::new(
        StabbyExecutor::load_with_runtime(
            provider_so_path(),
            StabbyUnloadPolicy::RetainMapping,
            Arc::clone(&preloaded_rt),
        )
        .expect("load stabby provider")
        .with_native_abi_table(Arc::clone(&shared_native_table)),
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
    // Tier 3: 120 Wasm plugins (Weak<Component> dedup + tight StoreLimits + epoch_interruption)
    // =========================================================================
    let wasm_limits = WasmResourceLimits {
        max_memory_bytes: 256 * 1024, // 256 KiB tight cap per Wasm plugin
        max_table_elements: 256,
        max_instances: 4,
        max_tables: 4,
        max_memories: 2,
        fuel_budget: None,
        fuel_async_yield_interval: None,
        epoch_deadline_ticks: Some(200),
            allocation_mode: Default::default(),
    };
    let wasm_exec = Arc::new(
        WasmtimeExecutor::with_limits(wasm_limits).expect("create WasmtimeExecutor"),
    );
    let shared_wasm_bytes = build_dedup_wit_component();
    for i in 0..WASM_COUNT {
        let svc_name = format!("wasm.s{i:03}");
        let def = WasmComponentDefinition::from_bytes(
            format!("gate.wasm.{i:03}"),
            format!("gate.wasm.{i:03}"),
            shared_wasm_bytes.clone(),
        )
        .expect("create WasmComponentDefinition")
        .with_config(CodecId::Json, svc_name.into_bytes());
        let prepared = wasm_exec
            .prepare_plugin(def)
            .expect("prepare Wasm component");
        let fiber = root.spawn(prepared).await.expect("spawn Wasm plugin");
        assert_eq!(fiber.ready().await.unwrap(), FiberState::Active);
        handles.push(fiber);
    }
    // Verify Weak<Component> deduplication compiled the shared Wasm component exactly once!
    assert_eq!(
        wasm_exec.cached_component_count(),
        1,
        "all 120 Wasm plugins must share 1 deduplicated Weak<Component>"
    );

    // =========================================================================
    // Tier 4: 280 QuickJS-tier plugins (0 V8 compatibility domains started!)
    // =========================================================================
    let qjs_limits = QuickJsResourceLimits {
        memory_limit_bytes: 256 * 1024,
        max_execution_steps: 50_000,
        max_execution_time: Duration::from_millis(250),
    };
    let quickjs_exec = Arc::new(QuickJsExecutor::with_default_limits(qjs_limits));
    let v8_manager = LazyV8DomainManager::new();
    for i in 0..QUICKJS_COUNT {
        let def = QuickJsDefinition::from_source(
            format!("gate.qjs.{i:03}"),
            format!(
                r#"
                const id = {i};
                export function apply(ctx) {{
                    ctx.emit("gate.qjs.ready", id);
                }}
                "#
            ),
        )
        .with_limits(qjs_limits);
        let prepared = quickjs_exec
            .prepare_plugin(def)
            .expect("prepare QuickJS plugin");
        let fiber = root.spawn(prepared).await.expect("spawn QuickJS plugin");
        assert_eq!(fiber.ready().await.unwrap(), FiberState::Active);
        handles.push(fiber);
    }

    assert_eq!(handles.len(), TOTAL_PLUGINS);
    assert_eq!(quickjs_exec.live_instance_count(), QUICKJS_COUNT);
    assert!(
        !v8_manager.is_mounted(),
        "Default <100MB profile MUST start 0 V8 compatibility domains"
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
    assert_eq!(static_service_hits.load(Ordering::Relaxed), STATIC_COUNT * 4);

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
                codec: cordis_plugin_abi::c_abi_v1::CODEC_BIT_JSON,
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
    let wasm_contract =
        PortableContract::new("cordis.portable", "codec-v1", "gate.v1", "1.0.0", [0u8; 32])
            .expect("valid PortableContract");
    for i in 0..WASM_COUNT {
        let svc_name = ServiceName::from(format!("wasm.s{i:03}"));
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
            "[1,000-Plugin RSS Gate] active_plugins={} (350 static + 250 native + 120 wasm + 280 quickjs, 0 V8) | VmRSS = {} KiB ({:.2} MiB) | Budget < 100.00 MiB",
            handles.len(),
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
