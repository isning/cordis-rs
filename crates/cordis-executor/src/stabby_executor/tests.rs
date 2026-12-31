#[path = "event_and_perm_tests.rs"]
mod event_and_perm_tests;

use cordis_core::Context as CoreContext;
use std::convert::Infallible;

use super::*;
#[cfg(not(miri))]
use crate::test_harness::{self as harness, cordis_test};

const _: () = assert!(
    KNOWN_LISTENER_FLAGS
        == (c_abi_v1::LISTENER_FLAG_ONCE
            | c_abi_v1::LISTENER_FLAG_PREPEND
            | c_abi_v1::LISTENER_FLAG_GLOBAL)
);

pub(super) fn standard_test_authority(plugin_id: &str) -> Arc<PluginAuthority> {
    let policy = cordis_permissions::PermissionPolicyConfig {
        preset: cordis_permissions::PermissionPreset::Standard,
        ..Default::default()
    };
    let grant = cordis_permissions::PermissionGrant::compile(
        plugin_id,
        &cordis_permissions::PermissionEntitlements::default(),
        None,
        &policy,
        None,
    )
    .expect("compile standard test authority");
    Arc::new(PluginAuthority::from_grant(grant))
}

pub(super) extern "C" fn noop_descriptor() -> AbiOutcome<AbiPluginDescriptor> {
    AbiOutcome::Ok(AbiPluginDescriptor {
        name: AbiStr::from("test.dummy"),
        version: AbiStr::from("0.1.0"),
        inject: StabbyVec::new(),
        permissions: StabbyOption::None(),
        locales: StabbyOption::None(),
        flags: 0,
    })
}

pub(super) extern "C" fn noop_apply(_host: AbiHostContext, _cfg: AbiBytes) -> AbiFuture<()> {
    AbiFuture::ready(AbiOutcome::Ok(()))
}

pub(super) struct CaptureExecutor(pub(super) Arc<Mutex<Option<ForeignContext>>>);

impl PluginExecutor for CaptureExecutor {
    type Config = ();
    type Definition = ();
    type Instance = CaptureInstance;
    type Error = Infallible;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    fn instantiate(&self, (): ()) -> ExecutorFuture<'_, Result<CaptureInstance, Infallible>> {
        let slot = Arc::clone(&self.0);
        Box::pin(async move { Ok(CaptureInstance(slot)) })
    }
}

pub(super) struct CaptureInstance(Arc<Mutex<Option<ForeignContext>>>);

impl ForeignInstance for CaptureInstance {
    type Error = Infallible;

    fn activate(&mut self, context: ForeignContext) -> ExecutorFuture<'_, Result<(), Infallible>> {
        *self.0.lock() = Some(context);
        Box::pin(async { Ok(()) })
    }

    fn close(self) -> ExecutorFuture<'static, Result<(), Infallible>> {
        Box::pin(async { Ok(()) })
    }
}

pub(super) fn make_in_process_library(
    name: &str,
    apply: extern "C" fn(AbiHostContext, AbiBytes) -> AbiFuture<()>,
) -> Arc<StabbyLoadedLibrary> {
    Arc::new(StabbyLoadedLibrary {
        entry: StabbyPluginEntry {
            abi_version: ABI_VERSION,
            descriptor: noop_descriptor,
            apply,
        },
        descriptor: AbiPluginDescriptor {
            name: AbiStr::from(name),
            version: AbiStr::from("0.1.0"),
            inject: StabbyVec::new(),
            permissions: StabbyOption::None(),
            locales: StabbyOption::None(),
            flags: 0,
        },
        backing: StabbyLibraryBacking::InProcess {
            policy: NativeUnloadPolicy::RetainMapping,
        },
        path: PathBuf::new(),
    })
}

pub(super) fn make_dummy_bridge(context: ForeignContext, name: &str) -> Arc<StabbyHostBridge> {
    let dummy_library = make_in_process_library(name, noop_apply);
    let scope = HostAsyncScope::bind(&context).expect("bind host async scope");
    Arc::new(StabbyHostBridge {
        context,
        scope,
        native_abi_table: Arc::new(NativeAbiTable::new()),
        authority: default_restricted_authority("test.stabby.bridge"),
        generation_state: Arc::new(StabbyGenerationState::new()),
        codec_cache: Arc::new(PortableCodecCache::new()),
        next_realm_id: Arc::new(AtomicU64::new(1)),
        realm_id: 0,
        _realm_cache_guard: None,
        lib_keepalive_registered: Arc::new(Mutex::new(false)),
        effect_count: Arc::new(AtomicUsize::new(0)),
        spawned_task_count: Arc::new(AtomicUsize::new(0)),
        derived_context_count: Arc::new(AtomicUsize::new(0)),
        is_derived: false,
        _library: dummy_library,
    })
}

extern "C" fn echo_portable_dispatch(
    _state: *mut c_void,
    method: AbiStr,
    codec: WireCodec,
    payload: AbiBytes,
) -> AbiFuture<AbiEnvelope> {
    let mut out = format!("{}:", method.as_str()).into_bytes();
    out.extend_from_slice(payload.as_slice());
    AbiFuture::ready(AbiOutcome::Ok(AbiEnvelope::new(
        codec,
        AbiBytes::from_vec(out),
    )))
}

extern "C" fn portable_provider_apply(host: AbiHostContext, _cfg: AbiBytes) -> AbiFuture<()> {
    let svc_name = "test.stabby.echo";
    let json_mask = CodecMask::from_codec(WireCodec::Json);
    let fp = ContractFingerprint::from_schema("test");

    let vtable = unsafe { &*host.vtable() };
    if (vtable.generation)(host.host_data()) == 0 {
        return AbiFuture::err(AbiError::internal("generation token must be non-zero"));
    }
    let pub_res = (vtable.provide_service)(
        host.host_data(),
        AbiProvideServiceRequest {
            name: AbiStr::from(svc_name),
            native_lane: StabbyOption::None(),
            portable_lane: StabbyOption::Some(AbiPortableServiceLane {
                contract_fingerprint: StabbyOption::Some(fp),
                codec_mask: json_mask,
                state: AbiOwnedPtr::new(1u8),
                dispatch: echo_portable_dispatch,
            }),
        },
    );
    if !matches!(pub_res, AbiOutcome::Ok(id) if id != 0) {
        return AbiFuture::err(AbiError::internal(format!(
            "provide_service failed: {pub_res:?}"
        )));
    }
    let queried_mask =
        (vtable.portable_service_codec_mask)(host.host_data(), AbiStr::from(svc_name));
    if !matches!(queried_mask, AbiOutcome::Ok(m) if m == json_mask) {
        return AbiFuture::err(AbiError::internal(format!(
            "expected Ok({json_mask:?}), got {queried_mask:?}"
        )));
    }
    AbiFuture::ready(AbiOutcome::Ok(()))
}

extern "C" fn portable_consumer_apply(host: AbiHostContext, _cfg: AbiBytes) -> AbiFuture<()> {
    let svc_name = "test.stabby.echo";
    let temp_svc = "test.stabby.temp";
    let method = "ping";
    let payload = br#"{"msg":"hello"}"#;
    let json_mask = CodecMask::from_codec(WireCodec::Json);
    let fp = ContractFingerprint::from_schema("test");

    let vtable = unsafe { &*host.vtable() };
    let listed = (vtable.list_portable_services)(host.host_data());
    if !matches!(
        listed,
        AbiOutcome::Ok(ref vec)
            if vec.as_slice().iter().any(|e| e.name.as_str() == svc_name && e.codec_mask == json_mask)
    ) {
        return AbiFuture::err(AbiError::internal(
            "list_portable_services missed echo service",
        ));
    }

    // Verify self provide + idempotent unpublish on a temporary service.
    let temp_id = match (vtable.provide_service)(
        host.host_data(),
        AbiProvideServiceRequest {
            name: AbiStr::from(temp_svc),
            native_lane: StabbyOption::None(),
            portable_lane: StabbyOption::Some(AbiPortableServiceLane {
                contract_fingerprint: StabbyOption::None(),
                codec_mask: json_mask,
                state: AbiOwnedPtr::new(1u8),
                dispatch: echo_portable_dispatch,
            }),
        },
    ) {
        AbiOutcome::Ok(id) => id,
        other => {
            return AbiFuture::err(AbiError::internal(format!(
                "temp provide_service failed: {other:?}"
            )));
        }
    };
    if !matches!(
        (vtable.unpublish_service)(host.host_data(), temp_id),
        AbiOutcome::Ok(())
    ) {
        return AbiFuture::err(AbiError::internal("unpublish_service failed"));
    }
    if !matches!(
        (vtable.unpublish_service)(host.host_data(), temp_id),
        AbiOutcome::Ok(())
    ) {
        return AbiFuture::err(AbiError::internal("idempotent unpublish_service failed"));
    }
    let after_mask = (vtable.portable_service_codec_mask)(host.host_data(), AbiStr::from(temp_svc));
    if !matches!(
        after_mask,
        AbiOutcome::Err(ref e) if e.status == AbiStatusCode::NotFound
    ) {
        return AbiFuture::err(AbiError::internal(format!(
            "expected NotFound after unpublish, got {after_mask:?}"
        )));
    }

    let call_fut = (vtable.call_portable_service)(
        host.host_data(),
        AbiStr::from(svc_name),
        StabbyOption::Some(fp),
        WireCodec::Json,
        AbiStr::from(method),
        AbiBytes::from_slice(payload),
    );

    AbiFuture::new(async move {
        let _keep_host = host;
        match call_fut.await {
            AbiOutcome::Ok(env) => {
                if env.codec != WireCodec::Json {
                    return AbiOutcome::Err(AbiError::internal(format!(
                        "expected JSON codec, got {:?}",
                        env.codec
                    )));
                }
                let expected = br#"ping:{"msg":"hello"}"#;
                if env.payload.as_slice() != expected {
                    return AbiOutcome::Err(AbiError::internal(format!(
                        "unexpected payload: {}",
                        String::from_utf8_lossy(env.payload.as_slice())
                    )));
                }
                AbiOutcome::Ok(())
            }
            other => AbiOutcome::Err(AbiError::internal(format!(
                "expected AbiOutcome::Ok, got {other:?}"
            ))),
        }
    })
}

