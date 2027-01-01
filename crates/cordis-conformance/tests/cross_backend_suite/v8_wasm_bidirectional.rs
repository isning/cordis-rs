//! Bidirectional interoperability between V8 (`V8ActorExecutor`) and Wasm
//! (`WasmtimeExecutor`, `cordis:plugin@0.4.0`) through one `cordis-core` authority.

use crate::harness::{self, cordis_test};
use cordis_backend_v8::{
    V8ActorExecutor, V8ActorTerminal, V8CompatibilityDomainId, V8CompatibilityDomainOptions,
    V8GuestConfig,
};
use cordis_backend_wasm::{WasmComponentDefinition, WasmtimeExecutor};
use cordis_core::event::{
    ListenerOptions, OpaqueWirePayload, QueryOutcome, Routing, WireBytes, observer,
};
use cordis_core::service::{PortableContract, ServiceName};
use cordis_core::{Context, FiberState, Plugin, PreparedPlugin};
use cordis_foreign::{
    CodecId, CodecSet, ForeignContext, ForeignInstance, ForeignPlugin, PluginExecutor,
    bind_codec_service,
};
use parking_lot::Mutex;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

fn standard_test_authority(
    plugin_id: &str,
    extra_allow: &[&str],
) -> Arc<cordis_permissions::PluginAuthority> {
    let allow: BTreeSet<String> = ["event:query", "event:waterfall"]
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
        None,
    )
    .expect("compile standard test grant");
    Arc::new(cordis_permissions::PluginAuthority::from_grant(grant))
}

