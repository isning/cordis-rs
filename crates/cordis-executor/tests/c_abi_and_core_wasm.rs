//! Integration tests for the minimal `extern "C"` thin-waist protocol
//! (`c_abi_v1`) shared by native C `.so` shared libraries (`CAbiExecutor`) and
//! traditional C-symbol Core Wasm modules (`WasmtimeExecutor` auto-dispatch).
#![cfg(feature = "experimental-foreign")]

#[path = "../../../tests/support/harness.rs"]
mod harness;
#[path = "c_abi_and_core_wasm_parts/opcode_and_drain.rs"]
mod opcode_and_drain;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use cordis_core::event::{ListenerOptions, OpaqueWirePayload, observer};
use cordis_core::service::{PortableContract, ServiceName};
use cordis_core::{Context, FiberState, Plugin, PreparedPlugin};
use cordis_executor::{
    CAbiDefinition, CAbiExecutor, CAbiLoadError, CodecId, CodecRequest, CodecResponse, CodecSet,
    ForeignContext, ForeignInstance, ForeignPlugin, NativeUnloadPolicy, PluginExecutor,
    WasmArtifactKind, WasmComponentDefinition, WasmtimeExecutor, bind_codec_service,
    detect_wasm_artifact_kind, provide_codec_service,
};
use cordis_plugin_abi::c_abi_v1::{STATUS_INVALID_ARG, STATUS_PERMISSION_DENIED};
use harness::cordis_test;
use opcode_and_drain::{build_core_wasm_c_abi_module, compile_c_so};
use parking_lot::Mutex;

pub(crate) fn standard_test_authority(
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
        None,
    )
    .expect("compile standard test grant");
    Arc::new(cordis_permissions::PluginAuthority::from_grant(grant))
}

/// Minimal host-side Rust Portable Service (`rust.host.math`) accepting CBOR
/// or JSON `{"a":N,"b":M}` and returning `{"sum":N+M}` in the same codec.
pub(crate) struct RustMathHostExecutor {
    pub(crate) calls: Arc<AtomicUsize>,
}

pub(crate) struct RustMathHostInstance {
    calls: Arc<AtomicUsize>,
    retained: Mutex<Vec<Box<dyn std::any::Any + Send + Sync>>>,
}

impl ForeignInstance for RustMathHostInstance {
    type Error = std::convert::Infallible;

    fn activate<'a>(
        &'a mut self,
        context: ForeignContext,
    ) -> cordis_executor::ExecutorFuture<'a, Result<(), Self::Error>> {
        let calls = Arc::clone(&self.calls);
        let retained = &self.retained;
        context
            .bind_portable_execution_domain(
                cordis_core::__internal::PortableExecutionDomain::reentrant(),
            )
            .expect("bind reentrant portable execution domain");
        let contract = PortableContract::new(
            "cordis.portable",
            "codec-v1",
            "rust.host.math",
            "1.0.0",
            [0u8; 32],
        )
        .expect("contract");
        let publication = provide_codec_service(
            &context,
            ServiceName::from("rust.host.math"),
            contract,
            CodecSet::polyglot_default(),
            None,
            move |req: CodecRequest| {
                let calls = Arc::clone(&calls);
                Box::pin(async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    let val: serde_json::Value = match req.codec {
                        CodecId::Json => serde_json::from_slice(&req.payload).unwrap(),
                        CodecId::Cbor => ciborium::from_reader(req.payload.as_slice()).unwrap(),
                        _ => unreachable!(),
                    };
                    let a = val
                        .get("a")
                        .and_then(serde_json::Value::as_i64)
                        .unwrap_or(0);
                    let b = val
                        .get("b")
                        .and_then(serde_json::Value::as_i64)
                        .unwrap_or(0);
                    let out = serde_json::json!({ "sum": a + b });
                    let bytes = match req.codec {
                        CodecId::Json => serde_json::to_vec(&out).unwrap(),
                        CodecId::Cbor => {
                            let mut buf = Vec::new();
                            ciborium::into_writer(&out, &mut buf).unwrap();
                            buf
                        }
                        _ => unreachable!(),
                    };
                    Ok(CodecResponse {
                        codec: req.codec,
                        payload: bytes,
                    })
                })
            },
        )
        .expect("provide rust.host.math");
        retained.lock().push(Box::new(publication));
        Box::pin(async { Ok(()) })
    }

    fn close(self) -> cordis_executor::ExecutorFuture<'static, Result<(), Self::Error>> {
        Box::pin(async move {
            self.retained.lock().clear();
            Ok(())
        })
    }
}