#[cfg(not(miri))]
cordis_test! {
async fn stabby_instance_portable_service_provide_call_and_unpublish_roundtrip() {
    let provider_exec = Arc::new(StabbyExecutor {
        library: make_in_process_library(
            "test.stabby.portable_provider",
            portable_provider_apply,
        ),
        native_abi_table: Arc::new(NativeAbiTable::new()),
        authority: standard_test_authority("test.stabby.portable.provider"),
    });
    let consumer_exec = Arc::new(StabbyExecutor {
        library: make_in_process_library(
            "test.stabby.portable_consumer",
            portable_consumer_apply,
        ),
        native_abi_table: Arc::new(NativeAbiTable::new()),
        authority: standard_test_authority("test.stabby.portable.consumer"),
    });

    let root = CoreContext::new();
    let prov_handle = root
        .spawn(provider_exec.prepare_plugin(serde_json::json!({})).unwrap())
        .await
        .expect("spawn stabby portable provider");
    let cons_handle = root
        .spawn(consumer_exec.prepare_plugin(serde_json::json!({})).unwrap())
        .await
        .expect("stabby portable service list + call + unpublish roundtrip must succeed");
    cons_handle.dispose().await.unwrap();
    prov_handle.dispose().await.unwrap();
}

async fn host_provide_service_rejects_empty_mask_or_null_state_before_keepalive() {
    let root = CoreContext::new();
    let captured = Arc::new(Mutex::new(None));
    let plugin = ForeignPlugin::new(
        "test.stabby.provide_validation",
        Arc::new(CaptureExecutor(Arc::clone(&captured))),
    );
    let input = Plugin::prepare(&plugin, ()).unwrap();
    let handle = root
        .spawn(PreparedPlugin::from_input(plugin, input))
        .await
        .unwrap();
    let context = captured.lock().take().expect("captured ForeignContext");
    context
        .bind_portable_execution_domain(
            cordis_core::__internal::PortableExecutionDomain::reentrant(),
        )
        .unwrap();

    let mut bridge = make_dummy_bridge(context, "test.dummy.provide");
    Arc::get_mut(&mut bridge).unwrap().authority =
        standard_test_authority("test.stabby.provide_validation");
    let host_data = Arc::as_ptr(&bridge) as *mut c_void;

    // 1. Null state in portable_lane rejected without arming keepalive.
    let res_null_state = host_provide_service(
        host_data,
        AbiProvideServiceRequest {
            name: AbiStr::from("test.service.null_state"),
            native_lane: StabbyOption::None(),
            portable_lane: StabbyOption::Some(AbiPortableServiceLane {
                contract_fingerprint: StabbyOption::None(),
                codec_mask: CodecMask::from_codec(WireCodec::Json),
                state: AbiOwnedPtr::null(),
                dispatch: echo_portable_dispatch,
            }),
        },
    );
    assert!(
        matches!(res_null_state, AbiOutcome::Err(ref e) if e.status == AbiStatusCode::InvalidArg)
    );
    assert!(!*bridge.lib_keepalive_registered.lock());

    // 2. Empty codec_mask rejected without arming keepalive.
    let res_empty_mask = host_provide_service(
        host_data,
        AbiProvideServiceRequest {
            name: AbiStr::from("test.service.invalid_mask"),
            native_lane: StabbyOption::None(),
            portable_lane: StabbyOption::Some(AbiPortableServiceLane {
                contract_fingerprint: StabbyOption::None(),
                codec_mask: CodecMask::EMPTY,
                state: AbiOwnedPtr::new(1u8),
                dispatch: echo_portable_dispatch,
            }),
        },
    );
    assert!(
        matches!(res_empty_mask, AbiOutcome::Err(ref e) if e.status == AbiStatusCode::InvalidArg)
    );
    assert!(!*bridge.lib_keepalive_registered.lock());

    drop(bridge);
    handle.dispose().await.unwrap();
}

async fn runtime_native_bridge_and_vtable_wire_prefix_observer_and_realm_matrix() {
    use cordis_plugin_abi::core_bridge::{
        CallPortableRequest, NativeBridgeService, RegisterEventRequest, RegisterWirePrefixRequest,
    };

    struct CaptureCoreCtx(Arc<Mutex<Option<CoreContext>>>);
    impl cordis_core::Plugin for CaptureCoreCtx {
        type Config = ();
        type Input = ();
        type PrepareError = Infallible;
        type ApplyError = Infallible;
        fn prepare(&self, (): ()) -> Result<(), Infallible> {
            Ok(())
        }
        async fn apply(&self, ctx: CoreContext, (): &()) -> Result<(), Infallible> {
            *self.0.lock() = Some(ctx);
            Ok(())
        }
    }

    extern "C" fn obs_cb(
        _: *mut c_void,
        _: AbiStr,
        _: StabbyOption<AbiPortableServiceEntry>,
    ) -> AbiFuture<()> {
        AbiFuture::ok(())
    }
    extern "C" fn prefix_reply_cb(
        _: *mut c_void,
        _: AbiStr,
        codec: WireCodec,
        payload: AbiBytes,
        _: StabbyOption<u64>,
    ) -> AbiFuture<StabbyOption<AbiEnvelope>> {
        AbiFuture::ok(StabbyOption::Some(AbiEnvelope::new(codec, payload)))
    }
    extern "C" fn prefix_err_cb(
        _: *mut c_void,
        _: AbiStr,
        _: WireCodec,
        _: AbiBytes,
        _: StabbyOption<u64>,
    ) -> AbiFuture<StabbyOption<AbiEnvelope>> {
        AbiFuture::err(AbiError::internal("prefix failed"))
    }
    extern "C" fn ev_once_cb(
        _: *mut c_void,
        codec: WireCodec,
        payload: AbiBytes,
        _: AbiAroundNext,
    ) -> AbiFuture<StabbyOption<AbiEnvelope>> {
        AbiFuture::ok(StabbyOption::Some(AbiEnvelope::new(codec, payload)))
    }

    let root = CoreContext::new();
    let _bridge_guard = install_native_bridge(&root).expect("install native bridge");
    let bridge_svc = root
        .try_service::<NativeBridgeService>()
        .expect("lookup NativeBridgeService");
    let ops = bridge_svc.ops();

    let provider_exec = Arc::new(StabbyExecutor {
        library: make_in_process_library("test.stabby.matrix_prov", portable_provider_apply),
        native_abi_table: Arc::new(NativeAbiTable::new()),
        authority: standard_test_authority("test.stabby.matrix_prov"),
    });
    let prov_handle = root
        .spawn(provider_exec.prepare_plugin(serde_json::json!({})).unwrap())
        .await
        .unwrap();

    let captured_core = Arc::new(Mutex::new(None));
    let cap_core_plugin = CaptureCoreCtx(Arc::clone(&captured_core));
    cordis_core::Plugin::prepare(&cap_core_plugin, ()).unwrap();
    let core_handle = root
        .spawn(PreparedPlugin::from_input(cap_core_plugin, ()))
        .await
        .unwrap();
    let child_ctx = captured_core.lock().take().expect("captured CoreContext");
    let _ = ForeignContext::try_new(child_ctx.clone())
        .unwrap()
        .bind_portable_execution_domain(
            cordis_core::__internal::PortableExecutionDomain::reentrant(),
        );

    // 1. RuntimeNativeBridge validation + portable service + observer + prefix/event ops.
    let dummy_report = cordis_plugin_abi::stabby_v1::AbiTypeReport {
        type_name: AbiStr::from("u64"),
        fingerprint: ContractFingerprint::from_schema("u64"),
        size: 8,
        align: 8,
    };
    assert!(ops.lookup_native(&child_ctx, "", &dummy_report).is_err());
    assert!(ops.lookup_native(&child_ctx, "missing.native.svc", &dummy_report).is_err());
    assert_eq!(
        ops.portable_service_codec_mask(&child_ctx, "test.stabby.echo")
            .unwrap(),
        CodecMask::from_codec(WireCodec::Json)
    );
    assert!(!ops.list_portable_services(&child_ctx).unwrap().is_empty());
    let obs_id = ops
        .observe_portable_services(&child_ctx, AbiOwnedPtr::null(), obs_cb)
        .expect("register portable service observer");
    assert!(ops.unregister_portable_observer(&child_ctx, obs_id).is_ok());
    assert!(ops.unregister_portable_observer(&child_ctx, obs_id).is_err());

    assert!(matches!(
        ops.call_portable(
            &child_ctx,
            CallPortableRequest {
                name: "",
                contract_fingerprint: None,
                codec: WireCodec::Json,
                method: "ping",
                payload: AbiBytes::EMPTY,
            }
        )
        .await,
        AbiOutcome::Err(_)
    ));
    assert!(matches!(
        ops.call_portable(
            &child_ctx,
            CallPortableRequest {
                name: "test.stabby.echo",
                contract_fingerprint: None,
                codec: WireCodec::Json,
                method: "",
                payload: AbiBytes::EMPTY,
            }
        )
        .await,
        AbiOutcome::Err(_)
    ));
    assert!(matches!(
        ops.call_portable(
            &child_ctx,
            CallPortableRequest {
                name: "test.stabby.echo",
                contract_fingerprint: None,
                codec: WireCodec::Json,
                method: "ping",
                payload: AbiBytes::from_slice(b"{}"),
            }
        )
        .await,
        AbiOutcome::Ok(_)
    ));

    // Prefix validation + once dispatch + error branch.
    assert!(
        ops.on_wire_prefix(
            &child_ctx,
            RegisterWirePrefixRequest {
                prefix: "pre.",
                flags: 0,
                codec_mask: CodecMask::EMPTY,
                state: AbiOwnedPtr::null(),
                callback: prefix_reply_cb,
            }
        )
        .is_err()
    );
    assert!(
        ops.on_wire_prefix(
            &child_ctx,
            RegisterWirePrefixRequest {
                prefix: "pre.",
                flags: 0x80,
                codec_mask: CodecMask::from_codec(WireCodec::Json),
                state: AbiOwnedPtr::null(),
                callback: prefix_reply_cb,
            }
        )
        .is_err()
    );
    let _p1 = ops
        .on_wire_prefix(
            &child_ctx,
            RegisterWirePrefixRequest {
                prefix: "pre.ok.",
                flags: c_abi_v1::LISTENER_FLAG_ONCE,
                codec_mask: CodecMask::from_codec(WireCodec::Json),
                state: AbiOwnedPtr::null(),
                callback: prefix_reply_cb,
            },
        )
        .expect("register once wire prefix");
    match ops
        .query_event(
            &child_ctx,
            "pre.ok.hit",
            Routing::Unscoped,
            WireCodec::Json,
            AbiBytes::from_slice(b"123"),
            Some(7),
        )
        .await
    {
        AbiOutcome::Ok(opt) => assert!(Option::<AbiEnvelope>::from(opt).is_some()),
        other => panic!("unexpected query_event outcome: {other:?}"),
    }
    match ops
        .query_event(
            &child_ctx,
            "pre.ok.miss",
            Routing::Unscoped,
            WireCodec::Json,
            AbiBytes::from_slice(b"123"),
            None,
        )
        .await
    {
        AbiOutcome::Ok(opt) => assert!(Option::<AbiEnvelope>::from(opt).is_none()),
        other => panic!("unexpected query_event miss outcome: {other:?}"),
    }
    let p_err = ops
        .on_wire_prefix(
            &child_ctx,
            RegisterWirePrefixRequest {
                prefix: "pre.err.",
                flags: 0,
                codec_mask: CodecMask::from_codec(WireCodec::Json),
                state: AbiOwnedPtr::null(),
                callback: prefix_err_cb,
            },
        )
        .unwrap();
    assert!(matches!(
        ops.emit_event(
            &child_ctx,
            "pre.err.boom",
            Routing::Unscoped,
            WireCodec::Json,
            AbiBytes::from_slice(b"{}"),
            None,
        )
        .await,
        AbiOutcome::Err(_)
    ));
    assert!(ops.unregister_event(&child_ctx, p_err).is_ok());
    assert!(ops.unregister_event(&child_ctx, p_err).is_err());

    let ev_once_id = ops
        .register_event(
            &child_ctx,
            RegisterEventRequest {
                event_name: "wf.once.ev",
                role: ROLE_MAPPER,
                flags: c_abi_v1::LISTENER_FLAG_ONCE,
                codec_mask: CodecMask::from_codec(WireCodec::Json),
                state: AbiOwnedPtr::null(),
                callback: ev_once_cb,
            },
        )
        .unwrap();
    let _ = ev_once_id;
    assert!(matches!(
        ops.waterfall_event(
            &child_ctx,
            "wf.once.ev",
            Routing::Unscoped,
            WireCodec::Json,
            AbiBytes::from_slice(b"\"hi\""),
            None,
        )
        .await,
        AbiOutcome::Ok(_)
    ));
    assert!(matches!(
        ops.emit_event(&child_ctx, "", Routing::Unscoped, WireCodec::Json, AbiBytes::EMPTY, None)
            .await,
        AbiOutcome::Err(_)
    ));
    assert!(matches!(
        ops.query_event(&child_ctx, "", Routing::Unscoped, WireCodec::Json, AbiBytes::EMPTY, None)
            .await,
        AbiOutcome::Err(_)
    ));
    assert!(matches!(
        ops.waterfall_event(
            &child_ctx,
            "",
            Routing::Unscoped,
            WireCodec::Json,
            AbiBytes::EMPTY,
            None,
        )
        .await,
        AbiOutcome::Err(_)
    ));

    // 2. Direct AbiHostVtable coverage for host_on_wire_prefix, host_observe_portable_services, and host_with_service_realms.
    let captured_fctx = Arc::new(Mutex::new(None));
    let f_plugin = ForeignPlugin::new(
        "test.stabby.vtable_matrix",
        Arc::new(CaptureExecutor(Arc::clone(&captured_fctx))),
    );
    let f_in = Plugin::prepare(&f_plugin, ()).unwrap();
    let f_handle = root
        .spawn(PreparedPlugin::from_input(f_plugin, f_in))
        .await
        .unwrap();
    let fctx = captured_fctx.lock().take().unwrap();
    fctx.bind_portable_execution_domain(
        cordis_core::__internal::PortableExecutionDomain::reentrant(),
    )
    .unwrap();
    let mut bridge = make_dummy_bridge(fctx, "test.stabby.vtable_matrix");
    Arc::get_mut(&mut bridge).unwrap().authority =
        standard_test_authority("test.stabby.vtable_matrix");
    let host_data = Arc::as_ptr(&bridge) as *mut c_void;

    let vt_obs = match host_observe_portable_services(host_data, AbiOwnedPtr::null(), obs_cb) {
        AbiOutcome::Ok(id) => id,
        other => panic!("host_observe_portable_services failed: {other:?}"),
    };
    assert!(matches!(
        host_unregister_portable_observer(host_data, vt_obs),
        AbiOutcome::Ok(())
    ));
    assert!(matches!(
        host_unregister_portable_observer(host_data, vt_obs),
        AbiOutcome::Err(_)
    ));

    assert!(matches!(
        host_on_wire_prefix(
            host_data,
            AbiStr::from("vt.pre."),
            0,
            CodecMask::EMPTY,
            AbiOwnedPtr::null(),
            prefix_reply_cb,
        ),
        AbiOutcome::Err(_)
    ));
    assert!(matches!(
        host_on_wire_prefix(
            host_data,
            AbiStr::from("vt.pre."),
            0x80,
            CodecMask::from_codec(WireCodec::Json),
            AbiOwnedPtr::null(),
            prefix_reply_cb,
        ),
        AbiOutcome::Err(_)
    ));
    let vt_pre_id = match host_on_wire_prefix(
        host_data,
        AbiStr::from("vt.pre."),
        c_abi_v1::LISTENER_FLAG_ONCE,
        CodecMask::from_codec(WireCodec::Json),
        AbiOwnedPtr::null(),
        prefix_reply_cb,
    ) {
        AbiOutcome::Ok(id) => id,
        other => panic!("host_on_wire_prefix failed: {other:?}"),
    };
    let _ = vt_pre_id;
    match host_query_event(
        host_data,
        AbiStr::from("vt.pre.echo"),
        StabbyOption::None(),
        WireCodec::Json,
        AbiBytes::from_slice(b"77"),
        StabbyOption::None(),
    )
    .await
    {
        AbiOutcome::Ok(opt) => assert!(Option::<AbiEnvelope>::from(opt).is_some()),
        other => panic!("unexpected host_query_event outcome: {other:?}"),
    }

    let mut bad_mappings = StabbyVec::new();
    bad_mappings.push(AbiRealmMapping {
        service_name: AbiStr::from("vt.svc"),
        realm_handle: 999_999,
    });
    assert!(matches!(
        host_with_service_realms(host_data, bad_mappings),
        AbiOutcome::Err(_)
    ));

    // Exercise invalid identifier & > MAX_HOST_HANDLES_PER_PLUGIN on host_with_service_realms.
    let mut invalid_svc_mappings = StabbyVec::new();
    invalid_svc_mappings.push(AbiRealmMapping {
        service_name: AbiStr::from(""),
        realm_handle: 1,
    });
    assert!(matches!(
        host_with_service_realms(host_data, invalid_svc_mappings),
        AbiOutcome::Err(_)
    ));
    let mut over_limit_mappings = StabbyVec::with_capacity(MAX_HOST_HANDLES_PER_PLUGIN + 1);
    for _ in 0..=MAX_HOST_HANDLES_PER_PLUGIN {
        over_limit_mappings.push(AbiRealmMapping {
            service_name: AbiStr::from("vt.svc"),
            realm_handle: 1,
        });
    }
    assert!(matches!(
        host_with_service_realms(host_data, over_limit_mappings),
        AbiOutcome::Err(e) if e.status == AbiStatusCode::QuotaExceeded
    ));

    // Exercise empty-prefix domain check & callback None/Panicked/oversized paths on on_wire_prefix & host_on_wire_prefix.
    extern "C" fn prefix_none_cb(
        _state: *mut c_void,
        _event: AbiStr,
        _codec: WireCodec,
        _payload: AbiBytes,
        _origin: StabbyOption<u64>,
    ) -> AbiFuture<StabbyOption<AbiEnvelope>> {
        AbiFuture::ok(StabbyOption::None())
    }
    extern "C" fn prefix_panic_cb(
        _state: *mut c_void,
        _event: AbiStr,
        _codec: WireCodec,
        _payload: AbiBytes,
        _origin: StabbyOption<u64>,
    ) -> AbiFuture<StabbyOption<AbiEnvelope>> {
        AbiFuture::ready(AbiOutcome::Panicked(AbiStr::from("prefix-boom")))
    }
    extern "C" fn prefix_oversized_cb(
        _state: *mut c_void,
        _event: AbiStr,
        codec: WireCodec,
        _payload: AbiBytes,
        _origin: StabbyOption<u64>,
    ) -> AbiFuture<StabbyOption<AbiEnvelope>> {
        let huge = vec![b'x'; MAX_EVENT_PAYLOAD_BYTES + 16];
        AbiFuture::ok(StabbyOption::Some(AbiEnvelope {
            codec,
            payload: AbiBytes::from_vec(huge),
        }))
    }
    assert!(ops
        .on_wire_prefix(
            &child_ctx,
            RegisterWirePrefixRequest {
                prefix: "bad\0prefix",
                flags: 0,
                codec_mask: CodecMask::from_codec(WireCodec::Json),
                state: AbiOwnedPtr::null(),
                callback: prefix_none_cb,
            }
        )
        .is_err());
    let p_none = ops
        .on_wire_prefix(
            &child_ctx,
            RegisterWirePrefixRequest {
                prefix: "pre.none.",
                flags: 0,
                codec_mask: CodecMask::from_codec(WireCodec::Json),
                state: AbiOwnedPtr::null(),
                callback: prefix_none_cb,
            },
        )
        .unwrap();
    let p_panic = ops
        .on_wire_prefix(
            &child_ctx,
            RegisterWirePrefixRequest {
                prefix: "pre.panic.",
                flags: 0,
                codec_mask: CodecMask::from_codec(WireCodec::Json),
                state: AbiOwnedPtr::null(),
                callback: prefix_panic_cb,
            },
        )
        .unwrap();
    let p_huge = ops
        .on_wire_prefix(
            &child_ctx,
            RegisterWirePrefixRequest {
                prefix: "pre.huge.",
                flags: 0,
                codec_mask: CodecMask::from_codec(WireCodec::Json),
                state: AbiOwnedPtr::null(),
                callback: prefix_oversized_cb,
            },
        )
        .unwrap();
    assert!(matches!(
        ops.query_event(
            &child_ctx,
            "pre.none.item",
            Routing::Unscoped,
            WireCodec::Json,
            AbiBytes::from_slice(b"1"),
            None,
        )
        .await,
        AbiOutcome::Ok(_)
    ));
    assert!(matches!(
        ops.query_event(
            &child_ctx,
            "pre.panic.item",
            Routing::Unscoped,
            WireCodec::Json,
            AbiBytes::from_slice(b"1"),
            None,
        )
        .await,
        AbiOutcome::Err(_)
    ));
    assert!(matches!(
        ops.query_event(
            &child_ctx,
            "pre.huge.item",
            Routing::Unscoped,
            WireCodec::Json,
            AbiBytes::from_slice(b"1"),
            None,
        )
        .await,
        AbiOutcome::Err(_)
    ));
    ops.unregister_event(&child_ctx, p_none).unwrap();
    ops.unregister_event(&child_ctx, p_panic).unwrap();
    ops.unregister_event(&child_ctx, p_huge).unwrap();

    // Same matrix on host_on_wire_prefix (empty prefix + None + Panicked + oversized).
    let vt_empty_pre = match host_on_wire_prefix(
        host_data,
        AbiStr::from(""),
        0,
        CodecMask::from_codec(WireCodec::Json),
        AbiOwnedPtr::null(),
        prefix_none_cb,
    ) {
        AbiOutcome::Ok(id) => id,
        other => panic!("empty prefix with Standard authority must succeed: {other:?}"),
    };
    assert!(matches!(
        host_unregister_event(host_data, vt_empty_pre),
        AbiOutcome::Ok(())
    ));
    for (pfx, cb) in [
        ("vt.pnone.", prefix_none_cb as WirePrefixCallbackFn),
        ("vt.ppanic.", prefix_panic_cb as WirePrefixCallbackFn),
        ("vt.phuge.", prefix_oversized_cb as WirePrefixCallbackFn),
    ] {
        let id = match host_on_wire_prefix(
            host_data,
            AbiStr::from(pfx),
            0,
            CodecMask::from_codec(WireCodec::Json),
            AbiOwnedPtr::null(),
            cb,
        ) {
            AbiOutcome::Ok(id) => id,
            other => panic!("host_on_wire_prefix({pfx}) failed: {other:?}"),
        };
        let _ = host_query_event(
            host_data,
            AbiStr::from(format!("{pfx}x")),
            StabbyOption::None(),
            WireCodec::Json,
            AbiBytes::from_slice(b"1"),
            StabbyOption::None(),
        )
        .await;
        let _ = host_unregister_event(host_data, id);
    }

    // Exercise load refusals, portable service observers, LISTENER_FLAG_ONCE eviction,
    // query/waterfall bounds, and ROLE_AROUND continuation guards.
    assert!(
        StabbyExecutor::load(
            std::path::Path::new("/nonexistent/cordis-missing-stabby.so"),
            StabbyLoadOptions::default(),
        )
        .is_err()
    );
    let bad_stabby_lease =
        crate::library_staging::stage_dynamic_library_bytes_lease(b"not-an-elf", "bad_stabby")
            .expect("stage non-elf stabby lease");
    assert!(StabbyExecutor::load_from_lease(bad_stabby_lease, StabbyLoadOptions::default()).is_err());

    extern "C" fn noop_portable_obs(
        _st: *mut c_void,
        _name: AbiStr,
        _entry: StabbyOption<cordis_plugin_abi::stabby_v1::AbiPortableServiceEntry>,
    ) -> AbiFuture<()> {
        AbiFuture::ok(())
    }
    let obs_id = ops
        .observe_portable_services(&child_ctx, AbiOwnedPtr::null(), noop_portable_obs)
        .expect("observe_portable_services");
    ops.unregister_portable_observer(&child_ctx, obs_id)
        .expect("unregister_portable_observer");
    assert!(ops.unregister_portable_observer(&child_ctx, 999_999).is_err());

    let h_obs = match host_observe_portable_services(
        host_data,
        AbiOwnedPtr::null(),
        noop_portable_obs,
    ) {
        AbiOutcome::Ok(id) => id,
        other => panic!("host_observe_portable_services failed: {other:?}"),
    };
    assert!(matches!(
        host_unregister_portable_observer(host_data, h_obs),
        AbiOutcome::Ok(())
    ));
    assert!(matches!(
        host_unregister_portable_observer(host_data, 999_999),
        AbiOutcome::Err(_)
    ));

    extern "C" fn once_obs_cb(
        _st: *mut c_void,
        _codec: WireCodec,
        _payload: AbiBytes,
        _next: AbiAroundNext,
    ) -> AbiFuture<StabbyOption<AbiEnvelope>> {
        AbiFuture::ok(StabbyOption::None())
    }
    extern "C" fn around_fallthrough_cb(
        _st: *mut c_void,
        _codec: WireCodec,
        _payload: AbiBytes,
        _next: AbiAroundNext,
    ) -> AbiFuture<StabbyOption<AbiEnvelope>> {
        // Return None without calling `next` so `guard.take()` auto-invokes `next_fn`.
        AbiFuture::ok(StabbyOption::None())
    }
    extern "C" fn around_oversized_next_cb(
        _st: *mut c_void,
        codec: WireCodec,
        _payload: AbiBytes,
        next: AbiAroundNext,
    ) -> AbiFuture<StabbyOption<AbiEnvelope>> {
        let huge = AbiBytes::from_vec(vec![b'z'; MAX_EVENT_PAYLOAD_BYTES + 8]);
        let fut = next.call(codec, huge);
        AbiFuture::new(async move {
            match fut.await {
                AbiOutcome::Ok(env) => AbiOutcome::Ok(StabbyOption::Some(env)),
                AbiOutcome::Err(e) => AbiOutcome::Err(e),
                AbiOutcome::Panicked(d) => AbiOutcome::Panicked(d),
            }
        })
    }

    let _once_static = ops
        .register_event(
            &child_ctx,
            RegisterEventRequest {
                event_name: "once.static.ev",
                role: c_abi_v1::ROLE_OBSERVER,
                flags: c_abi_v1::LISTENER_FLAG_ONCE,
                codec_mask: CodecMask::from_codec(WireCodec::Json),
                state: AbiOwnedPtr::null(),
                callback: once_obs_cb,
            },
        )
        .unwrap();
    let _ = ops
        .emit_event(
            &child_ctx,
            "once.static.ev",
            Routing::Unscoped,
            WireCodec::Json,
            AbiBytes::from_slice(b"1"),
            None,
        )
        .await;

    let _once_vt = host_register_event_listener(
        host_data,
        AbiStr::from("once.vt.ev"),
        c_abi_v1::ROLE_OBSERVER,
        c_abi_v1::LISTENER_FLAG_ONCE,
        CodecMask::from_codec(WireCodec::Json),
        AbiOwnedPtr::null(),
        once_obs_cb,
    );
    let _ = host_emit_event(
        host_data,
        AbiStr::from("once.vt.ev"),
        StabbyOption::None(),
        WireCodec::Json,
        AbiBytes::from_slice(b"1"),
        StabbyOption::None(),
    )
    .await;

    let ar_fall_id = match host_register_event_listener(
        host_data,
        AbiStr::from("ar.fall.ev"),
        c_abi_v1::ROLE_AROUND,
        0,
        CodecMask::from_codec(WireCodec::Json),
        AbiOwnedPtr::null(),
        around_fallthrough_cb,
    ) {
        AbiOutcome::Ok(id) => id,
        other => panic!("{other:?}"),
    };
    assert!(matches!(
        ops.waterfall_event(
            &child_ctx,
            "ar.fall.ev",
            Routing::Unscoped,
            WireCodec::Json,
            AbiBytes::from_slice(b"9"),
            None,
        )
        .await,
        AbiOutcome::Ok(_)
    ));
    let _ = host_unregister_event(host_data, ar_fall_id);

    let ar_huge_id = match host_register_event_listener(
        host_data,
        AbiStr::from("ar.huge.ev"),
        c_abi_v1::ROLE_AROUND,
        0,
        CodecMask::from_codec(WireCodec::Json),
        AbiOwnedPtr::null(),
        around_oversized_next_cb,
    ) {
        AbiOutcome::Ok(id) => id,
        other => panic!("{other:?}"),
    };
    assert!(matches!(
        ops.waterfall_event(
            &child_ctx,
            "ar.huge.ev",
            Routing::Unscoped,
            WireCodec::Json,
            AbiBytes::from_slice(b"9"),
            None,
        )
        .await,
        AbiOutcome::Err(_)
    ));
    let _ = host_unregister_event(host_data, ar_huge_id);

    let huge_in = AbiBytes::from_vec(vec![b'q'; MAX_EVENT_PAYLOAD_BYTES + 1]);
    assert!(matches!(
        ops.query_event(
            &child_ctx,
            "",
            Routing::Unscoped,
            WireCodec::Json,
            AbiBytes::from_slice(b"1"),
            None,
        )
        .await,
        AbiOutcome::Err(_)
    ));
    assert!(matches!(
        ops.query_event(
            &child_ctx,
            "q.huge",
            Routing::Unscoped,
            WireCodec::Json,
            huge_in.clone(),
            None,
        )
        .await,
        AbiOutcome::Err(_)
    ));
    assert!(matches!(
        ops.waterfall_event(
            &child_ctx,
            "",
            Routing::Unscoped,
            WireCodec::Json,
            AbiBytes::from_slice(b"1"),
            None,
        )
        .await,
        AbiOutcome::Err(_)
    ));
    assert!(matches!(
        ops.waterfall_event(
            &child_ctx,
            "w.huge",
            Routing::Unscoped,
            WireCodec::Json,
            huge_in,
            None,
        )
        .await,
        AbiOutcome::Err(_)
    ));

    // Exercise in-process Stabby SDK Context against stabby-interop-contract (`run_provider` + `run_consumer`)
    // so both `stabby-interop-contract`'s stabby branch and `cordis_plugin_sdk::Context` Stabby methods are covered!
    let interop_dir = tempfile::tempdir().unwrap();
    let interop_log = interop_dir.path().join("inproc_stabby_obs.log");
    let interop_rep_unscoped = interop_dir.path().join("inproc_stabby_unscoped.json");
    let interop_rep_scoped = interop_dir.path().join("inproc_stabby_scoped.json");

    let prov_bridge = {
        let cap = Arc::new(Mutex::new(None));
        let fp = ForeignPlugin::new(
            "test.stabby.inproc.provider",
            Arc::new(CaptureExecutor(Arc::clone(&cap))),
        );
        let fin = Plugin::prepare(&fp, ()).unwrap();
        let fh = root.spawn(PreparedPlugin::from_input(fp, fin)).await.unwrap();
        let p_fctx = cap.lock().take().unwrap();
        p_fctx
            .bind_portable_execution_domain(
                cordis_core::__internal::PortableExecutionDomain::reentrant(),
            )
            .unwrap();
        let mut b = make_dummy_bridge(p_fctx, "test.stabby.inproc.provider");
        Arc::get_mut(&mut b).unwrap().authority =
            standard_test_authority("test.stabby.inproc.provider");
        (fh, b)
    };
    let prov_host_ctx = unsafe {
        cordis_plugin_abi::stabby_v1::AbiHostContext::from_raw_parts(
            Arc::into_raw(Arc::clone(&prov_bridge.1)) as *mut c_void,
            &STABBY_HOST_VTABLE,
        )
    };
    let sdk_prov_ctx = cordis_plugin_sdk::Context::from_stabby(prov_host_ctx);
    stabby_interop_contract::run_provider(
        sdk_prov_ctx,
        stabby_interop_contract::ProviderCfg {
            tag: "inproc-stabby".to_owned(),
            log_path: Some(interop_log.to_string_lossy().into_owned()),
            global_events: true,
        },
    )
    .await
    .expect("in-process stabby run_provider");

    for (scoped, rep_path) in [
        (false, &interop_rep_unscoped),
        (true, &interop_rep_scoped),
    ] {
        let cons_host_ctx = unsafe {
            cordis_plugin_abi::stabby_v1::AbiHostContext::from_raw_parts(
                Arc::into_raw(Arc::clone(&bridge)) as *mut c_void,
                &STABBY_HOST_VTABLE,
            )
        };
        let sdk_cons_ctx = cordis_plugin_sdk::Context::from_stabby(cons_host_ctx);
        assert!(
            sdk_cons_ctx
                .portable_service_codec_mask("sdk.interop.calc")
                .contains(WireCodec::Json)
        );
        assert!(
            sdk_cons_ctx
                .event_wire_codec_mask("sdk.interop.query")
                .contains(WireCodec::Json)
        );
        let pre_sub = sdk_cons_ctx
            .on_wire_prefix_query(
                "sdk.inproc.pre.",
                CodecMask::from_codec(WireCodec::Json),
                cordis_plugin_sdk::event::ListenerOptions::default(),
                |_ev, codec, bytes, _origin| async move { Ok(Some((codec, bytes))) },
            )
            .expect("stabby sdk on_wire_prefix_query");
        let pre_q: cordis_plugin_sdk::prelude::QueryOutcome<u32> = sdk_cons_ctx
            .query_portable(
                "sdk.inproc.pre.hit",
                cordis_plugin_sdk::prelude::Routing::Unscoped,
                &123u32,
                CodecMask::from_codec(WireCodec::Json),
            )
            .await
            .expect("query_portable hit prefix");
        assert_eq!(pre_q, cordis_plugin_sdk::prelude::QueryOutcome::Answer(123));
        pre_sub.unsubscribe().expect("unsubscribe prefix");
        let (_, tag_bytes) = sdk_cons_ctx
            .call_dynamic_portable(
                "sdk.interop.calc",
                "tag",
                WireCodec::Json,
                AbiBytes::from_slice(b"null"),
            )
            .await
            .expect("stabby call_dynamic_portable");
        let tag_json: serde_json::Value =
            serde_json::from_slice(tag_bytes.as_slice()).unwrap();
        assert_eq!(
            tag_json
                .as_str()
                .or_else(|| tag_json.get("Ok").and_then(serde_json::Value::as_str)),
            Some("inproc-stabby"),
            "{tag_json}"
        );
        let _ = sdk_cons_ctx
            .emit_portable(
                "sdk.interop.notify",
                cordis_plugin_sdk::prelude::Routing::Unscoped,
                &stabby_interop_contract::InteropMsg {
                    text: "sdk-emit".to_owned(),
                },
                CodecMask::from_codec(WireCodec::Json),
            )
            .await;
        let q_res: cordis_plugin_sdk::prelude::QueryOutcome<String> = sdk_cons_ctx
            .query_portable(
                "sdk.interop.query",
                cordis_plugin_sdk::prelude::Routing::Unscoped,
                &stabby_interop_contract::InteropMsg {
                    text: "ping:sdk-q".to_owned(),
                },
                CodecMask::from_codec(WireCodec::Json),
            )
            .await
            .expect("stabby query_portable");
        assert_eq!(
            q_res,
            cordis_plugin_sdk::prelude::QueryOutcome::Answer(
                "pong:inproc-stabby:ping:sdk-q".to_owned()
            )
        );
        let wf_res: String = sdk_cons_ctx
            .waterfall_portable::<String>(
                "sdk.interop.pipeline",
                cordis_plugin_sdk::prelude::Routing::Unscoped,
                &"sdk-wf".to_owned(),
                CodecMask::from_codec(WireCodec::Json),
            )
            .await
            .expect("stabby waterfall_portable");
        assert_eq!(wf_res, "around<inproc-stabby>([map:inproc-stabby]sdk-wf)");

        stabby_interop_contract::run_consumer(
            sdk_cons_ctx,
            stabby_interop_contract::ConsumerCfg {
                report_path: rep_path.to_string_lossy().into_owned(),
                scoped_events: scoped,
            },
        )
        .await
        .expect("in-process stabby run_consumer");
    }
    drop(prov_bridge.1);
    prov_bridge.0.dispose().await.unwrap();

    drop(bridge);
    f_handle.dispose().await.unwrap();
    core_handle.dispose().await.unwrap();
    prov_handle.dispose().await.unwrap();
}
}