fn build_wit_component() -> Vec<u8> {
    let wat_src = r#"
(component
  (import "cordis:plugin/types@0.4.0" (instance $types
    (type $d-codec (enum "json" "cbor" "rkyv" "postcard"))
    (export "codec" (type $i-codec (eq $d-codec)))
    (type $d-status-code (enum
      "ok" "invalid-arg" "not-found" "permission-denied" "timeout" "cancelled"
      "backpressure-full" "quota-exceeded" "draining" "internal" "abi-mismatch"
      "unavailable" "codec-unsupported" "polled-after-completion" "codec-changed"
    ))
    (export "status-code" (type $i-status-code (eq $d-status-code)))
    (type $d-event-role (enum "observer" "responder" "mapper"))
    (export "event-role" (type $i-event-role (eq $d-event-role)))
    (type $d-listener-flags (flags "global" "prepend" "once"))
    (export "listener-flags" (type $i-listener-flags (eq $d-listener-flags)))
    (type $d-close-reason (enum "dispose" "rollback" "cancel" "trap"))
    (export "close-reason" (type $i-close-reason (eq $d-close-reason)))
    (type $d-service-envelope (record (field "codec" $i-codec) (field "method" string) (field "payload" (list u8))))
    (export "service-envelope" (type $i-service-envelope (eq $d-service-envelope)))
    (type $d-event-envelope (record
      (field "codec" $i-codec)
      (field "event-name" string)
      (field "payload" (list u8))
      (field "origin-tag" (option u64))
    ))
    (export "event-envelope" (type $i-event-envelope (eq $d-event-envelope)))
    (type $d-portable-service-entry (record
      (field "name" string)
      (field "codecs" (list $i-codec))
      (field "contract-fingerprint" (option u64))
    ))
    (export "portable-service-entry" (type $i-portable-service-entry (eq $d-portable-service-entry)))
    (type $d-plugin-error (record (field "status" $i-status-code) (field "code" string) (field "message" string)))
    (export "plugin-error" (type $i-plugin-error (eq $d-plugin-error)))
    (type $d-plugin-descriptor (record
      (field "id" string)
      (field "name" string)
      (field "version" string)
      (field "codecs" (list $i-codec))
      (field "inject" (list string))
      (field "permissions-json" (option string))
      (field "locales" (option string))
    ))
    (export "plugin-descriptor" (type $i-plugin-descriptor (eq $d-plugin-descriptor)))
  ))

  (alias export $types "codec" (type $t-codec))
  (alias export $types "event-role" (type $t-event-role))
  (alias export $types "listener-flags" (type $t-listener-flags))
  (alias export $types "close-reason" (type $t-close-reason))
  (alias export $types "service-envelope" (type $t-service-envelope))
  (alias export $types "event-envelope" (type $t-event-envelope))
  (alias export $types "portable-service-entry" (type $t-portable-service-entry))
  (alias export $types "plugin-error" (type $t-plugin-error))
  (alias export $types "plugin-descriptor" (type $t-plugin-descriptor))

  (import "cordis:plugin/host@0.4.0" (instance $host
    (export "codec" (type $h-codec (eq $t-codec)))
    (export "event-role" (type $h-event-role (eq $t-event-role)))
    (export "listener-flags" (type $h-listener-flags (eq $t-listener-flags)))
    (export "service-envelope" (type $h-service-envelope (eq $t-service-envelope)))
    (export "event-envelope" (type $h-event-envelope (eq $t-event-envelope)))
    (export "plugin-error" (type $h-plugin-error (eq $t-plugin-error)))

    (export "registration" (type $h-reg (sub resource)))
    (export "scope" (type $h-scope (sub resource)))
    (export "context" (type $h-ctx (sub resource)))

    (export "[method]context.generation" (func (param "self" (borrow $h-ctx)) (result u64)))
    (export "[method]context.provide-service" (func
      (param "self" (borrow $h-ctx))
      (param "service-name" string)
      (param "contract-fingerprint" (option u64))
      (param "codecs" (list $h-codec))
      (param "callback-id" u32)
      (result (result (own $h-reg) (error $h-plugin-error)))
    ))
    (export "[method]context.subscribe-event" (func
      (param "self" (borrow $h-ctx))
      (param "event-name" string)
      (param "role" $h-event-role)
      (param "codecs" (list $h-codec))
      (param "callback-id" u32)
      (param "flags" $h-listener-flags)
      (result (result (own $h-reg) (error $h-plugin-error)))
    ))
    (export "[method]context.emit-event" (func
      (param "self" (borrow $h-ctx))
      (param "event-name" string)
      (param "target-scope" (option (borrow $h-scope)))
      (param "codec" $h-codec)
      (param "payload" (list u8))
      (param "origin-tag" (option u64))
      (result (result (error $h-plugin-error)))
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

  (alias export $host "[method]context.generation" (func $f_generation))
  (alias export $host "[method]context.provide-service" (func $f_provide_service))
  (alias export $host "[method]context.subscribe-event" (func $f_subscribe_event))
  (alias export $host "[method]context.emit-event" (func $f_emit_event))

  (core func $c_generation (canon lower (func $f_generation)))
  (core func $c_provide_service (canon lower (func $f_provide_service) (memory $mem) (realloc $realloc)))
  (core func $c_subscribe_event (canon lower (func $f_subscribe_event) (memory $mem) (realloc $realloc)))
  (core func $c_emit_event (canon lower (func $f_emit_event) (memory $mem) (realloc $realloc)))

  (core module $guest_mod
    (import "env" "memory" (memory 2))
    (import "host" "generation" (func $host_generation (param i32) (result i64)))
    (import "host" "provide-service" (func $host_provide_service (param i32 i32 i32 i32 i64 i32 i32 i32 i32)))
    (import "host" "subscribe-event" (func $host_subscribe_event (param i32 i32 i32 i32 i32 i32 i32 i32 i32)))
    (import "host" "emit-event" (func $host_emit_event (param i32 i32 i32 i32 i32 i32 i32 i32 i32 i64 i32)))

    (data (i32.const 0) "wit-bridge-plugin")
    (data (i32.const 20) "WIT Bridge Plugin")
    (data (i32.const 40) "0.4.0")
    (data (i32.const 120) "wasm.echo")
    (data (i32.const 160) "\01\00")
    (data (i32.const 180) "wasm.ping")
    (data (i32.const 200) "wasm.started")
    (data (i32.const 220) "{\"started\":true}")
    (data (i32.const 260) "{\"pong\":\"wasm\"}")

    (func (export "descriptor") (result i32)
      (i32.store (i32.const 600) (i32.const 0))
      (i32.store (i32.const 604) (i32.const 17))
      (i32.store (i32.const 608) (i32.const 20))
      (i32.store (i32.const 612) (i32.const 17))
      (i32.store (i32.const 616) (i32.const 40))
      (i32.store (i32.const 620) (i32.const 5))
      (i32.store (i32.const 624) (i32.const 160))
      (i32.store (i32.const 628) (i32.const 2))
      (i32.store (i32.const 632) (i32.const 0))
      (i32.store (i32.const 636) (i32.const 0))
      (i32.store (i32.const 640) (i32.const 0))
      (i32.store (i32.const 644) (i32.const 0))
      (i32.store (i32.const 648) (i32.const 0))
      (i32.store (i32.const 652) (i32.const 0))
      (i32.store (i32.const 656) (i32.const 0))
      (i32.store (i32.const 660) (i32.const 0))
      (i32.const 600)
    )

    (func (export "activate") (param $ctx i32) (param $codec i32) (param $cfg_ptr i32) (param $cfg_len i32) (result i32)
      (drop (call $host_generation (local.get $ctx)))
      (call $host_provide_service
        (local.get $ctx)
        (i32.const 120) (i32.const 9)
        (i32.const 0) (i64.const 0)
        (i32.const 160) (i32.const 2)
        (i32.const 1)
        (i32.const 800))
      (call $host_subscribe_event
        (local.get $ctx)
        (i32.const 180) (i32.const 9)
        (i32.const 1)
        (i32.const 161) (i32.const 1)
        (i32.const 2)
        (i32.const 1)
        (i32.const 832))
      (call $host_emit_event
        (local.get $ctx)
        (i32.const 200) (i32.const 12)
        (i32.const 0) (i32.const 0)
        (i32.const 0)
        (i32.const 220) (i32.const 16)
        (i32.const 0)
        (i64.const 0)
        (i32.const 864))
      (i32.store8 (i32.const 900) (i32.const 0))
      (i32.const 900)
    )

    (func (export "rehydrate") (param $ctx i32) (param $codec i32) (param $cfg_ptr i32) (param $cfg_len i32) (result i32)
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
      (i32.store8 (i32.const 960) (i32.const 0))
      (i32.store8 (i32.const 964) (local.get $codec))
      (i32.store (i32.const 968) (local.get $method_ptr))
      (i32.store (i32.const 972) (local.get $method_len))
      (i32.store (i32.const 976) (local.get $payload_ptr))
      (i32.store (i32.const 980) (local.get $payload_len))
      (i32.const 960)
    )

    (func (export "invoke-event")
      (param $cb_id i32)
      (param $codec i32)
      (param $name_ptr i32)
      (param $name_len i32)
      (param $payload_ptr i32)
      (param $payload_len i32)
      (param $origin_disc i32)
      (param $origin_val i64)
      (result i32)
      (i32.store8 (i32.const 1024) (i32.const 0))
      (i32.store8 (i32.const 1032) (i32.const 1))
      (i32.store8 (i32.const 1040) (i32.const 0))
      (i32.store (i32.const 1044) (i32.const 180))
      (i32.store (i32.const 1048) (i32.const 9))
      (i32.store (i32.const 1052) (i32.const 260))
      (i32.store (i32.const 1056) (i32.const 15))
      (i32.store8 (i32.const 1064) (local.get $origin_disc))
      (i64.store (i32.const 1072) (local.get $origin_val))
      (i32.const 1024)
    )

    (func (export "on-portable-service-change") (param i32 i32 i32 i32 i32 i32 i32 i32 i32 i64) (result i32)
      (i32.store8 (i32.const 1100) (i32.const 0))
      (i32.const 1100)
    )

    (func (export "dispose") (param $reason i32) (result i32)
      (i32.store8 (i32.const 1100) (i32.const 0))
      (i32.const 1100)
    )
  )

  (core instance $guest_inst (instantiate $guest_mod
    (with "env" (instance (export "memory" (memory $mem))))
    (with "host" (instance
      (export "generation" (func $c_generation))
      (export "provide-service" (func $c_provide_service))
      (export "subscribe-event" (func $c_subscribe_event))
      (export "emit-event" (func $c_emit_event))
    ))
  ))

  (func $l_descriptor (result $t-plugin-descriptor)
    (canon lift (core func $guest_inst "descriptor") (memory $mem) (realloc $realloc))
  )
  (func $l_activate (param "ctx" (own $t-ctx)) (param "config-codec" $t-codec) (param "config" (list u8)) (result (result (error $t-plugin-error)))
    (canon lift (core func $guest_inst "activate") (memory $mem) (realloc $realloc))
  )
  (func $l_rehydrate (param "ctx" (own $t-ctx)) (param "config-codec" $t-codec) (param "config" (list u8)) (result (result (error $t-plugin-error)))
    (canon lift (core func $guest_inst "rehydrate") (memory $mem) (realloc $realloc))
  )
  (func $l_invoke_service (param "callback-id" u32) (param "request" $t-service-envelope) (result (result $t-service-envelope (error $t-plugin-error)))
    (canon lift (core func $guest_inst "invoke-service") (memory $mem) (realloc $realloc))
  )
  (func $l_invoke_event (param "callback-id" u32) (param "event" $t-event-envelope) (result (result (option $t-event-envelope) (error $t-plugin-error)))
    (canon lift (core func $guest_inst "invoke-event") (memory $mem) (realloc $realloc))
  )
  (func $l_on_portable_service_change (param "callback-id" u32) (param "service-name" string) (param "entry" (option $t-portable-service-entry)) (result (result (error $t-plugin-error)))
    (canon lift (core func $guest_inst "on-portable-service-change") (memory $mem) (realloc $realloc))
  )
  (func $l_dispose (param "reason" $t-close-reason) (result (result (error $t-plugin-error)))
    (canon lift (core func $guest_inst "dispose") (memory $mem) (realloc $realloc))
  )

  (instance $guest_export
    (export "context" (type $t-ctx))
    (export "codec" (type $t-codec))
    (export "close-reason" (type $t-close-reason))
    (export "service-envelope" (type $t-service-envelope))
    (export "event-envelope" (type $t-event-envelope))
    (export "portable-service-entry" (type $t-portable-service-entry))
    (export "plugin-descriptor" (type $t-plugin-descriptor))
    (export "plugin-error" (type $t-plugin-error))
    (export "descriptor" (func $l_descriptor))
    (export "activate" (func $l_activate))
    (export "rehydrate" (func $l_rehydrate))
    (export "invoke-service" (func $l_invoke_service))
    (export "invoke-event" (func $l_invoke_event))
    (export "on-portable-service-change" (func $l_on_portable_service_change))
    (export "dispose" (func $l_dispose))
  )
  (export "cordis:plugin/guest@0.4.0" (instance $guest_export))
)
"#;
    wat::parse_str(wat_src).expect("valid WIT 0.4.0 component WAT")
}

#[derive(Clone, Default)]
struct HostBridgeExecutor;

#[derive(Clone)]
struct CaptureContextDef(Arc<Mutex<Option<ForeignContext>>>);

struct HostBridgeInstance {
    slot: Arc<Mutex<Option<ForeignContext>>>,
}

impl ForeignInstance for HostBridgeInstance {
    type Error = std::convert::Infallible;

    fn activate<'a>(
        &'a mut self,
        context: ForeignContext,
    ) -> cordis_foreign::ExecutorFuture<'a, Result<(), Self::Error>> {
        let slot = Arc::clone(&self.slot);
        Box::pin(async move {
            context
                .bind_portable_execution_domain(
                    cordis_core::__internal::PortableExecutionDomain::reentrant(),
                )
                .expect("bind host bridge domain");
            *slot.lock() = Some(context);
            Ok(())
        })
    }

    fn close(self) -> cordis_foreign::ExecutorFuture<'static, Result<(), Self::Error>> {
        *self.slot.lock() = None;
        Box::pin(async { Ok(()) })
    }
}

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
    ) -> cordis_foreign::ExecutorFuture<'a, Result<Self::Instance, Self::Error>> {
        Box::pin(async move { Ok(HostBridgeInstance { slot: definition.0 }) })
    }
}