impl PluginExecutor for RustMathHostExecutor {
    type Config = ();
    type Definition = ();
    type Instance = RustMathHostInstance;
    type Error = std::convert::Infallible;

    fn prepare(&self, (): ()) -> Result<(), Self::Error> {
        Ok(())
    }

    fn instantiate<'a>(
        &'a self,
        (): (),
    ) -> cordis_executor::ExecutorFuture<'a, Result<Self::Instance, Self::Error>> {
        let calls = Arc::clone(&self.calls);
        Box::pin(async move {
            Ok(RustMathHostInstance {
                calls,
                retained: Mutex::new(Vec::new()),
            })
        })
    }
}

/// Calls a `Portable` codec service from Rust tests via an ephemeral `ForeignPlugin`.
pub(crate) async fn call_portable_service(
    root: &Context,
    service: &str,
    preferred: CodecSet,
    expected_codec: CodecId,
    payload: Vec<u8>,
) -> CodecResponse {
    struct CallerExec {
        service: String,
        preferred: CodecSet,
        expected_codec: CodecId,
        payload: Vec<u8>,
        out: Arc<Mutex<Option<CodecResponse>>>,
    }
    struct CallerInst {
        service: String,
        preferred: CodecSet,
        expected_codec: CodecId,
        payload: Vec<u8>,
        out: Arc<Mutex<Option<CodecResponse>>>,
    }
    impl ForeignInstance for CallerInst {
        type Error = std::io::Error;
        fn activate<'a>(
            &'a mut self,
            context: ForeignContext,
        ) -> cordis_executor::ExecutorFuture<'a, Result<(), Self::Error>> {
            let service = self.service.clone();
            let preferred = self.preferred.clone();
            let expected_codec = self.expected_codec;
            let payload = self.payload.clone();
            let out = Arc::clone(&self.out);
            Box::pin(async move {
                context
                    .bind_portable_execution_domain(
                        cordis_core::__internal::PortableExecutionDomain::reentrant(),
                    )
                    .map_err(|e| std::io::Error::other(e.to_string()))?;
                let contract = PortableContract::new(
                    "cordis.portable",
                    "codec-v1",
                    service.as_str(),
                    "1.0.0",
                    [0u8; 32],
                )
                .map_err(|e| std::io::Error::other(e.to_string()))?;
                let svc_name = ServiceName::new(service);
                let bound = bind_codec_service(&context, &svc_name, &contract, &preferred)
                    .map_err(|e| std::io::Error::other(e.to_string()))?;
                assert_eq!(bound.codec(), expected_codec);
                let negotiated = bound.codec();
                let reply = bound
                    .call("echo", payload)
                    .await
                    .map_err(|e| std::io::Error::other(e.to_string()))?;
                *out.lock() = Some(CodecResponse {
                    codec: negotiated,
                    payload: reply,
                });
                Ok(())
            })
        }
        fn close(self) -> cordis_executor::ExecutorFuture<'static, Result<(), Self::Error>> {
            Box::pin(async { Ok(()) })
        }
    }
    impl PluginExecutor for CallerExec {
        type Config = ();
        type Definition = ();
        type Instance = CallerInst;
        type Error = std::io::Error;
        fn prepare(&self, (): ()) -> Result<(), Self::Error> {
            Ok(())
        }
        fn instantiate<'a>(
            &'a self,
            (): (),
        ) -> cordis_executor::ExecutorFuture<'a, Result<Self::Instance, Self::Error>> {
            let service = self.service.clone();
            let preferred = self.preferred.clone();
            let expected_codec = self.expected_codec;
            let payload = self.payload.clone();
            let out = Arc::clone(&self.out);
            Box::pin(async move {
                Ok(CallerInst {
                    service,
                    preferred,
                    expected_codec,
                    payload,
                    out,
                })
            })
        }
    }

    let out = Arc::new(Mutex::new(None));
    let exec = Arc::new(CallerExec {
        service: service.to_owned(),
        preferred,
        expected_codec,
        payload,
        out: Arc::clone(&out),
    });
    let plugin = ForeignPlugin::new("test.caller", exec);
    let input = plugin.prepare(()).unwrap();
    let handle = root
        .spawn(PreparedPlugin::from_input(plugin, input))
        .await
        .expect("spawn caller");
    handle.dispose().await.expect("dispose caller");
    out.lock().take().expect("caller response")
}