#[test]
fn sharded_generational_slab_rejects_stale_tokens_wraps_generation_and_handles_concurrency() {
    let slab: Arc<ShardedGenerationalSlab<u64>> = Arc::new(ShardedGenerationalSlab::new());

    let tok1 = slab.insert(101).expect("insert 1");
    assert_ne!(tok1, 0);
    let (shard1, slot1, gen1) = ShardedGenerationalSlab::<u64>::unpack_token(tok1);
    assert_eq!(gen1, 1);
    assert_eq!(slab.take(tok1), Some(101));
    assert_eq!(slab.take(tok1), None, "double-take must return None");

    // Force generation wraparound at AROUND_GEN_MASK -> must wrap to 1 (never 0).
    {
        let mut inner = slab.shards[shard1].inner.lock();
        inner.slots[slot1].generation = AROUND_GEN_MASK;
        inner.slots[slot1].entry = Some(999);
        inner.free_list.clear();
    }
    let max_tok = ShardedGenerationalSlab::<u64>::pack_token(shard1, slot1, AROUND_GEN_MASK);
    assert_eq!(slab.take(max_tok), Some(999));
    {
        let inner = slab.shards[shard1].inner.lock();
        assert_eq!(inner.slots[slot1].generation, 1);
    }

    let handles: Vec<_> = (0..8)
        .map(|tid| {
            let slab = Arc::clone(&slab);
            std::thread::spawn(move || {
                for i in 0..256u64 {
                    let val = (tid as u64) * 10_000 + i;
                    let tok = slab.insert(val).expect("concurrent insert");
                    assert_eq!(slab.take(tok), Some(val));
                    assert_eq!(slab.take(tok), None);
                }
            })
        })
        .collect();
    for h in handles {
        h.join().expect("thread join");
    }
}