cordis_test! {
    timeout_ms = 60_000,
    async fn v8_and_wasm_component_interoperate_and_retire_cleanly() {
        let root = Context::new();
        let saw_wasm_started = Arc::new(AtomicBool::new(false));
        let _observer = root
            .on_wire_with(
                "wasm.started",
                cordis_core::event::WireCodecMask::from_bits(0x0F),
                observer({
                    let saw = Arc::clone(&saw_wasm_started);
                    move |_ctx, payload: OpaqueWirePayload| {
                        let saw = Arc::clone(&saw);
                        async move {
                            if payload.bytes.as_slice() == br#"{"started":true}"# {
                                saw.store(true, Ordering::SeqCst);
                            }
                            Ok::<(), std::convert::Infallible>(())
                        }
                    }
                }),
                ListenerOptions::default(),
            )
            .expect("register wasm.started observer");

        // 1. Start V8 compatibility domain providing portable service and event query listener.
        let domain = V8CompatibilityDomainId::new("interop/v8-wasm").expect("domain id");
        let v8 = Arc::new(
            V8ActorExecutor::start_compatibility_domain(
                domain.clone(),
                V8CompatibilityDomainOptions::default(),
            )
            .expect("start V8 domain"),
        );
        let v8_svc_plugin = ForeignPlugin::new("interop/v8-service", Arc::clone(&v8));
        let v8_svc_input = Plugin::prepare(
            &v8_svc_plugin,
            V8GuestConfig::portable_service_provider(domain.clone(), "primary"),
        )
        .expect("prepare V8 service provider");
        let v8_svc_handle = root
            .spawn(PreparedPlugin::from_input(v8_svc_plugin, v8_svc_input))
            .await
            .expect("spawn V8 service provider");

        let v8_evt_plugin = ForeignPlugin::new("interop/v8-event", Arc::clone(&v8));
        let v8_evt_input = Plugin::prepare(
            &v8_evt_plugin,
            V8GuestConfig::portable_event_query_listener(domain.clone()),
        )
        .expect("prepare V8 event provider");
        let v8_evt_handle = root
            .spawn(PreparedPlugin::from_input(v8_evt_plugin, v8_evt_input))
            .await
            .expect("spawn V8 event provider");

        // 2. Start WasmtimeExecutor (WIT 0.4.0) component on the same Core authority.
        let wasm = WasmtimeExecutor::new().expect("wasmtime executor");
        let wasm_bytes = build_wit_component();
        let def = WasmComponentDefinition::from_bytes("wit-bridge", "WIT Bridge", wasm_bytes)
            .expect("valid component definition")
            .with_authority(standard_test_authority("wit-bridge", &[]));
        let wasm_handle = root
            .spawn(wasm.prepare_plugin(def).expect("prepare wasm component"))
            .await
            .expect("spawn wasm component");
        assert_eq!(wasm.live_store_count(), 1);
        assert!(
            saw_wasm_started.load(Ordering::SeqCst),
            "host observer must receive wasm.started emitted during WIT 0.4.0 activate"
        );

        // 3. Invoke Wasm portable service via host bridge.
        let captured = Arc::new(Mutex::new(None));
        let bridge = ForeignPlugin::new("interop/host-bridge", Arc::new(HostBridgeExecutor));
        let bridge_input =
            Plugin::prepare(&bridge, CaptureContextDef(Arc::clone(&captured))).expect("prepare host bridge");
        let bridge_handle = root
            .spawn(PreparedPlugin::from_input(bridge, bridge_input))
            .await
            .expect("spawn host bridge");
        let host_ctx = captured.lock().take().expect("captured ForeignContext");

        let contract = PortableContract::new(
            "cordis.portable",
            "codec-v1",
            "wasm.echo",
            "1.0.0",
            [0u8; 32],
        )
        .expect("portable contract");
        let svc_name = ServiceName::new("wasm.echo");
        let bound_json = bind_codec_service(
            &host_ctx,
            &svc_name,
            &contract,
            &CodecSet::new([CodecId::Json]),
        )
        .expect("bind JSON service");
        let payload = br#"{"from":"v8-interop"}"#.to_vec();
        let reply = bound_json
            .call("echo", payload.clone())
            .await
            .expect("invoke Wasm service");
        assert_eq!(reply, payload);

        // 4. Query Wasm event responder from the shared Core context.
        let ping_outcome = root
            .query_wire(
                "wasm.ping",
                Routing::Unscoped,
                OpaqueWirePayload {
                    codec: cordis_core::event::WireCodecId::from_bit(1).unwrap(),
                    bytes: WireBytes::Shared(Arc::from(br#"{"ping":"host"}"#.as_slice())),
                    origin_tag: None,
                },
            )
            .await
            .expect("query wasm.ping");
        match ping_outcome {
            QueryOutcome::Answer(ans) => {
                assert_eq!(ans.bytes.as_slice(), br#"{"pong":"wasm"}"#);
            }
            other => panic!("expected answer from Wasm wasm.ping responder, got {other:?}"),
        }

        // 5. Dispose Wasm first; V8 provider stays active and healthy.
        wasm_handle.dispose().await.expect("dispose wasm");
        assert_eq!(wasm.live_store_count(), 0);
        assert_eq!(v8_svc_handle.state(), FiberState::Active);
        assert_eq!(v8_evt_handle.state(), FiberState::Active);

        // 6. Dispose remaining handles and shut down V8 domain cleanly.
        bridge_handle.dispose().await.expect("dispose bridge");
        v8_evt_handle.dispose().await.expect("dispose v8 event");
        v8_svc_handle.dispose().await.expect("dispose v8 service");
        v8.shutdown().await.expect("shutdown V8 domain");

        let v8_terminal = v8.snapshot();
        assert_eq!(v8_terminal.terminal(), V8ActorTerminal::Closed);
        assert_eq!(v8_terminal.live_instances(), 0);
        assert_eq!(v8_terminal.live_event_callbacks(), 0);
        assert_eq!(v8_terminal.live_event_registrations(), 0);
        assert_eq!(v8_terminal.live_foreign_contexts(), 0);
        assert_eq!(v8_terminal.live_isolate_handles(), 0);
        assert_eq!(v8_terminal.unjoined_actor_threads(), 0);

        let runtime = root.runtime_snapshot();
        assert!(runtime.services().iter().all(|s| s.service().starts_with("cordis.internal.")));
        assert_eq!(runtime.fibers().len(), 1);
    }
}

cordis_test! {
    timeout_ms = 60_000,
    async fn wasm_from_file_l1_cache_coexists_with_v8_domain() {
        let dir = tempfile::tempdir().expect("tempdir");
        let wasm_path = dir.path().join("wit_bridge.wasm");
        let bytes = build_wit_component();
        std::fs::write(&wasm_path, &bytes).expect("write component file");

        let root = Context::new();
        let domain = V8CompatibilityDomainId::new("interop/v8-l1").expect("domain id");
        let v8 = Arc::new(
            V8ActorExecutor::start_compatibility_domain(
                domain.clone(),
                V8CompatibilityDomainOptions::default(),
            )
            .expect("start V8 domain"),
        );
        let v8_plugin = ForeignPlugin::new("interop/v8-peer", Arc::clone(&v8));
        let v8_input = Plugin::prepare(
            &v8_plugin,
            V8GuestConfig::portable_service_provider(domain, "peer"),
        )
        .expect("prepare V8 peer");
        let v8_handle = root
            .spawn(PreparedPlugin::from_input(v8_plugin, v8_input))
            .await
            .expect("spawn V8 peer");

        let wasm = WasmtimeExecutor::new().expect("wasmtime executor");
        let def1 = WasmComponentDefinition::from_file("wit-file", "WIT File", &wasm_path)
            .expect("load def1")
            .with_authority(standard_test_authority("wit-file", &[]));
        let h1 = root
            .spawn(wasm.prepare_plugin(def1).expect("prepare def1"))
            .await
            .expect("spawn def1");
        assert_eq!(wasm.fresh_compile_count(), 1);

        let def2 = WasmComponentDefinition::from_file("wit-file", "WIT File", &wasm_path)
            .expect("load def2")
            .with_authority(standard_test_authority("wit-file", &[]));
        let h2 = root
            .spawn(wasm.prepare_plugin(def2).expect("prepare def2"))
            .await
            .expect("spawn def2");
        assert_eq!(wasm.fresh_compile_count(), 1, "warm L1 hit must skip recompile");

        h1.dispose().await.expect("dispose h1");
        h2.dispose().await.expect("dispose h2");
        v8_handle.dispose().await.expect("dispose v8 peer");
        v8.shutdown().await.expect("shutdown V8");

        assert_eq!(wasm.live_store_count(), 0);
        assert_eq!(v8.snapshot().terminal(), V8ActorTerminal::Closed);
        assert_eq!(root.runtime_snapshot().fibers().len(), 1);
    }
}