cordis_test! {
    async fn native_c_shared_library_exchanges_services_and_events_with_rust() {
        let c_src = r#"
#include <stdint.h>
#include <stddef.h>
#include <stdlib.h>
#include <string.h>

typedef uint32_t (*cordis_host_call_fn)(
    void *host_ctx,
    uint32_t op,
    const uint8_t *req_ptr,
    size_t req_len,
    uint8_t **out_ptr,
    size_t *out_len
);

typedef struct {
    cordis_host_call_fn host_call;
    void *user_data;
} CordisHostContext;

#ifdef _WIN32
#define CORDIS_TEST_EXPORT __declspec(dllexport)
#else
#define CORDIS_TEST_EXPORT
#endif

CORDIS_TEST_EXPORT uint8_t *cordis_alloc(size_t len) {
    return (uint8_t *)malloc(len == 0 ? 1 : len);
}

CORDIS_TEST_EXPORT void cordis_free(uint8_t *ptr, size_t len) {
    (void)len;
    free(ptr);
}

CORDIS_TEST_EXPORT uint32_t cordis_service_dispatch(
    const uint8_t *svc_ptr,
    size_t svc_len,
    uint8_t codec,
    const uint8_t *req_ptr,
    size_t req_len,
    uint8_t **out_ptr,
    size_t *out_len
) {
    (void)svc_ptr;
    (void)svc_len;
    (void)codec;
    uint8_t *buf = cordis_alloc(req_len);
    if (!buf) return 10;
    if (req_len > 0) {
        memcpy(buf, req_ptr, req_len);
    }
    *out_ptr = buf;
    *out_len = req_len;
    return 0;
}

CORDIS_TEST_EXPORT uint32_t cordis_plugin_entry(void *raw_ctx, const uint8_t *cfg_ptr, size_t cfg_len) {
    (void)cfg_ptr;
    (void)cfg_len;
    CordisHostContext *ctx = (CordisHostContext *)raw_ctx;
    uint8_t *out_ptr = NULL;
    size_t out_len = 0;

    const char *provide_req = "{\"service\":\"c.echo\",\"codecs\":[\"cbor\",\"json\"]}";
    uint32_t st = ctx->host_call(
        ctx->user_data, 1, (const uint8_t *)provide_req, strlen(provide_req), &out_ptr, &out_len
    );
    if (out_ptr) cordis_free(out_ptr, out_len);
    if (st != 0) return st;

    const char *call_req = "{\"service\":\"rust.host.math\",\"method\":\"add\",\"payload\":{\"a\":19,\"b\":23}}";
    out_ptr = NULL; out_len = 0;
    st = ctx->host_call(
        ctx->user_data, 2, (const uint8_t *)call_req, strlen(call_req), &out_ptr, &out_len
    );
    if (st != 0) return st;
    int ok = 0;
    if (out_ptr != NULL && out_len >= 2) {
        for (size_t i = 0; i + 1 < out_len; ++i) {
            if (out_ptr[i] == '4' && out_ptr[i + 1] == '2') { ok = 1; break; }
        }
    }
    if (out_ptr) cordis_free(out_ptr, out_len);
    if (!ok) return 10;

    const char *emit_req = "{\"event\":\"c.started\",\"payload\":{\"from\":\"c-so\",\"sum\":42}}";
    out_ptr = NULL; out_len = 0;
    st = ctx->host_call(
        ctx->user_data, 3, (const uint8_t *)emit_req, strlen(emit_req), &out_ptr, &out_len
    );
    if (out_ptr) cordis_free(out_ptr, out_len);
    return st;
}
"#;

        let (_so_dir, so_path) = compile_c_so("cordis_c_abi_valid", c_src);
        let root = Context::new();

        let observed_events = Arc::new(Mutex::new(Vec::<(String, Vec<u8>)>::new()));
        let obs_clone = Arc::clone(&observed_events);
        let obs_reg = root
            .on_wire_with(
                "c.started",
                cordis_core::event::WireCodecMask::from_bits(0x0F),
                observer(move |_, item: OpaqueWirePayload| {
                    let obs_clone = Arc::clone(&obs_clone);
                    async move {
                        obs_clone
                            .lock()
                            .push(("c.started".to_owned(), item.bytes.as_slice().to_vec()));
                        Ok::<(), std::convert::Infallible>(())
                    }
                }),
                ListenerOptions::default(),
            )
            .expect("register wire emit observer");

        let math_calls = Arc::new(AtomicUsize::new(0));
        let math_plugin = ForeignPlugin::new(
            "rust.host.math.provider",
            Arc::new(RustMathHostExecutor {
                calls: Arc::clone(&math_calls),
            }),
        );
        let math_input = math_plugin.prepare(()).unwrap();
        let math_handle = root
            .spawn(PreparedPlugin::from_input(math_plugin, math_input))
            .await
            .expect("spawn rust math");

        let c_exec = CAbiExecutor::new();
        let preloaded_c_lib = CAbiExecutor::load_library(
            &so_path,
            cordis_executor::StagePolicy::default(),
            NativeUnloadPolicy::UnloadOnDrop,
            None,
        )
        .expect("preload C ABI library");
        assert!(preloaded_c_lib.staged_path().exists());
        assert_eq!(
            preloaded_c_lib.staged_lease().path(),
            preloaded_c_lib.staged_path()
        );
        assert!(preloaded_c_lib.preloaded_runtime().is_none());
        assert_eq!(
            preloaded_c_lib.unload_policy(),
            NativeUnloadPolicy::UnloadOnDrop
        );
        assert!(preloaded_c_lib.has_service_dispatch());
        assert!(format!("{preloaded_c_lib:?}").contains("LoadedCAbiLibrary"));
        let from_loaded_def =
            CAbiDefinition::from_loaded("c.echo.from_loaded", Arc::clone(&preloaded_c_lib))
                .with_config_bytes(b"{}".to_vec())
                .with_inject(cordis_core::InjectSpec::none());
        assert_eq!(
            from_loaded_def.unload_policy(),
            NativeUnloadPolicy::UnloadOnDrop
        );
        let _ = c_exec
            .prepare_change(from_loaded_def)
            .expect("prepare_change from preloaded C library");
        drop(preloaded_c_lib);

        let denied_c_def: CAbiDefinition = CAbiDefinition::from_path("c.echo.denied", &so_path)
            .with_stage_policy(cordis_executor::StagePolicy::default())
            .with_unload_policy(NativeUnloadPolicy::UnloadOnDrop)
            .into();
        assert_eq!(
            denied_c_def.unload_policy(),
            NativeUnloadPolicy::UnloadOnDrop
        );
        let denied_err = root
            .spawn(c_exec.prepare_plugin(denied_c_def).expect("prepare denied C plugin"))
            .await
            .expect_err("default restricted authority must deny C ABI hostcalls");
        assert!(
            denied_err
                .to_string()
                .contains(&format!("status {STATUS_PERMISSION_DENIED}")),
            "expected STATUS_PERMISSION_DENIED ({STATUS_PERMISSION_DENIED}), got: {denied_err}",
        );
        assert_eq!(c_exec.live_instance_count(), 0);
        assert_eq!(math_calls.load(Ordering::SeqCst), 0);

        let c_def = CAbiDefinition::from_path("c.echo.plugin", &so_path)
            .with_authority(standard_test_authority("c.echo.plugin", &[]))
            .with_unload_policy(NativeUnloadPolicy::UnloadOnDrop);
        let c_handle = root
            .spawn(c_exec.prepare_plugin(c_def).expect("prepare C plugin"))
            .await
            .expect("spawn C plugin");
        assert_eq!(c_handle.state(), FiberState::Active);
        assert_eq!(c_exec.live_instance_count(), 1);
        assert_eq!(math_calls.load(Ordering::SeqCst), 1);
        assert!(
            observed_events
                .lock()
                .iter()
                .any(|(name, _)| name == "c.started"),
            "expected C .so to emit c.started event"
        );

        let mut cbor_req = Vec::new();
        ciborium::into_writer(&serde_json::json!({"hello": "c-abi"}), &mut cbor_req).unwrap();
        let cbor_resp = call_portable_service(
            &root,
            "c.echo",
            CodecSet::polyglot_default(),
            CodecId::Cbor,
            cbor_req.clone(),
        )
        .await;
        assert_eq!(cbor_resp.codec, CodecId::Cbor);
        assert_eq!(cbor_resp.payload, cbor_req);

        let json_req = br#"{"hello":"json"}"#.to_vec();
        let json_resp = call_portable_service(
            &root,
            "c.echo",
            CodecSet::new(vec![CodecId::Json]),
            CodecId::Json,
            json_req.clone(),
        )
        .await;
        assert_eq!(json_resp.codec, CodecId::Json);
        assert_eq!(json_resp.payload, json_req);

        c_handle.dispose().await.expect("dispose C plugin");
        assert_eq!(c_exec.live_instance_count(), 0);
        math_handle.dispose().await.expect("dispose rust math");
        obs_reg.remove();
    }

    async fn wasmtime_executor_auto_routes_core_wasm_c_abi_and_releases_stores() {
        let wasm_bytes = build_core_wasm_c_abi_module(false, false);
        assert_eq!(
            detect_wasm_artifact_kind(&wasm_bytes).unwrap(),
            WasmArtifactKind::CoreModule
        );

        let root = Context::new();
        let observed_events = Arc::new(Mutex::new(Vec::<(String, Vec<u8>)>::new()));
        let obs_clone = Arc::clone(&observed_events);
        let obs_reg = root
            .on_wire_with(
                "corewasm.started",
                cordis_core::event::WireCodecMask::from_bits(0x0F),
                observer(move |_, item: OpaqueWirePayload| {
                    let obs_clone = Arc::clone(&obs_clone);
                    async move {
                        obs_clone
                            .lock()
                            .push(("corewasm.started".to_owned(), item.bytes.as_slice().to_vec()));
                        Ok::<(), std::convert::Infallible>(())
                    }
                }),
                ListenerOptions::default(),
            )
            .expect("register wire emit observer");

        let math_calls = Arc::new(AtomicUsize::new(0));
        let math_plugin = ForeignPlugin::new(
            "rust.host.math.provider",
            Arc::new(RustMathHostExecutor {
                calls: Arc::clone(&math_calls),
            }),
        );
        let math_input = math_plugin.prepare(()).unwrap();
        let math_handle = root
            .spawn(PreparedPlugin::from_input(math_plugin, math_input))
            .await
            .expect("spawn rust math");

        let exec = WasmtimeExecutor::new().expect("create WasmtimeExecutor");
        let def = WasmComponentDefinition::from_bytes("corewasm.echo", "corewasm.echo", wasm_bytes)
            .expect("auto-accept Core Wasm Module")
            .with_authority(standard_test_authority("corewasm.echo", &[]));
        assert_eq!(def.artifact_kind(), WasmArtifactKind::CoreModule);

        let handle = root
            .spawn(exec.prepare_plugin(def).expect("prepare Core Wasm"))
            .await
            .expect("spawn Core Wasm");
        assert_eq!(handle.state(), FiberState::Active);
        assert_eq!(exec.live_store_count(), 1);
        assert_eq!(math_calls.load(Ordering::SeqCst), 1);
        assert!(
            observed_events
                .lock()
                .iter()
                .any(|(name, _)| name == "corewasm.started"),
            "expected Core Wasm plugin to emit corewasm.started event"
        );

        let mut cbor_req = Vec::new();
        ciborium::into_writer(
            &serde_json::json!({"from": "rust-to-corewasm"}),
            &mut cbor_req,
        )
        .unwrap();
        let resp = call_portable_service(
            &root,
            "corewasm.echo",
            CodecSet::polyglot_default(),
            CodecId::Cbor,
            cbor_req.clone(),
        )
        .await;
        assert_eq!(resp.codec, CodecId::Cbor);
        assert_eq!(resp.payload, cbor_req);

        handle.dispose().await.expect("dispose Core Wasm");
        assert_eq!(exec.live_store_count(), 0);
        math_handle.dispose().await.expect("dispose math");
        obs_reg.remove();
    }

    async fn invalid_symbols_malformed_buffers_and_guest_traps_fail_cleanly() {
        let (_empty_dir, empty_so) =
            compile_c_so("cordis_c_abi_empty", "int dummy_symbol(void) { return 0; }\n");
        let c_exec = CAbiExecutor::new();
        let Err(err) = c_exec.prepare_plugin(
            CAbiDefinition::from_path("bad.c", &empty_so)
                .with_unload_policy(NativeUnloadPolicy::UnloadOnDrop),
        ) else {
            panic!("missing symbols must fail");
        };
        assert!(matches!(err, CAbiLoadError::MissingSymbol { .. }));

        let root = Context::new();
        let wasm_exec = WasmtimeExecutor::new().expect("create WasmtimeExecutor");

        let missing_sym_wasm = wat::parse_str("(module (memory (export \"memory\") 1))").unwrap();
        let def_missing =
            WasmComponentDefinition::from_bytes("bad.syms", "bad.syms", missing_sym_wasm).unwrap();
        let err = root
            .spawn(wasm_exec.prepare_plugin(def_missing).unwrap())
            .await
            .expect_err("missing required Core Wasm exports must fail")
            .to_string();
        assert!(
            err.contains("cordis_alloc") || err.contains("missing"),
            "expected missing export diagnostic, got: {err}"
        );
        assert_eq!(wasm_exec.live_store_count(), 0);

        let trap_wasm = build_core_wasm_c_abi_module(true, false);
        let def_trap =
            WasmComponentDefinition::from_bytes("bad.trap", "bad.trap", trap_wasm).unwrap();
        let err = root
            .spawn(wasm_exec.prepare_plugin(def_trap).unwrap())
            .await
            .expect_err("trapping Core Wasm entry must fail")
            .to_string();
        assert!(
            err.contains("trap")
                || err.contains("unreachable")
                || err.contains("cordis_plugin_entry"),
            "expected trap diagnostic, got: {err}"
        );
        assert_eq!(wasm_exec.live_store_count(), 0);

        let oob_wasm = build_core_wasm_c_abi_module(false, true);
        let def_oob = WasmComponentDefinition::from_bytes("bad.oob", "bad.oob", oob_wasm).unwrap();
        let err = root
            .spawn(wasm_exec.prepare_plugin(def_oob).unwrap())
            .await
            .expect_err("out-of-bounds buffer pointer must fail with STATUS_INVALID_ARG")
            .to_string();
        assert!(
            err.contains(&format!("status {STATUS_INVALID_ARG}"))
                || err.contains(&STATUS_INVALID_ARG.to_string()),
            "expected STATUS_INVALID_ARG ({STATUS_INVALID_ARG}) diagnostic, got: {err}"
        );
        assert_eq!(wasm_exec.live_store_count(), 0);
    }

    async fn core_wasm_host_call_rejects_invalid_out_ptrs_before_emitting_event() {
        let payload = r#"{"event":"corewasm.should_not_emit","payload":{"ok":true}}"#;
        let payload_escaped = payload.replace('"', "\\\"");
        let payload_len = payload.len();

        let root = Context::new();
        let observed_events = Arc::new(Mutex::new(Vec::<(String, Vec<u8>)>::new()));
        let obs_clone = Arc::clone(&observed_events);
        let obs_reg = root
            .on_wire_with(
                "corewasm.should_not_emit",
                cordis_core::event::WireCodecMask::from_bits(0x0F),
                observer(move |_, item: OpaqueWirePayload| {
                    let obs_clone = Arc::clone(&obs_clone);
                    async move {
                        obs_clone.lock().push((
                            "corewasm.should_not_emit".to_owned(),
                            item.bytes.as_slice().to_vec(),
                        ));
                        Ok::<(), std::convert::Infallible>(())
                    }
                }),
                ListenerOptions::default(),
            )
            .expect("register wire emit observer");

        let wasm_exec = WasmtimeExecutor::new().expect("create WasmtimeExecutor");
        let cases = [
            ("mismatched_ptr_only", 512_i32, 0_i32),
            ("mismatched_len_only", 0_i32, 516_i32),
            ("oob_out_ptr", 65_534_i32, 516_i32),
            ("oob_out_len", 512_i32, 65_536_i32),
            ("overflow_out_ptr", -2_i32, 516_i32),
        ];

        for (case_name, out_ptr_ptr, out_len_ptr) in cases {
            let wat = format!(
                r#"
(module
  (import "cordis" "cordis_host_call"
    (func $host_call (param i32 i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 1024) "{payload_escaped}")
  (func (export "cordis_alloc") (param $len i32) (result i32)
    (i32.const 4096))
  (func (export "cordis_free") (param $ptr i32) (param $len i32)
    nop)
  (func (export "cordis_plugin_entry") (param $cfg_ptr i32) (param $cfg_len i32) (result i32)
    (call $host_call
      (i32.const 3)
      (i32.const 1024)
      (i32.const {payload_len})
      (i32.const {out_ptr_ptr})
      (i32.const {out_len_ptr})))
)
"#
            );
            let wasm_bytes = wat::parse_str(&wat).expect("parse core wasm WAT");
            let plugin_id = format!("bad.outptr.{case_name}");
            let def = WasmComponentDefinition::from_bytes(&plugin_id, &plugin_id, wasm_bytes)
                .expect("create Core Wasm definition");
            let err = root
                .spawn(wasm_exec.prepare_plugin(def).expect("prepare Core Wasm"))
                .await
                .expect_err("invalid output pointers must fail with STATUS_INVALID_ARG")
                .to_string();
            assert!(
                err.contains(&format!("status {STATUS_INVALID_ARG}"))
                    || err.contains(&STATUS_INVALID_ARG.to_string()),
                "case `{case_name}`: expected STATUS_INVALID_ARG ({STATUS_INVALID_ARG}), got: {err}"
            );
            assert!(
                observed_events.lock().is_empty(),
                "case `{case_name}`: event must not be emitted when output pointers are invalid"
            );
            assert_eq!(
                wasm_exec.live_store_count(),
                0,
                "case `{case_name}`: failed store must be released"
            );
        }
        obs_reg.remove();
    }
}