#[test]
fn validate_descriptor_structure_rejects_empty_string_sentinels() {
    let valid = AbiPluginDescriptor {
        name: AbiStr::from("demo.plugin"),
        version: AbiStr::from("1.2.3"),
        inject: StabbyVec::new(),
        permissions: StabbyOption::None(),
        locales: StabbyOption::None(),
        flags: 0,
    };
    assert!(validate_descriptor_structure(&valid).is_ok());

    let mut empty_perms = valid.clone();
    empty_perms.permissions = StabbyOption::Some(AbiStr::from(""));
    assert!(matches!(
        validate_descriptor_structure(&empty_perms),
        Err(StabbyLoadError::InvalidConfig(_))
    ));

    let mut empty_locales = valid;
    empty_locales.locales = StabbyOption::Some(AbiStr::from("   "));
    assert!(matches!(
        validate_descriptor_structure(&empty_locales),
        Err(StabbyLoadError::InvalidConfig(_))
    ));
}

cordis_test! {
async fn stabby_host_c_abi_and_codec_cache_quota_payload_and_rebind_contracts_hold() {
    use cordis_plugin_abi::core_bridge::{
        CallPortableRequest, NativeBridgeOps, RegisterEventRequest, RegisterWirePrefixRequest,
    };

    static ASYNC_CLEANUP_RAN: AtomicUsize = AtomicUsize::new(0);
    extern "C" fn dummy_obs_cb(_state: *mut c_void, _name: AbiStr, _entry: StabbyOption<AbiPortableServiceEntry>) -> AbiFuture<()> { AbiFuture::ok(()) }
    extern "C" fn noop_sync_cleanup(_state: *mut c_void) {}
    extern "C" fn err_async_cleanup(_state: *mut c_void) -> AbiFuture<()> {
        ASYNC_CLEANUP_RAN.fetch_add(1, Ordering::AcqRel);
        AbiFuture::err(AbiError::internal("async-cleanup-err"))
    }
    extern "C" fn panic_async_cleanup(_state: *mut c_void) -> AbiFuture<()> {
        ASYNC_CLEANUP_RAN.fetch_add(1, Ordering::AcqRel);
        AbiFuture::ready(AbiOutcome::Panicked(AbiStr::from("async-cleanup-panic")))
    }
    extern "C" fn noop_event_cb(
        _state: *mut c_void,
        _codec: WireCodec,
        _payload: AbiBytes,
        _next: AbiAroundNext,
    ) -> AbiFuture<StabbyOption<AbiEnvelope>> {
        AbiFuture::ok(StabbyOption::None())
    }
    extern "C" fn mode_prefix_cb(
        _state: *mut c_void,
        event_name: AbiStr,
        codec: WireCodec,
        _payload: AbiBytes,
        _origin: StabbyOption<u64>,
    ) -> AbiFuture<StabbyOption<AbiEnvelope>> {
        let ev = event_name.as_str();
        if ev.ends_with(".err") {
            AbiFuture::err(AbiError::internal("prefix-cb-err"))
        } else if ev.ends_with(".panicked") {
            AbiFuture::ready(AbiOutcome::Panicked(AbiStr::from("prefix-cb-panicked")))
        } else if ev.ends_with(".oversize") {
            AbiFuture::ok(StabbyOption::Some(AbiEnvelope::new(
                codec,
                AbiBytes::from_vec(vec![0u8; MAX_EVENT_PAYLOAD_BYTES + 1]),
            )))
        } else {
            AbiFuture::ok(StabbyOption::None())
        }
    }
    extern "C" fn mode_portable_cb(
        _state: *mut c_void,
        method: AbiStr,
        codec: WireCodec,
        _payload: AbiBytes,
    ) -> AbiFuture<AbiEnvelope> {
        match method.as_str() {
            "err" => AbiFuture::err(AbiError::invalid_arg("portable-err")),
            "panicked" => AbiFuture::ready(AbiOutcome::Panicked(AbiStr::from("portable-panicked"))),
            "oversize" => AbiFuture::ok(AbiEnvelope::new(
                codec,
                AbiBytes::from_vec(vec![0u8; MAX_PORTABLE_PAYLOAD_BYTES + 1]),
            )),
            _ => AbiFuture::ok(AbiEnvelope::new(codec, AbiBytes::from_slice(b"{}"))),
        }
    }

    ASYNC_CLEANUP_RAN.store(0, Ordering::Release);
    let root = CoreContext::with_config(
        cordis_core::RootConfig::new().with_runtime(tokio::runtime::Handle::current()),
    );
    let slot_a = Arc::new(Mutex::new(None));
    let plug_a = ForeignPlugin::new("quota.host", Arc::new(CaptureExecutor(Arc::clone(&slot_a))));
    let def_a = cordis_core::Plugin::prepare(&plug_a, ()).unwrap();
    let handle_a = root.spawn(cordis_core::PreparedPlugin::from_input(plug_a, def_a)).await.unwrap();
    let fctx_a = slot_a.lock().take().expect("captured fctx_a");
    fctx_a
        .bind_portable_execution_domain(cordis_core::__internal::PortableExecutionDomain::reentrant())
        .unwrap();

    // 1. StabbyHostBridge quota, payload bounds, and async cleanup failure/panic containment.
    let mut bridge = make_dummy_bridge(fctx_a.clone(), "quota.host");
    Arc::get_mut(&mut bridge).unwrap().authority = standard_test_authority("quota.host");
    let host_ptr = Arc::as_ptr(&bridge) as *mut c_void;

    assert!(matches!(
        host_register_async_effect(host_ptr, err_async_cleanup, AbiOwnedPtr::null()),
        AbiOutcome::Ok(())
    ));
    assert!(matches!(
        host_register_async_effect(host_ptr, panic_async_cleanup, AbiOwnedPtr::null()),
        AbiOutcome::Ok(())
    ));

    bridge.effect_count.store(MAX_HOST_HANDLES_PER_PLUGIN, Ordering::Release);
    assert!(matches!(
        host_register_effect(host_ptr, noop_sync_cleanup, AbiOwnedPtr::null()),
        AbiOutcome::Err(ref e) if e.status == AbiStatusCode::QuotaExceeded
    ));
    assert!(matches!(
        host_register_async_effect(host_ptr, err_async_cleanup, AbiOwnedPtr::null()),
        AbiOutcome::Err(ref e) if e.status == AbiStatusCode::QuotaExceeded
    ));

    bridge.spawned_task_count.store(MAX_HOST_HANDLES_PER_PLUGIN, Ordering::Release);
    assert!(matches!(
        host_spawn_task(host_ptr, AbiFuture::ready(AbiOutcome::Ok(()))),
        AbiOutcome::Err(ref e) if e.status == AbiStatusCode::QuotaExceeded
    ));

    bridge.derived_context_count.store(MAX_HOST_HANDLES_PER_PLUGIN, Ordering::Release);
    assert!(matches!(
        bridge.derive_child(fctx_a.clone(), false),
        Err(ref e) if e.status == AbiStatusCode::QuotaExceeded
    ));
    bridge.derived_context_count.store(0, Ordering::Release);

    {
        let mut obs = bridge.generation_state.portable_observers.lock();
        for id in 0..MAX_HOST_HANDLES_PER_PLUGIN as u64 {
            obs.insert(
                id,
                Arc::new(PortableObserverRecord {
                    active: AtomicBool::new(false),
                    state: Mutex::new(None),
                    callback: dummy_obs_cb,
                    _library: None,
                }),
            );
        }
    }
    assert!(matches!(
        host_observe_portable_services(host_ptr, AbiOwnedPtr::null(), dummy_obs_cb),
        AbiOutcome::Err(ref e) if e.status == AbiStatusCode::QuotaExceeded
    ));
    bridge.generation_state.portable_observers.lock().clear();

    assert!(matches!(
        host_unregister_portable_observer(host_ptr, 999_999),
        AbiOutcome::Err(ref e) if e.status == AbiStatusCode::NotFound
    ));
    assert!(matches!(
        host_unregister_event(host_ptr, 999_999),
        AbiOutcome::Err(ref e) if e.status == AbiStatusCode::NotFound
    ));

    let json_mask = CodecMask::from_codec(WireCodec::Json);
    for i in 0..MAX_HOST_HANDLES_PER_PLUGIN {
        let ev_name = format!("quota.ev.{i}");
        let reg = register_wire_event_on_foreign(
            &fctx_a,
            WireEventRegSpec {
                event_name: &ev_name,
                role: ROLE_OBSERVER,
                flags: 0,
                codec_mask: json_mask,
                state: AbiOwnedPtr::null(),
                callback: noop_event_cb,
                once_evict: None,
                library: None,
            },
        )
        .unwrap();
        let id = bridge.generation_state.next_reg_id.fetch_add(1, Ordering::Relaxed);
        bridge.generation_state.event_registrations.lock().insert(id, reg);
    }
    if let AbiOutcome::Err(e) = host_register_event_listener(
        host_ptr,
        AbiStr::from("quota.ev"),
        ROLE_OBSERVER,
        0,
        json_mask,
        AbiOwnedPtr::null(),
        noop_event_cb,
    ) {
        assert!(matches!(e.status, AbiStatusCode::QuotaExceeded | AbiStatusCode::PermissionDenied));
    }
    if let AbiOutcome::Err(e) = host_on_wire_prefix(
        host_ptr,
        AbiStr::from("quota."),
        0,
        json_mask,
        AbiOwnedPtr::null(),
        mode_prefix_cb,
    ) {
        assert!(matches!(e.status, AbiStatusCode::QuotaExceeded | AbiStatusCode::PermissionDenied));
    }
    for (_, reg) in bridge.generation_state.event_registrations.lock().drain() {
        reg.remove();
    }

    let pair = match host_stream_open(host_ptr, 2) {
        AbiOutcome::Ok(p) => p,
        other => panic!("expected host_stream_open Ok, got {other:?}"),
    };
    let big_frame = AbiBytes::from_vec(vec![0u8; CordisStreamLimits::default().max_frame_bytes + 1]);
    assert!(matches!(
        host_stream_send(host_ptr, pair.tx_handle, WireCodec::Json, big_frame).await,
        AbiOutcome::Err(ref e) if e.status == AbiStatusCode::QuotaExceeded
    ));
    let _ = host_stream_close(host_ptr, pair.tx_handle);
    let _ = host_stream_close(host_ptr, pair.rx_handle);

    // 2. RuntimeNativeBridge quota, prefix error/panic/oversize arms, and portable endpoint limits.
    struct BridgedProbe(Arc<Mutex<Option<CoreContext>>>);
    impl cordis_core::Plugin for BridgedProbe {
        type Config = ();
        type Input = ();
        type PrepareError = Infallible;
        type ApplyError = Infallible;
        fn prepare(&self, (): ()) -> Result<(), Infallible> {
            Ok(())
        }
        async fn apply(&self, ctx: CoreContext, (): &()) -> Result<(), Infallible> {
            *self.0.lock() = Some(ctx);
            Ok(())
        }
    }
    let core_slot = Arc::new(Mutex::new(None));
    let bp = BridgedProbe(Arc::clone(&core_slot));
    cordis_core::Plugin::prepare(&bp, ()).unwrap();
    let bh = root.spawn(cordis_core::PreparedPlugin::from_input(bp, ())).await.unwrap();
    let child_ctx = core_slot.lock().take().expect("child_ctx");
    let f_child = ForeignContext::try_new(child_ctx.clone()).unwrap();
    f_child
        .bind_portable_execution_domain(cordis_core::__internal::PortableExecutionDomain::reentrant())
        .unwrap();

    let rnb = RuntimeNativeBridge::new(Arc::new(NativeAbiTable::new()));
    let gen_tok = rnb.ensure_generation_bucket(&f_child).unwrap();
    {
        let mut gens = rnb.generations.lock();
        let bucket = gens.get_mut(&gen_tok).unwrap();
        for id in 0..MAX_HOST_HANDLES_PER_PLUGIN as u64 {
            bucket.portable_observers.insert(
                id,
                Arc::new(PortableObserverRecord {
                    active: AtomicBool::new(false),
                    state: Mutex::new(None),
                    callback: dummy_obs_cb,
                    _library: None,
                }),
            );
        }
    }
    assert_eq!(
        rnb.observe_portable_services(&child_ctx, AbiOwnedPtr::null(), dummy_obs_cb)
            .unwrap_err()
            .status,
        AbiStatusCode::QuotaExceeded
    );
    rnb.generations.lock().get_mut(&gen_tok).unwrap().portable_observers.clear();
    assert_eq!(
        rnb.unregister_portable_observer(&child_ctx, 888_888).unwrap_err().status,
        AbiStatusCode::NotFound
    );

    let mut reg_ids = Vec::with_capacity(MAX_HOST_HANDLES_PER_PLUGIN);
    for i in 0..MAX_HOST_HANDLES_PER_PLUGIN {
        let ev_name = format!("rnb.quota.{i}");
        let id = rnb
            .register_event(
                &child_ctx,
                RegisterEventRequest {
                    event_name: &ev_name,
                    role: ROLE_OBSERVER,
                    flags: 0,
                    codec_mask: json_mask,
                    state: AbiOwnedPtr::null(),
                    callback: noop_event_cb,
                },
            )
            .unwrap();
        reg_ids.push(id);
    }
    assert_eq!(
        rnb.register_event(
            &child_ctx,
            RegisterEventRequest {
                event_name: "rnb.quota",
                role: ROLE_OBSERVER,
                flags: 0,
                codec_mask: json_mask,
                state: AbiOwnedPtr::null(),
                callback: noop_event_cb,
            },
        )
        .unwrap_err()
        .status,
        AbiStatusCode::QuotaExceeded
    );
    assert_eq!(
        rnb.on_wire_prefix(
            &child_ctx,
            RegisterWirePrefixRequest {
                prefix: "rnb.",
                flags: 0,
                codec_mask: json_mask,
                state: AbiOwnedPtr::null(),
                callback: mode_prefix_cb,
            },
        )
        .unwrap_err()
        .status,
        AbiStatusCode::QuotaExceeded
    );
    for id in reg_ids {
        rnb.unregister_event(&child_ctx, id).unwrap();
    }

    let pfx_id = rnb
        .on_wire_prefix(
            &child_ctx,
            RegisterWirePrefixRequest {
                prefix: "rnb.pfx.",
                flags: 0,
                codec_mask: json_mask,
                state: AbiOwnedPtr::null(),
                callback: mode_prefix_cb,
            },
        )
        .unwrap();
    for suffix in ["rnb.pfx.err", "rnb.pfx.panicked", "rnb.pfx.oversize"] {
        let res = f_child
            .waterfall_wire(
                suffix.to_owned(),
                Routing::Unscoped,
                OpaqueWirePayload {
                    codec: cordis_core::event::WireCodecId::from(WireCodec::Json),
                    bytes: cordis_core::event::WireBytes::Owned(Arc::new(b"{}".to_vec())),
                    origin_tag: None,
                },
                |p| async move { Ok::<_, Infallible>(p) },
            )
            .await;
        assert!(res.is_err(), "expected prefix failure for {suffix}");
    }
    rnb.unregister_event(&child_ctx, pfx_id).unwrap();

    assert!(matches!(
        rnb.call_portable(
            &child_ctx,
            CallPortableRequest {
                name: "rnb.svc",
                contract_fingerprint: None,
                codec: WireCodec::Json,
                method: "ping",
                payload: AbiBytes::from_vec(vec![0u8; MAX_PORTABLE_PAYLOAD_BYTES + 1]),
            },
        )
        .await,
        AbiOutcome::Err(ref e) if e.status == AbiStatusCode::QuotaExceeded
    ));

    let p_handle = rnb
        .provide_service(
            &child_ctx,
            cordis_plugin_abi::core_bridge::ProvideServiceRequest {
                name: "rnb.mode.svc".to_owned(),
                static_native: None,
                native_abi: None,
                portable: Some(cordis_plugin_abi::core_bridge::PortableLaneSpec {
                    contract_fingerprint: None,
                    codec_mask: json_mask,
                    state: AbiOwnedPtr::new(1u8),
                    dispatch: mode_portable_cb,
                }),
            },
        )
        .unwrap();
    for (m, expected) in [
        ("err", AbiStatusCode::InvalidArg),
        ("panicked", AbiStatusCode::Internal),
        ("oversize", AbiStatusCode::QuotaExceeded),
    ] {
        let out = rnb
            .call_portable(
                &child_ctx,
                CallPortableRequest {
                    name: "rnb.mode.svc",
                    contract_fingerprint: None,
                    codec: WireCodec::Json,
                    method: m,
                    payload: AbiBytes::from_slice(b"{}"),
                },
            )
            .await;
        assert!(matches!(out, AbiOutcome::Err(ref e) if e.status == expected), "method {m}: {out:?}");
    }

    // 3. PortableCodecCache::call_with_fixed_codec_invalidation stale-occurrence auto-rebind.
    let cache = PortableCodecCache::new();
    let svc_name = ServiceName::from("rebind.fixed.svc");
    let contract = default_portable_contract("rebind.fixed.svc").unwrap();
    let pub1 = crate::dual_lane::provide_codec_service(
        &fctx_a,
        svc_name.clone(),
        contract.clone(),
        CodecSet::single(CodecId::Json),
        None,
        |_req| Box::pin(async move { Ok(CodecResponse { codec: CodecId::Json, payload: b"\"v1\"".to_vec() }) }),
    )
    .unwrap();
    let target = CodecCacheTarget {
        realm_key: 0,
        context: &f_child,
        name: &svc_name,
        contract: &contract,
        fingerprint: None,
    };
    let r1 = cache
        .call_with_fixed_codec_invalidation(target, CodecId::Json, "get", b"{}".to_vec())
        .await
        .unwrap();
    assert_eq!(r1, b"\"v1\"");
    pub1.remove().unwrap();
    let pub2 = crate::dual_lane::provide_codec_service(
        &fctx_a,
        svc_name.clone(),
        contract.clone(),
        CodecSet::single(CodecId::Json),
        None,
        |_req| Box::pin(async move { Ok(CodecResponse { codec: CodecId::Json, payload: b"\"v2\"".to_vec() }) }),
    )
    .unwrap();
    let target2 = CodecCacheTarget {
        realm_key: 0,
        context: &f_child,
        name: &svc_name,
        contract: &contract,
        fingerprint: None,
    };
    let r2 = cache
        .call_with_fixed_codec_invalidation(target2, CodecId::Json, "get", b"{}".to_vec())
        .await
        .unwrap();
    assert_eq!(r2, b"\"v2\"");
    pub2.remove().unwrap();

    // 4. CAbiExecutor end-to-end C shared library service dispatch bounds & status propagation.
    let tmp = tempfile::tempdir().unwrap();
    let c_src = tmp.path().join("c_abi_modes.c");
    let c_so = tmp.path().join("libc_abi_modes.so");
    let op_provide = cordis_plugin_abi::c_abi_v1::OP_PROVIDE_SERVICE;
    let c_code = r##"
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

typedef uint32_t (*host_call_fn)(void*, uint32_t, const uint8_t*, size_t, uint8_t**, size_t*);
typedef struct { host_call_fn host_call; void* user_data; } host_ctx_t;

uint8_t* cordis_alloc(size_t size) { return (uint8_t*)malloc(size ? size : 1); }
void cordis_free(uint8_t* ptr, size_t size) { (void)size; free(ptr); }

uint32_t cordis_service_dispatch(
    const uint8_t* svc_ptr, size_t svc_len, uint8_t codec,
    const uint8_t* req_ptr, size_t req_len, uint8_t** resp_ptr, size_t* resp_len
) {
    (void)svc_ptr; (void)svc_len; (void)codec;
    uint8_t mode = (req_len > 0 && req_ptr) ? req_ptr[0] : 0;
    if (mode == 'E') return 3;
    if (mode == 'N') { *resp_ptr = NULL; *resp_len = 4; return 0; }
    if (mode == 'O') { *resp_ptr = (uint8_t*)malloc(1); *resp_len = 70000000ULL; return 0; }
    if (mode == 'Z') { *resp_ptr = (uint8_t*)malloc(1); *resp_len = 0; return 0; }
    uint8_t* out = (uint8_t*)malloc(2);
    out[0] = '{'; out[1] = '}';
    *resp_ptr = out;
    *resp_len = 2;
    return 0;
}

uint32_t cordis_plugin_entry(void* raw_ctx, const uint8_t* cfg, size_t cfg_len) {
    (void)cfg; (void)cfg_len;
    host_ctx_t* ctx = (host_ctx_t*)raw_ctx;
    const char* reg = "{\"service\":\"c.abi.plugin.modes\",\"codecs\":[\"json\"]}";
    uint8_t* out = NULL; size_t out_len = 0;
    uint32_t rc = ctx->host_call(ctx->user_data, __OP_PROVIDE__, (const uint8_t*)reg, strlen(reg), &out, &out_len);
    if (out) free(out);
    return rc;
}
"##.replace("__OP_PROVIDE__", &op_provide.to_string());
    std::fs::write(&c_src, c_code).unwrap();
    let cc_ok = std::process::Command::new("cc")
        .args(["-shared", "-fPIC", "-O2", "-o"])
        .arg(&c_so)
        .arg(&c_src)
        .status()
        .is_ok_and(|s| s.success());
    if cc_ok {
        let c_exec = crate::c_abi_executor::CAbiExecutor::new();
        let c_def: crate::c_abi_executor::CAbiDefinition =
            crate::c_abi_executor::CAbiDefinition::from_path("c.abi.plugin", &c_so)
                .with_authority(standard_test_authority("c.abi.plugin"))
                .into();
        let _c_chg = c_exec.prepare_change(c_def.clone()).unwrap();
        let c_prep = c_exec.prepare_plugin(c_def).unwrap();
        let c_handle = root.spawn(c_prep).await.unwrap();
        let c_contract = default_portable_contract("c.abi.plugin.modes").unwrap();
        let c_svc_name = ServiceName::from("c.abi.plugin.modes");
        for (payload, expect_ok) in [
            (&b"E"[..], false),
            (&b"N"[..], false),
            (&b"O"[..], false),
            (&b"Z"[..], true),
            (&b"K"[..], true),
        ] {
            let c_target = CodecCacheTarget {
                realm_key: 0,
                context: &f_child,
                name: &c_svc_name,
                contract: &c_contract,
                fingerprint: None,
            };
            let res = cache
                .call_with_fixed_codec_invalidation(
                    c_target,
                    CodecId::Json,
                    "run",
                    payload.to_vec(),
                )
                .await;
            assert_eq!(res.is_ok(), expect_ok, "mode {:?} -> {res:?}", payload[0] as char);
        }
        c_handle.dispose().await.unwrap();
    }

    p_handle.remove().unwrap();
    bh.dispose().await.unwrap();
    drop(bridge);
    handle_a.dispose().await.unwrap();
    assert_eq!(
        ASYNC_CLEANUP_RAN.swap(0, Ordering::AcqRel),
        2,
        "both async cleanup Err and Panicked outcomes must settle without unwinding"
    );
}
}

cordis_test! {
async fn stabby_load_canary_once_eviction_dual_lane_and_native_stream_contracts_hold() {
    use cordis_core::service::{PortableServiceError, PortableValueNode, ValuePacket};
    use cordis_plugin_abi::c_abi_v1::{LISTENER_FLAG_ONCE, ROLE_MAPPER, ROLE_OBSERVER};
    use cordis_plugin_abi::core_bridge::{
        NativeBridgeOps, RegisterEventRequest, WireStreamRxOps,
    };

    static TRAMP_MODE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
    extern "C" fn tramp_apply(_host: AbiHostContext, _cfg: AbiBytes) -> AbiFuture<()> {
        AbiFuture::ok(())
    }
    extern "C" fn tramp_desc() -> AbiOutcome<AbiPluginDescriptor> {
        if TRAMP_MODE.load(Ordering::Acquire) == 4 {
            AbiOutcome::Err(AbiError::internal("desc-err"))
        } else {
            AbiOutcome::Panicked(AbiStr::from("desc-panicked"))
        }
    }
    extern "C" fn tramp_entry(_host_ver: u32) -> AbiOutcome<StabbyPluginEntry> {
        match TRAMP_MODE.load(Ordering::Acquire) {
            1 => AbiOutcome::Err(AbiError::internal("entry-err")),
            2 => AbiOutcome::Panicked(AbiStr::from("entry-panicked")),
            3 => AbiOutcome::Ok(StabbyPluginEntry {
                abi_version: ABI_VERSION + 99,
                descriptor: tramp_desc,
                apply: tramp_apply,
            }),
            _ => AbiOutcome::Ok(StabbyPluginEntry {
                abi_version: ABI_VERSION,
                descriptor: tramp_desc,
                apply: tramp_apply,
            }),
        }
    }

    extern "C" fn noop_ev_cb(
        _state: *mut c_void,
        _codec: WireCodec,
        _payload: AbiBytes,
        _next: AbiAroundNext,
    ) -> AbiFuture<StabbyOption<AbiEnvelope>> {
        AbiFuture::ok(StabbyOption::None())
    }
    extern "C" fn mode_ev_cb(
        _state: *mut c_void,
        codec: WireCodec,
        payload: AbiBytes,
        _next: AbiAroundNext,
    ) -> AbiFuture<StabbyOption<AbiEnvelope>> {
        match payload.as_slice() {
            b"err" => AbiFuture::err(AbiError::internal("ev-err")),
            b"panic" => AbiFuture::ready(AbiOutcome::Panicked(AbiStr::from("ev-panic"))),
            b"big" => AbiFuture::ok(StabbyOption::Some(AbiEnvelope::new(
                codec,
                AbiBytes::from_vec(vec![0u8; MAX_EVENT_PAYLOAD_BYTES + 1]),
            ))),
            _ => AbiFuture::ok(StabbyOption::None()),
        }
    }
    extern "C" fn echo_or_mode_pfx_cb(
        _state: *mut c_void,
        event_name: AbiStr,
        codec: WireCodec,
        _payload: AbiBytes,
        _origin: StabbyOption<u64>,
    ) -> AbiFuture<StabbyOption<AbiEnvelope>> {
        let ev = event_name.as_str();
        if ev.ends_with(".err") {
            AbiFuture::err(AbiError::internal("pfx-err"))
        } else if ev.ends_with(".panicked") {
            AbiFuture::ready(AbiOutcome::Panicked(AbiStr::from("pfx-panic")))
        } else if ev.ends_with(".oversize") {
            AbiFuture::ok(StabbyOption::Some(AbiEnvelope::new(
                codec,
                AbiBytes::from_vec(vec![0u8; MAX_EVENT_PAYLOAD_BYTES + 1]),
            )))
        } else {
            AbiFuture::ok(StabbyOption::Some(AbiEnvelope::new(
                codec,
                AbiBytes::from_slice(b"{}"),
            )))
        }
    }

    struct MockWireRx(Arc<AtomicUsize>);
    impl WireStreamRxOps for MockWireRx {
        fn recv_wire(&self, _preferred: WireCodec) -> AbiFuture<StabbyOption<AbiEnvelope>> {
            AbiFuture::ok(StabbyOption::None())
        }
        fn grant(&self, _credit: u32) -> Result<(), AbiError> {
            Ok(())
        }
        fn close(&self) -> Result<(), AbiError> {
            self.0.fetch_add(1, Ordering::AcqRel);
            Ok(())
        }
    }

    struct CoreProbe(Arc<Mutex<Option<CoreContext>>>);
    impl cordis_core::Plugin for CoreProbe {
        type Config = ();
        type Input = ();
        type PrepareError = Infallible;
        type ApplyError = Infallible;
        fn prepare(&self, (): ()) -> Result<(), Infallible> {
            Ok(())
        }
        async fn apply(&self, ctx: CoreContext, (): &()) -> Result<(), Infallible> {
            *self.0.lock() = Some(ctx);
            Ok(())
        }
    }

    // 1. StabbyExecutor::load canary report, missing symbol, and entry/descriptor outcome guards.
    let tmp = tempfile::tempdir().unwrap();
    let expected_rep_addr = (<PluginEntryFn as IStable>::REPORT as *const _) as usize;
    let wrong_rep_addr = (<u32 as IStable>::REPORT as *const _) as usize;
    let tramp_fn_addr = (tramp_entry as *const ()) as usize;

    let bad_rep_src = tmp.path().join("bad_rep.c");
    let bad_rep_so = tmp.path().join("libbad_rep.so");
    std::fs::write(
        &bad_rep_src,
        format!(
            "#include <stdint.h>\nconst void* cordis_stabby_plugin_entry_type_report(void) {{ return (const void*){wrong_rep_addr}ULL; }}\n"
        ),
    )
    .unwrap();
    let no_entry_src = tmp.path().join("no_entry.c");
    let no_entry_so = tmp.path().join("libno_entry.so");
    std::fs::write(
        &no_entry_src,
        format!(
            "#include <stdint.h>\nconst void* cordis_stabby_plugin_entry_type_report(void) {{ return (const void*){expected_rep_addr}ULL; }}\n"
        ),
    )
    .unwrap();

    let cc_build = |src: &std::path::Path, out: &std::path::Path| {
        std::process::Command::new("cc")
            .args(["-shared", "-fPIC", "-O2", "-o"])
            .arg(out)
            .arg(src)
            .status()
            .is_ok_and(|s| s.success())
    };
    if cc_build(&bad_rep_src, &bad_rep_so) && cc_build(&no_entry_src, &no_entry_so) {
        assert!(matches!(
            StabbyExecutor::load(&bad_rep_so, StabbyLoadOptions::default()),
            Err(StabbyLoadError::AbiCanaryMismatch { .. })
        ));
        assert!(matches!(
            StabbyExecutor::load(&no_entry_so, StabbyLoadOptions::default()),
            Err(StabbyLoadError::AbiCanaryMismatch { .. })
        ));

        #[cfg(target_arch = "x86_64")]
        {
            let tramp_src = tmp.path().join("tramp.c");
            let tramp_so = tmp.path().join("libtramp.so");
            std::fs::write(
                &tramp_src,
                format!(
                    "#include <stdint.h>\nconst void* cordis_stabby_plugin_entry_type_report(void) {{ return (const void*){expected_rep_addr}ULL; }}\n__asm__(\".globl cordis_stabby_plugin_entry\\n.type cordis_stabby_plugin_entry, @function\\ncordis_stabby_plugin_entry:\\n\\tmovabs ${tramp_fn_addr}, %rax\\n\\tjmp *%rax\\n\");\n"
                ),
            )
            .unwrap();
            if cc_build(&tramp_src, &tramp_so) {
                TRAMP_MODE.store(1, Ordering::Release);
                assert!(matches!(
                    StabbyExecutor::load(&tramp_so, StabbyLoadOptions::default()),
                    Err(StabbyLoadError::PluginFailed { .. })
                ));
                TRAMP_MODE.store(2, Ordering::Release);
                assert!(matches!(
                    StabbyExecutor::load(&tramp_so, StabbyLoadOptions::default()),
                    Err(StabbyLoadError::PluginPanicked { .. })
                ));
                TRAMP_MODE.store(3, Ordering::Release);
                assert!(matches!(
                    StabbyExecutor::load(&tramp_so, StabbyLoadOptions::default()),
                    Err(StabbyLoadError::AbiVersionMismatch { .. })
                ));
                TRAMP_MODE.store(4, Ordering::Release);
                assert!(matches!(
                    StabbyExecutor::load(&tramp_so, StabbyLoadOptions::default()),
                    Err(StabbyLoadError::PluginFailed { .. })
                ));
                TRAMP_MODE.store(5, Ordering::Release);
                assert!(matches!(
                    StabbyExecutor::load(&tramp_so, StabbyLoadOptions::default()),
                    Err(StabbyLoadError::PluginPanicked { .. })
                ));
            }
        }
    }

    // 2. LISTENER_FLAG_ONCE eviction, invoke_bridged_event_cb limits, and host_on_wire_prefix guards.
    let root = CoreContext::with_config(
        cordis_core::RootConfig::new().with_runtime(tokio::runtime::Handle::current()),
    );
    let slot_h = Arc::new(Mutex::new(None));
    let plug_h = ForeignPlugin::new("quota.host", Arc::new(CaptureExecutor(Arc::clone(&slot_h))));
    let def_h = cordis_core::Plugin::prepare(&plug_h, ()).unwrap();
    let handle_h = root.spawn(cordis_core::PreparedPlugin::from_input(plug_h, def_h)).await.unwrap();
    let fctx_h = slot_h.lock().take().expect("fctx_h");
    fctx_h
        .bind_portable_execution_domain(cordis_core::__internal::PortableExecutionDomain::reentrant())
        .unwrap();

    let mut bridge = make_dummy_bridge(fctx_h.clone(), "quota.host");
    Arc::get_mut(&mut bridge).unwrap().authority = standard_test_authority("quota.host");
    let host_ptr = Arc::as_ptr(&bridge) as *mut c_void;
    let json_mask = CodecMask::from_codec(WireCodec::Json);

    let host_once_id = match host_register_event_listener(
        host_ptr,
        AbiStr::from("quota.host.once"),
        ROLE_OBSERVER,
        LISTENER_FLAG_ONCE,
        json_mask,
        AbiOwnedPtr::null(),
        noop_ev_cb,
    ) {
        AbiOutcome::Ok(id) => id,
        other => panic!("expected Ok once listener, got {other:?}"),
    };
    fctx_h
        .emit_wire(
            "quota.host.once",
            Routing::Unscoped,
            OpaqueWirePayload {
                codec: cordis_core::event::WireCodecId::from(WireCodec::Json),
                bytes: cordis_core::event::WireBytes::Owned(Arc::new(b"{}".to_vec())),
                origin_tag: None,
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        host_unregister_event(host_ptr, host_once_id),
        AbiOutcome::Err(ref e) if e.status == AbiStatusCode::NotFound
    ));

    let overlong_pfx = "x".repeat(260);
    assert!(matches!(
        host_on_wire_prefix(host_ptr, AbiStr::from(overlong_pfx.as_str()), 0, json_mask, AbiOwnedPtr::null(), echo_or_mode_pfx_cb),
        AbiOutcome::Err(ref e) if e.status == AbiStatusCode::InvalidArg
    ));
    let restricted_bridge = make_dummy_bridge(fctx_h.clone(), "quota.host");
    let restricted_ptr = Arc::as_ptr(&restricted_bridge) as *mut c_void;
    assert!(matches!(
        host_on_wire_prefix(restricted_ptr, AbiStr::from("other.ns."), 0, json_mask, AbiOwnedPtr::null(), echo_or_mode_pfx_cb),
        AbiOutcome::Err(ref e) if e.status == AbiStatusCode::PermissionDenied
    ));
    if let AbiOutcome::Ok(empty_pfx_id) = host_on_wire_prefix(
        restricted_ptr,
        AbiStr::from(""),
        0,
        json_mask,
        AbiOwnedPtr::null(),
        echo_or_mode_pfx_cb,
    ) {
        assert!(
            fctx_h
                .waterfall_wire(
                    "other.ns.ev".to_owned(),
                    Routing::Unscoped,
                    OpaqueWirePayload {
                        codec: cordis_core::event::WireCodecId::from(WireCodec::Json),
                        bytes: cordis_core::event::WireBytes::Owned(Arc::new(b"{}".to_vec())),
                        origin_tag: None,
                    },
                    |p| async move { Ok::<_, Infallible>(p) },
                )
                .await
                .is_err()
        );
        let _ = host_unregister_event(restricted_ptr, empty_pfx_id);
    }
    drop(restricted_bridge);
    assert!(matches!(
        host_on_wire_prefix(host_ptr, AbiStr::from("quota.host."), 0, CodecMask::EMPTY, AbiOwnedPtr::null(), echo_or_mode_pfx_cb),
        AbiOutcome::Err(ref e) if e.status == AbiStatusCode::InvalidArg
    ));
    assert!(matches!(
        host_on_wire_prefix(host_ptr, AbiStr::from("quota.host."), 0x80, json_mask, AbiOwnedPtr::null(), echo_or_mode_pfx_cb),
        AbiOutcome::Err(ref e) if e.status == AbiStatusCode::InvalidArg
    ));

    let pfx_once_id = match host_on_wire_prefix(
        host_ptr,
        AbiStr::from("quota.host.pfxonce."),
        LISTENER_FLAG_ONCE,
        json_mask,
        AbiOwnedPtr::null(),
        echo_or_mode_pfx_cb,
    ) {
        AbiOutcome::Ok(id) => id,
        other => panic!("expected Ok pfx once, got {other:?}"),
    };
    let ok_wf = fctx_h
        .waterfall_wire(
            "quota.host.pfxonce.ok".to_owned(),
            Routing::Unscoped,
            OpaqueWirePayload {
                codec: cordis_core::event::WireCodecId::from(WireCodec::Json),
                bytes: cordis_core::event::WireBytes::Owned(Arc::new(b"\"in\"".to_vec())),
                origin_tag: Some(7),
            },
            |p| async move { Ok::<_, Infallible>(p) },
        )
        .await
        .unwrap();
    assert_eq!(ok_wf.bytes.as_slice(), b"{}");
    assert!(matches!(
        host_unregister_event(host_ptr, pfx_once_id),
        AbiOutcome::Err(ref e) if e.status == AbiStatusCode::NotFound
    ));

    let pfx_mode_id = match host_on_wire_prefix(
        host_ptr,
        AbiStr::from("quota.host.pfxmode."),
        0,
        json_mask,
        AbiOwnedPtr::null(),
        echo_or_mode_pfx_cb,
    ) {
        AbiOutcome::Ok(id) => id,
        other => panic!("expected Ok pfx mode, got {other:?}"),
    };
    for (ev, raw) in [
        ("quota.host.pfxmode.ok", vec![0u8; MAX_EVENT_PAYLOAD_BYTES + 1]),
        ("quota.host.pfxmode.err", b"{}".to_vec()),
        ("quota.host.pfxmode.panicked", b"{}".to_vec()),
        ("quota.host.pfxmode.oversize", b"{}".to_vec()),
    ] {
        assert!(
            fctx_h
                .waterfall_wire(
                    ev.to_owned(),
                    Routing::Unscoped,
                    OpaqueWirePayload {
                        codec: cordis_core::event::WireCodecId::from(WireCodec::Json),
                        bytes: cordis_core::event::WireBytes::Owned(Arc::new(raw)),
                        origin_tag: None,
                    },
                    |p| async move { Ok::<_, Infallible>(p) },
                )
                .await
                .is_err()
        );
    }
    assert!(matches!(host_unregister_event(host_ptr, pfx_mode_id), AbiOutcome::Ok(())));

    // 3. RuntimeNativeBridge LISTENER_FLAG_ONCE & invoke_bridged_event_cb limits, plus native stream anchor cleanup.
    let probe_slot = Arc::new(Mutex::new(None));
    let cp = CoreProbe(Arc::clone(&probe_slot));
    cordis_core::Plugin::prepare(&cp, ()).unwrap();
    let ch = root.spawn(cordis_core::PreparedPlugin::from_input(cp, ())).await.unwrap();
    let child_ctx = probe_slot.lock().take().expect("child_ctx");
    let f_child = ForeignContext::try_new(child_ctx.clone()).unwrap();

    // Unbound execution domain rejection before binding.
    let base_contract = default_portable_contract("dup.codec.svc").unwrap();
    assert!(matches!(
        crate::dual_lane::provide_codec_service(
            &f_child,
            ServiceName::from("dup.codec.svc"),
            base_contract.clone(),
            CodecSet::single(CodecId::Json),
            None,
            |_r| Box::pin(async { Ok(CodecResponse { codec: CodecId::Json, payload: Vec::new() }) }),
        ),
        Err(PortableServiceError::ExecutionDomainUnbound)
    ));

    let rx_closed = Arc::new(AtomicUsize::new(0));
    let stream_reg = HostStreamRegistry::for_context(&f_child).unwrap();
    let native_rx_h = stream_reg
        .register_native_rx(
            &child_ctx,
            Arc::new(MockWireRx(Arc::clone(&rx_closed))),
            WireCodec::Json,
            CordisStreamLimits::default(),
        )
        .unwrap();
    assert!(native_rx_h > 0);

    let rnb = RuntimeNativeBridge::new(Arc::new(NativeAbiTable::new()));
    let rnb_once = rnb
        .register_event(
            &child_ctx,
            RegisterEventRequest {
                event_name: "rnb.once.ev",
                role: ROLE_OBSERVER,
                flags: LISTENER_FLAG_ONCE,
                codec_mask: json_mask,
                state: AbiOwnedPtr::null(),
                callback: noop_ev_cb,
            },
        )
        .unwrap();
    f_child
        .emit_wire(
            "rnb.once.ev",
            Routing::Unscoped,
            OpaqueWirePayload {
                codec: cordis_core::event::WireCodecId::from(WireCodec::Json),
                bytes: cordis_core::event::WireBytes::Owned(Arc::new(b"{}".to_vec())),
                origin_tag: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        rnb.unregister_event(&child_ctx, rnb_once).unwrap_err().status,
        AbiStatusCode::NotFound
    );

    let rnb_mode = rnb
        .register_event(
            &child_ctx,
            RegisterEventRequest {
                event_name: "rnb.mode.ev",
                role: ROLE_MAPPER,
                flags: 0,
                codec_mask: json_mask,
                state: AbiOwnedPtr::null(),
                callback: mode_ev_cb,
            },
        )
        .unwrap();
    for raw in [
        vec![0u8; MAX_EVENT_PAYLOAD_BYTES + 1],
        b"err".to_vec(),
        b"panic".to_vec(),
        b"big".to_vec(),
    ] {
        assert!(
            f_child
                .waterfall_wire(
                    "rnb.mode.ev".to_owned(),
                    Routing::Unscoped,
                    OpaqueWirePayload {
                        codec: cordis_core::event::WireCodecId::from(WireCodec::Json),
                        bytes: cordis_core::event::WireBytes::Owned(Arc::new(raw)),
                        origin_tag: None,
                    },
                    |p| async move { Ok::<_, Infallible>(p) },
                )
                .await
                .is_err()
        );
    }
    rnb.unregister_event(&child_ctx, rnb_mode).unwrap();

    extern "C" fn noop_port_obs(
        _state: *mut c_void,
        _name: AbiStr,
        _entry: StabbyOption<AbiPortableServiceEntry>,
    ) -> AbiFuture<()> {
        AbiFuture::ok(())
    }
    let _active_obs = rnb
        .observe_portable_services(&child_ctx, AbiOwnedPtr::null(), noop_port_obs)
        .unwrap();
    assert!(
        rnb.register_event(
            &child_ctx,
            RegisterEventRequest {
                event_name: "rnb.bad.role",
                role: 99,
                flags: 0,
                codec_mask: json_mask,
                state: AbiOwnedPtr::null(),
                callback: noop_ev_cb,
            },
        )
        .is_err()
    );

    ch.dispose().await.unwrap();
    assert_eq!(rx_closed.load(Ordering::Acquire), 1);

    // Closed-generation RuntimeNativeBridge methods fail closed cleanly.
    assert!(matches!(
        rnb.call_portable(
            &child_ctx,
            CallPortableRequest {
                name: "rnb.svc",
                contract_fingerprint: None,
                codec: WireCodec::Json,
                method: "ping",
                payload: AbiBytes::from_slice(b"{}"),
            },
        )
        .await,
        AbiOutcome::Err(_)
    ));
    assert!(rnb.list_portable_services(&child_ctx).is_err());
    assert!(
        rnb.observe_portable_services(&child_ctx, AbiOwnedPtr::null(), noop_port_obs)
            .is_err()
    );
    assert!(rnb.unregister_portable_observer(&child_ctx, 1).is_err());
    assert!(
        rnb.register_event(
            &child_ctx,
            RegisterEventRequest {
                event_name: "rnb.closed.ev",
                role: ROLE_OBSERVER,
                flags: 0,
                codec_mask: json_mask,
                state: AbiOwnedPtr::null(),
                callback: noop_ev_cb,
            },
        )
        .is_err()
    );
    assert_eq!(
        rnb.event_codec_mask(&child_ctx, "rnb.closed.ev", &Routing::Unscoped),
        CodecMask::EMPTY
    );
    assert!(matches!(
        rnb.stream_recv(&child_ctx, 1).await,
        AbiOutcome::Err(_)
    ));

    // Additional Stabby host vtable boundary paths (provide_service, realms, emit_event, log, stream_send).
    assert!(matches!(
        host_provide_service(
            host_ptr,
            AbiProvideServiceRequest {
                name: AbiStr::from("quota.host.nolane"),
                native_lane: StabbyOption::None(),
                portable_lane: StabbyOption::None(),
            },
        ),
        AbiOutcome::Err(ref e) if e.status == AbiStatusCode::InvalidArg
    ));
    assert!(matches!(
        host_provide_service(
            host_ptr,
            AbiProvideServiceRequest {
                name: AbiStr::from("quota.host.nullstate"),
                native_lane: StabbyOption::Some(AbiNativeServiceLane {
                    type_report: AbiTypeReport {
                        type_name: AbiStr::from("Dummy"),
                        fingerprint: ContractFingerprint::new(1).unwrap(),
                        size: 4,
                        align: 4,
                    },
                    state: AbiOwnedPtr::null(),
                }),
                portable_lane: StabbyOption::None(),
            },
        ),
        AbiOutcome::Err(ref e) if e.status == AbiStatusCode::InvalidArg
    ));
    let mut bad_realm_vec = StabbyVec::new();
    bad_realm_vec.push(AbiRealmMapping {
        service_name: AbiStr::from("quota.host.svc"),
        realm_handle: 999_999,
    });
    assert!(matches!(
        host_with_service_realms(host_ptr, bad_realm_vec),
        AbiOutcome::Err(ref e) if e.status == AbiStatusCode::InvalidArg
    ));
    let mut too_many_realms = StabbyVec::new();
    for _ in 0..=MAX_HOST_HANDLES_PER_PLUGIN {
        too_many_realms.push(AbiRealmMapping {
            service_name: AbiStr::from("quota.host.svc"),
            realm_handle: 1,
        });
    }
    assert!(matches!(
        host_with_service_realms(host_ptr, too_many_realms),
        AbiOutcome::Err(ref e) if e.status == AbiStatusCode::QuotaExceeded
    ));
    assert!(matches!(
        host_emit_event(
            host_ptr,
            AbiStr::from("quota.host.ev"),
            StabbyOption::Some(999_999),
            WireCodec::Json,
            AbiBytes::from_slice(b"{}"),
            StabbyOption::None(),
        )
        .await,
        AbiOutcome::Err(ref e) if e.status == AbiStatusCode::InvalidArg
    ));
    assert!(matches!(
        host_emit_event(
            host_ptr,
            AbiStr::from("quota.host.ev"),
            StabbyOption::None(),
            WireCodec::Json,
            AbiBytes::from_vec(vec![b' '; MAX_EVENT_PAYLOAD_BYTES + 1]),
            StabbyOption::None(),
        )
        .await,
        AbiOutcome::Err(ref e) if e.status == AbiStatusCode::QuotaExceeded
    ));
    for lvl in [
        LogLevel::Error,
        LogLevel::Warn,
        LogLevel::Info,
        LogLevel::Debug,
        LogLevel::Trace,
    ] {
        host_log(host_ptr, lvl, AbiStr::from(""), AbiStr::from("msg"));
        host_log(host_ptr, lvl, AbiStr::from("sub"), AbiStr::from("msg"));
    }
    let AbiOutcome::Ok(sp) = host_stream_open(host_ptr, 2) else {
        panic!("expected host_stream_open Ok");
    };
    assert!(matches!(
        host_stream_send(
            host_ptr,
            sp.tx_handle,
            WireCodec::Json,
            AbiBytes::from_vec(vec![0u8; 17 * 1024 * 1024]),
        )
        .await,
        AbiOutcome::Err(ref e) if e.status == AbiStatusCode::QuotaExceeded
    ));
    let _ = host_stream_close(host_ptr, sp.tx_handle);
    let _ = host_stream_close(host_ptr, sp.rx_handle);
    assert!(matches!(
        crate::dual_lane::provide_codec_service(
            &f_child,
            ServiceName::from("dup.codec.svc"),
            base_contract.clone(),
            CodecSet::single(CodecId::Json),
            None,
            |_r| Box::pin(async { Ok(CodecResponse { codec: CodecId::Json, payload: Vec::new() }) }),
        ),
        Err(PortableServiceError::StaleGeneration)
    ));

    // 4. dual_lane request envelope validation & duplicate / contract-mismatch service publication.
    let ep = crate::dual_lane::make_codec_portable_endpoint(
        CodecSet::single(CodecId::Json),
        None,
        |req| Box::pin(async move { Ok(CodecResponse { codec: req.codec, payload: req.payload }) }),
    );
    let fields4 = vec![
        ("codec".into(), 1),
        ("method".into(), 2),
        ("payload".into(), 3),
        ("fingerprint".into(), 4),
    ];
    let fields3 = vec![
        ("codec".into(), 1),
        ("method".into(), 2),
        ("payload".into(), 3),
    ];
    for bad_pkt in [
        ValuePacket {
            root: 0,
            nodes: vec![
                PortableValueNode::Fields(fields4.clone()),
                PortableValueNode::Text("json".into()),
                PortableValueNode::Text("m".into()),
                PortableValueNode::Bytes(Vec::new().into()),
                PortableValueNode::Unsigned(0),
            ],
        },
        ValuePacket {
            root: 0,
            nodes: vec![
                PortableValueNode::Fields(fields4),
                PortableValueNode::Text("bogus".into()),
                PortableValueNode::Text("m".into()),
                PortableValueNode::Bytes(Vec::new().into()),
                PortableValueNode::Unsigned(7),
            ],
        },
        ValuePacket {
            root: 0,
            nodes: vec![
                PortableValueNode::Fields(fields3),
                PortableValueNode::Text("bogus".into()),
                PortableValueNode::Text("m".into()),
                PortableValueNode::Bytes(Vec::new().into()),
            ],
        },
        ValuePacket {
            root: 0,
            nodes: vec![PortableValueNode::Unit],
        },
    ] {
        assert!(ep.invoke(bad_pkt).await.is_err());
    }

    let pub_base = crate::dual_lane::provide_codec_service(
        &fctx_h,
        ServiceName::from("dup.codec.svc"),
        base_contract.clone(),
        CodecSet::single(CodecId::Json),
        None,
        |_r| Box::pin(async { Ok(CodecResponse { codec: CodecId::Json, payload: Vec::new() }) }),
    )
    .unwrap();
    assert!(matches!(
        crate::dual_lane::provide_codec_service(
            &fctx_h,
            ServiceName::from("dup.codec.svc"),
            base_contract,
            CodecSet::single(CodecId::Json),
            None,
            |_r| Box::pin(async { Ok(CodecResponse { codec: CodecId::Json, payload: Vec::new() }) }),
        ),
        Err(PortableServiceError::DuplicatePublication { .. })
    ));
    let other_contract = default_portable_contract("dup.codec.other").unwrap();
    assert!(matches!(
        crate::dual_lane::provide_codec_service(
            &fctx_h,
            ServiceName::from("dup.codec.svc"),
            other_contract,
            CodecSet::single(CodecId::Json),
            None,
            |_r| Box::pin(async { Ok(CodecResponse { codec: CodecId::Json, payload: Vec::new() }) }),
        ),
        Err(PortableServiceError::ContractMismatch { .. })
    ));
    pub_base.remove().unwrap();

    // 5. CAbiExecutor missing cordis_service_dispatch & NULL cordis_alloc ArmedPub rollback.
    let op_provide = cordis_plugin_abi::c_abi_v1::OP_PROVIDE_SERVICE;
    let nodisp_src = tmp.path().join("nodisp.c");
    let nodisp_so = tmp.path().join("libnodisp.so");
    std::fs::write(
        &nodisp_src,
        format!(
            r#"
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
typedef uint32_t (*host_call_fn)(void*, uint32_t, const uint8_t*, size_t, uint8_t**, size_t*);
typedef struct {{ host_call_fn host_call; void* user_data; }} host_ctx_t;
uint8_t* cordis_alloc(size_t s) {{ return (uint8_t*)malloc(s ? s : 1); }}
void cordis_free(uint8_t* p, size_t s) {{ (void)s; free(p); }}
uint32_t cordis_plugin_entry(void* raw_ctx, const uint8_t* cfg, size_t cfg_len) {{
    (void)cfg; (void)cfg_len;
    host_ctx_t* ctx = (host_ctx_t*)raw_ctx;
    const char* reg = "{{\"service\":\"c.nodisp.svc\",\"codecs\":[\"json\"]}}";
    uint8_t* out = NULL; size_t out_len = 0;
    return ctx->host_call(ctx->user_data, {op_provide}, (const uint8_t*)reg, strlen(reg), &out, &out_len);
}}
"#
        ),
    )
    .unwrap();

    let nullalloc_src = tmp.path().join("nullalloc.c");
    let nullalloc_so = tmp.path().join("libnullalloc.so");
    std::fs::write(
        &nullalloc_src,
        format!(
            r#"
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
typedef uint32_t (*host_call_fn)(void*, uint32_t, const uint8_t*, size_t, uint8_t**, size_t*);
typedef struct {{ host_call_fn host_call; void* user_data; }} host_ctx_t;
uint8_t* cordis_alloc(size_t s) {{ (void)s; return NULL; }}
void cordis_free(uint8_t* p, size_t s) {{ (void)s; free(p); }}
uint32_t cordis_service_dispatch(
    const uint8_t* a, size_t b, uint8_t c, const uint8_t* d, size_t e, uint8_t** f, size_t* g
) {{ (void)a;(void)b;(void)c;(void)d;(void)e;*f=NULL;*g=0;return 0; }}
uint32_t cordis_plugin_entry(void* raw_ctx, const uint8_t* cfg, size_t cfg_len) {{
    (void)cfg; (void)cfg_len;
    host_ctx_t* ctx = (host_ctx_t*)raw_ctx;
    const char* reg = "{{\"service\":\"c.nullalloc.svc\",\"codecs\":[\"json\"]}}";
    uint8_t* out = NULL; size_t out_len = 0;
    return ctx->host_call(ctx->user_data, {op_provide}, (const uint8_t*)reg, strlen(reg), &out, &out_len);
}}
"#
        ),
    )
    .unwrap();

    if cc_build(&nodisp_src, &nodisp_so) && cc_build(&nullalloc_src, &nullalloc_so) {
        let c_exec = crate::c_abi_executor::CAbiExecutor::new();
        let def1: crate::c_abi_executor::CAbiDefinition =
            crate::c_abi_executor::CAbiDefinition::from_path("c.nodisp", &nodisp_so)
                .with_authority(standard_test_authority("c.nodisp"))
                .into();
        let prep1 = c_exec.prepare_plugin(def1).unwrap();
        assert!(root.spawn(prep1).await.is_err());

        let def2: crate::c_abi_executor::CAbiDefinition =
            crate::c_abi_executor::CAbiDefinition::from_path("c.nullalloc", &nullalloc_so)
                .with_authority(standard_test_authority("c.nullalloc"))
                .into();
        let prep2 = c_exec.prepare_plugin(def2).unwrap();
        assert!(root.spawn(prep2).await.is_err());
    }

    drop(bridge);
    handle_h.dispose().await.unwrap();
}
}
