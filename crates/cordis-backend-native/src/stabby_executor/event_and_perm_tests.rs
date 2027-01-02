use cordis_core::Context as CoreContext;
use std::convert::Infallible;

use super::super::*;
use super::{CaptureExecutor, make_dummy_bridge, make_in_process_library, standard_test_authority};
#[cfg(not(miri))]
use crate::test_harness::{self as harness, cordis_test};

#[cfg(not(miri))]
cordis_test! {
async fn stabby_vtable_scope_realm_handles_and_toctou_event_codec_changed_error() {
    static ASYNC_EFFECT_RUNS: AtomicUsize = AtomicUsize::new(0);

    extern "C" fn record_async_effect(state: *mut c_void) -> AbiFuture<()> {
        let flag = unsafe { &*(state as *const AtomicUsize) };
        flag.fetch_add(1, Ordering::SeqCst);
        AbiFuture::new(async {
            ASYNC_EFFECT_RUNS.fetch_add(1, Ordering::SeqCst);
            AbiOutcome::Ok(())
        })
    }

    extern "C" fn scope_realm_and_event_apply(
        host: AbiHostContext,
        _cfg: AbiBytes,
    ) -> AbiFuture<()> {
        let vtable = unsafe { &*host.vtable() };
        let local_runs = AtomicUsize::new(0);
        match (vtable.register_async_effect)(
            host.host_data(),
            record_async_effect,
            AbiOwnedPtr::new(local_runs),
        ) {
            AbiOutcome::Ok(()) => {}
            other => {
                return AbiFuture::err(AbiError::internal(format!(
                    "register_async_effect failed: {other:?}"
                )));
            }
        }
        let event = "inv.stabby.toctou";

        let mask = (vtable.event_codec_mask)(
            host.host_data(),
            AbiStr::from(event),
            StabbyOption::None(),
        );
        let expected_mask =
            CodecMask::from_codec(WireCodec::Cbor).union(CodecMask::from_codec(WireCodec::Json));
        if mask != expected_mask {
            return AbiFuture::err(AbiError::internal(format!(
                "expected {expected_mask:?}, got {mask:?}"
            )));
        }

        let realm_handle = match (vtable.new_service_realm)(host.host_data()) {
            AbiOutcome::Ok(id) if id != 0 => id,
            other => {
                return AbiFuture::err(AbiError::internal(format!(
                    "new_service_realm failed: {other:?}"
                )));
            }
        };

        let svc_name = "inv.isolated.svc";
        let isolated_ctx = match host.with_isolated_service(AbiStr::from(svc_name)) {
            AbiOutcome::Ok(c) if !c.is_null() => c,
            _ => {
                return AbiFuture::err(AbiError::internal("with_isolated_service failed"));
            }
        };
        drop(isolated_ctx);

        let mut mappings = StabbyVec::new();
        mappings.push(AbiRealmMapping {
            service_name: AbiStr::from(svc_name),
            realm_handle,
        });
        let multi_realm_ctx = match host.with_service_realms(mappings) {
            AbiOutcome::Ok(c) if !c.is_null() => c,
            _ => {
                return AbiFuture::err(AbiError::internal("with_service_realms failed"));
            }
        };
        drop(multi_realm_ctx);

        let scope_handle = match (vtable.scope)(host.host_data()) {
            AbiOutcome::Ok(id) if id != 0 => id,
            other => {
                return AbiFuture::err(AbiError::internal(format!("scope failed: {other:?}")));
            }
        };
        let child_ctx = match host.with_child_scope() {
            AbiOutcome::Ok(c) if !c.is_null() => c,
            _ => {
                return AbiFuture::err(AbiError::internal("with_child_scope failed"));
            }
        };
        let child_scope_handle = match (vtable.scope)(child_ctx.host_data()) {
            AbiOutcome::Ok(id) if id != 0 && id != scope_handle => id,
            other => {
                return AbiFuture::err(AbiError::internal(format!(
                    "child scope handle invalid: {other:?}"
                )));
            }
        };
        (vtable.drop_handle)(
            child_ctx.host_data(),
            AbiHandleKind::Scope,
            child_scope_handle,
        );
        drop(child_ctx);

        (vtable.drop_handle)(host.host_data(), AbiHandleKind::Scope, scope_handle);
        (vtable.drop_handle)(
            host.host_data(),
            AbiHandleKind::ServiceRealm,
            realm_handle,
        );
        let mut stale_mappings = StabbyVec::new();
        stale_mappings.push(AbiRealmMapping {
            service_name: AbiStr::from(svc_name),
            realm_handle,
        });
        if matches!(host.with_service_realms(stale_mappings), AbiOutcome::Ok(_)) {
            return AbiFuture::err(AbiError::internal("dropped realm handle must be rejected"));
        }

        let rkyv_fut = (vtable.emit_event)(
            host.host_data(),
            AbiStr::from(event),
            StabbyOption::None(),
            WireCodec::Rkyv,
            AbiBytes::from_slice(b"bad"),
            StabbyOption::None(),
        );
        let json_payload = br#"{"retried":true}"#;
        let json_fut = (vtable.emit_event)(
            host.host_data(),
            AbiStr::from(event),
            StabbyOption::None(),
            WireCodec::Json,
            AbiBytes::from_slice(json_payload),
            StabbyOption::None(),
        );

        AbiFuture::new(async move {
            let _keep_host = host;
            match rkyv_fut.await {
                AbiOutcome::Err(err) if err.status == AbiStatusCode::CodecChanged => {}
                other => {
                    return AbiOutcome::Err(AbiError::internal(format!(
                        "expected AbiStatusCode::CodecChanged, got {other:?}"
                    )));
                }
            }
            json_fut.await
        })
    }

    let root = CoreContext::new();
    let seen = Arc::new(AtomicUsize::new(0));
    let seen_cb = Arc::clone(&seen);
    let wire_reg = root
        .on_wire_with(
            "inv.stabby.toctou",
            cordis_core::event::WireCodecMask::from(
                CodecMask::from_codec(WireCodec::Cbor).union(CodecMask::from_codec(WireCodec::Json)),
            ),
            cordis_core::event::observer(
                move |_ctx, payload: cordis_core::event::OpaqueWirePayload| {
                    let seen = Arc::clone(&seen_cb);
                    async move {
                        if payload.codec == cordis_core::event::WireCodecId::from(WireCodec::Json)
                            && payload.bytes.as_slice() == br#"{"retried":true}"#
                        {
                            seen.fetch_add(1, Ordering::SeqCst);
                        }
                        Ok::<(), Infallible>(())
                    }
                },
            ),
            cordis_core::event::ListenerOptions::default(),
        )
        .expect("register polyglot listener");

    let executor = Arc::new(StabbyExecutor {
        library: make_in_process_library(
            "inv.stabby.scope_realm",
            scope_realm_and_event_apply,
        ),
        native_abi_table: Arc::new(NativeAbiTable::new()),
        authority: standard_test_authority("inv.stabby.scope_realm"),
    });
    let prepared = executor
        .prepare_plugin(serde_json::json!({}))
        .expect("prepare stabby plugin");
    let handle = root
        .spawn(prepared)
        .await
        .expect("stabby scope/realm/toctou plugin must succeed");
    assert_eq!(seen.load(Ordering::SeqCst), 1);
    let before_dispose = ASYNC_EFFECT_RUNS.load(Ordering::SeqCst);
    handle.dispose().await.unwrap();
    assert_eq!(ASYNC_EFFECT_RUNS.load(Ordering::SeqCst), before_dispose + 1);
    assert!(wire_reg.remove());
}
}

#[test]
fn runtime_native_bridge_event_codec_mask_intersects_unscoped_core_mask() {
    let root = cordis_core::Context::new();
    let bridge = RuntimeNativeBridge::new(Arc::new(NativeAbiTable::new()));
    assert_eq!(
        bridge.event_codec_mask(&root, "bridge/unregistered", &Routing::Unscoped),
        CodecMask::ALL
    );
    let reg = root
        .on_wire_with(
            "bridge/narrow",
            cordis_core::event::WireCodecMask::from(CodecMask::from_codec(WireCodec::Json)),
            cordis_core::event::observer_sync(|_, _: cordis_core::event::OpaqueWirePayload| {
                Ok::<_, Infallible>(())
            }),
            cordis_core::event::ListenerOptions::default(),
        )
        .unwrap();
    assert_eq!(
        bridge.event_codec_mask(&root, "bridge/narrow", &Routing::Unscoped),
        CodecMask::from_codec(WireCodec::Json)
    );
    assert!(reg.remove());
}

extern "C" fn noop_wire_prefix_cb(
    _state: *mut c_void,
    _event_name: AbiStr,
    _codec: WireCodec,
    _payload: AbiBytes,
    _origin_tag: StabbyOption<u64>,
) -> AbiFuture<StabbyOption<AbiEnvelope>> {
    AbiFuture::ready(AbiOutcome::Ok(StabbyOption::None()))
}

#[cfg(not(miri))]
cordis_test! {
async fn stabby_host_permission_and_container_dir_contracts_hold() {
    let root = CoreContext::new();
    let wire_reg = root
        .on_wire_with(
            "demo.ev",
            cordis_core::event::WireCodecMask::from(CodecMask::from_codec(WireCodec::Json)),
            cordis_core::event::observer(
                |_ctx, _payload: cordis_core::event::OpaqueWirePayload| async {
                    Ok::<(), Infallible>(())
                },
            ),
            cordis_core::event::ListenerOptions::default(),
        )
        .expect("register demo.ev wire listener");

    let captured = Arc::new(Mutex::new(None));
    let plugin = ForeignPlugin::new(
        "test.stabby.perm_contracts",
        Arc::new(CaptureExecutor(Arc::clone(&captured))),
    );
    let input = Plugin::prepare(&plugin, ()).unwrap();
    let handle = root
        .spawn(PreparedPlugin::from_input(plugin, input))
        .await
        .expect("spawn capture");
    let fctx = captured.lock().take().expect("captured ForeignContext");

    let make_auth = |allow: &[&str], dirs: Option<ContainerDirs>| -> Arc<PluginAuthority> {
        let grant = cordis_permissions::PermissionGrant::compile(
            "test.stabby.perm",
            &cordis_permissions::PermissionEntitlements::default(),
            None,
            &cordis_permissions::PermissionPolicyConfig {
                preset: cordis_permissions::PermissionPreset::Restricted,
                allow: allow.iter().copied().map(str::to_owned).collect(),
                ..Default::default()
            },
            dirs,
        )
        .expect("compile auth");
        Arc::new(PluginAuthority::from_grant(grant))
    };

    let bridge_with = |auth: Arc<PluginAuthority>| -> Arc<StabbyHostBridge> {
        let mut b = make_dummy_bridge(fctx.clone(), "test.stabby.perm");
        Arc::get_mut(&mut b).expect("sole Arc").authority = auth;
        b
    };

    let bridge_base = bridge_with(make_auth(&[], None));
    let base_ptr = Arc::as_ptr(&bridge_base) as *mut c_void;

    // 1. Null host_data on host_event_codec_mask fails closed with CodecMask::EMPTY.
    assert_eq!(
        host_event_codec_mask(
            std::ptr::null_mut(),
            AbiStr::from("demo.ev"),
            StabbyOption::None(),
        ),
        CodecMask::EMPTY
    );

    // 2. `host_event_codec_mask` 4-domain disjunction + invalid scope handle fail-closed.
    let json_mask = CodecMask::from_codec(WireCodec::Json);
    assert_eq!(
        host_event_codec_mask(base_ptr, AbiStr::from("demo.ev"), StabbyOption::None()),
        CodecMask::EMPTY
    );
    for single_perm in [
        "event:emit:demo.ev",
        "event:query:demo.ev",
        "event:waterfall:demo.ev",
        "event:subscribe:demo.ev",
    ] {
        let b = bridge_with(make_auth(&[single_perm], None));
        let ptr = Arc::as_ptr(&b) as *mut c_void;
        assert_eq!(
            host_event_codec_mask(ptr, AbiStr::from("demo.ev"), StabbyOption::None()),
            json_mask,
            "single permission `{single_perm}` must authorize event_codec_mask"
        );
        assert_eq!(
            host_event_codec_mask(ptr, AbiStr::from("demo.ev"), StabbyOption::Some(999_999)),
            CodecMask::EMPTY,
            "unknown scope handle must fail closed with CodecMask::EMPTY"
        );
    }

    // 3. `host_on_wire_prefix` empty-prefix domain check vs granted.
    assert!(matches!(
        host_on_wire_prefix(
            base_ptr,
            AbiStr::from(""),
            0,
            json_mask,
            AbiOwnedPtr::null(),
            noop_wire_prefix_cb,
        ),
        AbiOutcome::Err(ref e) if e.status == AbiStatusCode::PermissionDenied
    ));
    let sub_bridge = bridge_with(make_auth(&["event:subscribe"], None));
    let sub_ptr = Arc::as_ptr(&sub_bridge) as *mut c_void;
    assert!(matches!(
        host_on_wire_prefix(
            sub_ptr,
            AbiStr::from(""),
            0,
            json_mask,
            AbiOwnedPtr::null(),
            noop_wire_prefix_cb,
        ),
        AbiOutcome::Ok(id) if id >= 1
    ));

    // 4. `host_caller_has_permission` true, false, and no-caller cases.
    assert!(!host_caller_has_permission(
        base_ptr,
        AbiStr::from("demo:allowed")
    ));
    let caller_auth = make_auth(&["demo:allowed"], None);
    {
        let _guard = enter_host_caller_authority(Some(&caller_auth));
        assert!(host_caller_has_permission(
            base_ptr,
            AbiStr::from("demo:allowed")
        ));
        assert!(!host_caller_has_permission(
            base_ptr,
            AbiStr::from("demo:missing")
        ));
    }

    // 5. `host_container_dir` enforces `fs:read`, `NotFound` when unconfigured, and `check_fs_path`.
    assert!(matches!(
        host_container_dir(base_ptr, AbiContainerDirKind::Data),
        AbiOutcome::Err(ref e) if e.status == AbiStatusCode::PermissionDenied
    ));
    let fs_unconfigured = bridge_with(make_auth(&["fs:read"], None));
    assert!(matches!(
        host_container_dir(
            Arc::as_ptr(&fs_unconfigured) as *mut c_void,
            AbiContainerDirKind::Data
        ),
        AbiOutcome::Err(ref e) if e.status == AbiStatusCode::NotFound
    ));
    let tmp = tempfile::tempdir().expect("tempdir");
    let outside = tempfile::tempdir().expect("outside tempdir");
    let d_path = tmp.path().join("d");
    let c_path = tmp.path().join("c");
    let t_path = tmp.path().join("t");
    std::fs::create_dir_all(&d_path).unwrap();
    std::fs::create_dir_all(&c_path).unwrap();
    std::fs::create_dir_all(&t_path).unwrap();
    let dirs = ContainerDirs::try_new(d_path, c_path, t_path).expect("dirs");
    let dir_bridge = bridge_with(make_auth(&["fs:read"], Some(dirs.clone())));
    assert!(matches!(
        host_container_dir(
            Arc::as_ptr(&dir_bridge) as *mut c_void,
            AbiContainerDirKind::Data
        ),
        AbiOutcome::Ok(ref s) if s.as_str() == dirs.data_dir.to_str().unwrap()
    ));
    #[cfg(unix)]
    {
        std::fs::remove_dir(&dirs.cache_dir).unwrap();
        std::os::unix::fs::symlink(outside.path(), &dirs.cache_dir).unwrap();
        assert!(matches!(
            host_container_dir(
                Arc::as_ptr(&dir_bridge) as *mut c_void,
                AbiContainerDirKind::Cache
            ),
            AbiOutcome::Err(ref e) if e.status == AbiStatusCode::PermissionDenied
        ));
    }

    // 6. After generation disposal, `host_container_dir` and `host_event_codec_mask` fail closed.
    handle.dispose().await.unwrap();
    assert!(matches!(
        host_container_dir(
            Arc::as_ptr(&dir_bridge) as *mut c_void,
            AbiContainerDirKind::Data
        ),
        AbiOutcome::Err(ref e) if e.status == AbiStatusCode::Draining
    ));
    assert_eq!(
        host_event_codec_mask(
            Arc::as_ptr(&dir_bridge) as *mut c_void,
            AbiStr::from("demo.ev"),
            StabbyOption::None(),
        ),
        CodecMask::EMPTY
    );
    assert!(wire_reg.remove());
}
}

#[cfg(not(miri))]
cordis_test! {
async fn stabby_vtable_observers_prefix_listeners_and_stream_transfer_roundtrip() {
    static OBS_EVENTS: AtomicUsize = AtomicUsize::new(0);
    static OBS_NOTIFY: std::sync::LazyLock<tokio::sync::Notify> =
        std::sync::LazyLock::new(tokio::sync::Notify::new);
    static ONCE_EVENTS: AtomicUsize = AtomicUsize::new(0);

    extern "C" fn record_service_observer(
        _state: *mut c_void,
        _service: AbiStr,
        _entry: StabbyOption<AbiPortableServiceEntry>,
    ) -> AbiFuture<()> {
        OBS_EVENTS.fetch_add(1, Ordering::SeqCst);
        OBS_NOTIFY.notify_waiters();
        AbiFuture::ready(AbiOutcome::Ok(()))
    }

    extern "C" fn once_event_cb(
        _state: *mut c_void,
        _codec: WireCodec,
        payload: AbiBytes,
        _next: AbiAroundNext,
    ) -> AbiFuture<StabbyOption<AbiEnvelope>> {
        ONCE_EVENTS.fetch_add(1, Ordering::SeqCst);
        AbiFuture::ready(AbiOutcome::Ok(StabbyOption::Some(AbiEnvelope::new(
            WireCodec::Json,
            payload,
        ))))
    }

    extern "C" fn prefix_echo_cb(
        state: *mut c_void,
        event_name: AbiStr,
        codec: WireCodec,
        payload: AbiBytes,
        _origin_tag: StabbyOption<u64>,
    ) -> AbiFuture<StabbyOption<AbiEnvelope>> {
        let mode = state as usize;
        match mode {
            1 => AbiFuture::ready(AbiOutcome::Err(AbiError::invalid_arg("prefix rejected"))),
            2 => AbiFuture::ready(AbiOutcome::Panicked(AbiStr::from("prefix panicked"))),
            _ => {
                if event_name.as_str().ends_with(".none") {
                    AbiFuture::ready(AbiOutcome::Ok(StabbyOption::None()))
                } else {
                    AbiFuture::ready(AbiOutcome::Ok(StabbyOption::Some(AbiEnvelope::new(
                        codec, payload,
                    ))))
                }
            }
        }
    }

    extern "C" fn dummy_svc_dispatch(
        _state: *mut c_void,
        _method: AbiStr,
        codec: WireCodec,
        payload: AbiBytes,
    ) -> AbiFuture<AbiEnvelope> {
        AbiFuture::ready(AbiOutcome::Ok(AbiEnvelope::new(codec, payload)))
    }

    let root = CoreContext::new();
    let captured_a = Arc::new(Mutex::new(None));
    let plugin_a = ForeignPlugin::new(
        "test.stabby.obs_stream_a",
        Arc::new(CaptureExecutor(Arc::clone(&captured_a))),
    );
    let in_a = Plugin::prepare(&plugin_a, ()).unwrap();
    let handle_a = root
        .spawn(PreparedPlugin::from_input(plugin_a, in_a))
        .await
        .unwrap();
    let fctx_a = captured_a.lock().take().unwrap();
    fctx_a
        .bind_portable_execution_domain(
            cordis_core::__internal::PortableExecutionDomain::reentrant(),
        )
        .unwrap();

    let captured_b = Arc::new(Mutex::new(None));
    let plugin_b = ForeignPlugin::new(
        "test.stabby.obs_stream_b",
        Arc::new(CaptureExecutor(Arc::clone(&captured_b))),
    );
    let in_b = Plugin::prepare(&plugin_b, ()).unwrap();
    let handle_b = root
        .spawn(PreparedPlugin::from_input(plugin_b, in_b))
        .await
        .unwrap();
    let fctx_b = captured_b.lock().take().unwrap();

    let mut bridge_a = make_dummy_bridge(fctx_a, "test.stabby.a");
    Arc::get_mut(&mut bridge_a).unwrap().authority =
        standard_test_authority("test.stabby.a");
    let ptr_a = Arc::as_ptr(&bridge_a) as *mut c_void;

    let mut bridge_b = make_dummy_bridge(fctx_b, "test.stabby.b");
    Arc::get_mut(&mut bridge_b).unwrap().authority =
        standard_test_authority("test.stabby.b");
    let ptr_b = Arc::as_ptr(&bridge_b) as *mut c_void;

    // 1. Portable service observer lifecycle (`host_observe_portable_services` + publish/unpublish + unregister).
    OBS_EVENTS.store(0, Ordering::SeqCst);
    let obs_wait = OBS_NOTIFY.notified();
    tokio::pin!(obs_wait);
    obs_wait.as_mut().enable();
    let obs_id = match host_observe_portable_services(
        ptr_a,
        AbiOwnedPtr::new(1u8),
        record_service_observer,
    ) {
        AbiOutcome::Ok(id) => id,
        other => panic!("observe_portable_services failed: {other:?}"),
    };
    let json_mask = CodecMask::from_codec(WireCodec::Json);
    let pub_id = match host_provide_service(
        ptr_a,
        AbiProvideServiceRequest {
            name: AbiStr::from("obs.demo.svc"),
            native_lane: StabbyOption::None(),
            portable_lane: StabbyOption::Some(AbiPortableServiceLane {
                contract_fingerprint: StabbyOption::None(),
                codec_mask: json_mask,
                state: AbiOwnedPtr::new(1u8),
                dispatch: dummy_svc_dispatch,
            }),
        },
    ) {
        AbiOutcome::Ok(id) => id,
        other => panic!("provide_service failed: {other:?}"),
    };
    let _ = tokio::time::timeout(std::time::Duration::from_millis(100), obs_wait).await;
    assert!(matches!(host_unpublish_service(ptr_a, pub_id), AbiOutcome::Ok(())));
    tokio::task::yield_now().await;
    assert!(OBS_EVENTS.load(Ordering::SeqCst) >= 1);
    assert!(matches!(
        host_unregister_portable_observer(ptr_a, obs_id),
        AbiOutcome::Ok(())
    ));
    assert!(matches!(
        host_unregister_portable_observer(ptr_a, obs_id),
        AbiOutcome::Err(ref e) if e.status == AbiStatusCode::NotFound
    ));

    // 2. Event listener registration (`LISTENER_FLAG_ONCE` + explicit `host_unregister_event`).
    ONCE_EVENTS.store(0, Ordering::SeqCst);
    let once_reg = match host_register_event_listener(
        ptr_a,
        AbiStr::from("stabby.once.query"),
        c_abi_v1::ROLE_RESPONDER,
        c_abi_v1::LISTENER_FLAG_ONCE,
        json_mask,
        AbiOwnedPtr::new(1u8),
        once_event_cb,
    ) {
        AbiOutcome::Ok(id) => id,
        other => panic!("register once responder failed: {other:?}"),
    };
    let q_res = host_query_event(
        ptr_a,
        AbiStr::from("stabby.once.query"),
        StabbyOption::None(),
        WireCodec::Json,
        AbiBytes::from_slice(b"\"ok\""),
        StabbyOption::None(),
    )
    .await;
    assert!(matches!(q_res, AbiOutcome::Ok(ref opt) if opt.is_some()));
    assert_eq!(ONCE_EVENTS.load(Ordering::SeqCst), 1);
    assert!(matches!(
        host_unregister_event(ptr_a, once_reg),
        AbiOutcome::Err(ref e) if e.status == AbiStatusCode::NotFound
    ));

    let persistent_reg = match host_register_event_listener(
        ptr_a,
        AbiStr::from("stabby.persist.ev"),
        c_abi_v1::ROLE_OBSERVER,
        0,
        json_mask,
        AbiOwnedPtr::new(1u8),
        once_event_cb,
    ) {
        AbiOutcome::Ok(id) => id,
        other => panic!("register persistent observer failed: {other:?}"),
    };
    let persist_emit = host_emit_event(
        ptr_a,
        AbiStr::from("stabby.persist.ev"),
        StabbyOption::None(),
        WireCodec::Json,
        AbiBytes::from_slice(b"1"),
        StabbyOption::None(),
    )
    .await;
    assert!(matches!(persist_emit, AbiOutcome::Ok(())));
    assert!(matches!(
        host_unregister_event(ptr_a, persistent_reg),
        AbiOutcome::Ok(())
    ));

    // 3. `host_on_wire_prefix` live dispatch (`Some`, `None`, `Err`, `Panicked`).
    let pfx_reg = match host_on_wire_prefix(
        ptr_a,
        AbiStr::from("pfx."),
        0,
        json_mask,
        AbiOwnedPtr::null(),
        prefix_echo_cb,
    ) {
        AbiOutcome::Ok(id) => id,
        other => panic!("on_wire_prefix failed: {other:?}"),
    };
    let emit_some = host_emit_event(
        ptr_a,
        AbiStr::from("pfx.echo"),
        StabbyOption::None(),
        WireCodec::Json,
        AbiBytes::from_slice(b"123"),
        StabbyOption::None(),
    )
    .await;
    assert!(matches!(emit_some, AbiOutcome::Ok(())));
    let emit_none = host_emit_event(
        ptr_a,
        AbiStr::from("pfx.none"),
        StabbyOption::None(),
        WireCodec::Json,
        AbiBytes::from_slice(b"123"),
        StabbyOption::None(),
    )
    .await;
    assert!(matches!(emit_none, AbiOutcome::Ok(())));
    assert!(matches!(host_unregister_event(ptr_a, pfx_reg), AbiOutcome::Ok(())));

    // 4. Stream vtable lifecycle (`open`, `grant`, `send`, `prepare_export_rx`, `claim_rx`, `recv`, `close_if_unclaimed`, `close`).
    let pair_1 = match host_stream_open(ptr_a, 1) {
        AbiOutcome::Ok(p) => p,
        other => panic!("stream_open 1 failed: {other:?}"),
    };
    assert!(matches!(host_stream_grant(ptr_a, pair_1.rx_handle, 2), AbiOutcome::Ok(())));
    assert!(matches!(
        host_stream_send(ptr_a, pair_1.tx_handle, WireCodec::Json, AbiBytes::from_slice(b"\"item1\"")).await,
        AbiOutcome::Ok(())
    ));
    let token_1 = match host_stream_prepare_export_rx(ptr_a, pair_1.rx_handle) {
        AbiOutcome::Ok(tok) => tok,
        other => panic!("prepare_export_rx failed: {other:?}"),
    };
    assert!(matches!(
        host_stream_claim_rx(ptr_b, pair_1.rx_handle, token_1),
        AbiOutcome::Ok(())
    ));
    let recv_b = host_stream_recv(ptr_b, pair_1.rx_handle).await;
    assert!(matches!(recv_b, AbiOutcome::Ok(ref opt) if opt.is_some()));
    assert!(matches!(host_stream_close(ptr_a, pair_1.tx_handle), AbiOutcome::Ok(())));
    assert!(matches!(host_stream_close(ptr_b, pair_1.rx_handle), AbiOutcome::Ok(())));

    let pair_2 = match host_stream_open(ptr_a, 1) {
        AbiOutcome::Ok(p) => p,
        other => panic!("stream_open 2 failed: {other:?}"),
    };
    let token_2 = match host_stream_prepare_export_rx(ptr_a, pair_2.rx_handle) {
        AbiOutcome::Ok(tok) => tok,
        other => panic!("prepare_export_rx 2 failed: {other:?}"),
    };
    assert!(matches!(
        host_stream_close_if_unclaimed(ptr_a, pair_2.rx_handle, token_2),
        AbiOutcome::Ok(())
    ));
    let _ = host_stream_close(ptr_a, pair_2.tx_handle);

    // 5. High-level `cordis_plugin_sdk::Context::from_stabby` + `RuntimeNativeBridge`
    // (`install_native_bridge`) interoperability across dynamic services, scopes,
    // realms, wire-prefix listeners, observers, and credit streams.
    let native_bridge_handle = install_native_bridge(&root).expect("install_native_bridge");
    struct CaptureCorePlugin(Arc<Mutex<Option<CoreContext>>>);
    impl Plugin for CaptureCorePlugin {
        type Config = ();
        type Input = ();
        type PrepareError = Infallible;
        type ApplyError = Infallible;
        fn name(&self) -> std::borrow::Cow<'_, str> {
            std::borrow::Cow::Borrowed("test.stabby.static_peer")
        }
        fn prepare(&self, (): ()) -> Result<(), Infallible> {
            Ok(())
        }
        fn apply(
            &self,
            ctx: CoreContext,
            (): &(),
        ) -> impl std::future::Future<Output = Result<(), Infallible>> + Send {
            *self.0.lock() = Some(ctx);
            async { Ok(()) }
        }
    }
    let captured_core = Arc::new(Mutex::new(None));
    let core_plugin = CaptureCorePlugin(Arc::clone(&captured_core));
    Plugin::prepare(&core_plugin, ()).unwrap();
    let handle_c = root
        .spawn(PreparedPlugin::from_input(core_plugin, ()))
        .await
        .unwrap();
    let static_core_ctx = captured_core.lock().take().unwrap();
    ForeignContext::try_new(static_core_ctx.clone())
        .unwrap()
        .bind_portable_execution_domain(
            cordis_core::__internal::PortableExecutionDomain::reentrant(),
        )
        .unwrap();

    let bridge_svc = root
        .try_service::<cordis_plugin_abi::core_bridge::NativeBridgeService>()
        .expect("NativeBridgeService installed");
    let bridge_ops = bridge_svc.ops();

    let static_obs_id = bridge_ops
        .observe_portable_services(
            &static_core_ctx,
            AbiOwnedPtr::null(),
            record_service_observer,
        )
        .expect("RuntimeNativeBridge::observe_portable_services");
    let static_pfx_id = bridge_ops
        .on_wire_prefix(
            &static_core_ctx,
            cordis_plugin_abi::core_bridge::RegisterWirePrefixRequest {
                prefix: "rt.bridge.pfx.",
                flags: c_abi_v1::LISTENER_FLAG_ONCE,
                codec_mask: CodecMask::POLYGLOT,
                state: AbiOwnedPtr::null(),
                callback: prefix_echo_cb,
            },
        )
        .expect("RuntimeNativeBridge::on_wire_prefix");

    // SAFETY: `Arc::into_raw(Arc::clone(&bridge_a))` transfers one strong ref released by `host_drop_host`.
    let raw_stabby_ctx = unsafe {
        AbiHostContext::from_raw_parts(
            Arc::into_raw(Arc::clone(&bridge_a)) as *mut c_void,
            &STABBY_HOST_VTABLE,
        )
    };
    let sdk_stabby = cordis_plugin_sdk::Context::from_stabby(raw_stabby_ctx);
    assert!(sdk_stabby.stabby_host_context().is_some());
    sdk_stabby.log(cordis_plugin_abi::v1::LogLevel::Info, "sdk.stabby", "hello");
    sdk_stabby.effect_sync(|| ()).expect("stabby effect_sync");

    let dyn_svc = sdk_stabby
        .provide_dynamic_portable(
            "sdk.stabby.echo",
            CodecMask::POLYGLOT,
            |method, _codec, payload| async move {
                assert_eq!(method, "ping");
                Ok(payload)
            },
        )
        .expect("sdk_stabby provide_dynamic_portable");
    assert!(
        sdk_stabby
            .portable_service_codec_mask("sdk.stabby.echo")
            .contains(WireCodec::Json)
    );
    let (reply_codec, reply_bytes) = sdk_stabby
        .call_dynamic_portable(
            "sdk.stabby.echo",
            "ping",
            WireCodec::Json,
            AbiBytes::from_slice(b"{\"v\":9}"),
        )
        .await
        .expect("sdk_stabby call_dynamic_portable");
    assert_eq!(reply_codec, WireCodec::Json);
    assert_eq!(reply_bytes.as_slice(), b"{\"v\":9}");
    dyn_svc.remove().expect("dyn_svc remove");

    let q_pfx = sdk_stabby
        .query_wire_raw(
            "rt.bridge.pfx.item",
            cordis_plugin_sdk::Routing::Unscoped,
            WireCodec::Json,
            AbiBytes::from_slice(b"77"),
            Some(5),
        )
        .await
        .expect("sdk_stabby query_wire_raw -> RuntimeNativeBridge prefix");
    assert!(matches!(q_pfx, cordis_core::QueryOutcome::Answer(_)));

    let child_sdk = sdk_stabby.with_child_scope().expect("stabby with_child_scope");
    let child_scope = child_sdk.scope().expect("stabby scope");
    let pfx_sub = child_sdk
        .on_wire_prefix(
            "child.pfx.",
            CodecMask::from_codec(WireCodec::Json),
            |_name, _codec, _bytes, _origin| async { Ok(()) },
        )
        .expect("child_sdk on_wire_prefix");
    assert!(
        child_sdk
            .event_wire_codec_mask("child.pfx.ev")
            .contains(WireCodec::Json)
    );
    child_sdk
        .emit_wire_raw(
            "child.pfx.ev",
            cordis_plugin_sdk::Routing::Scoped(child_scope),
            WireCodec::Json,
            AbiBytes::from_slice(b"1"),
            None,
        )
        .await
        .expect("scoped emit_wire_raw on stabby");
    pfx_sub.unsubscribe().expect("pfx_sub unsubscribe");

    let _realm = sdk_stabby.new_service_realm().expect("new_service_realm");
    let _iso_ctx = sdk_stabby
        .with_isolated_service("sdk.stabby.iso")
        .expect("with_isolated_service");

    let (stx, srx) = sdk_stabby
        .open_stream::<u32>(core::num::NonZeroU32::new(1).unwrap())
        .expect("sdk_stabby open_stream");
    srx.grant(core::num::NonZeroU32::new(2).unwrap())
        .expect("srx grant");
    stx.send(101u32).await.expect("stx send 101");
    stx.send(202u32).await.expect("stx send 202");
    assert_eq!(srx.recv().await.expect("srx recv"), Some(101u32));
    let archived = srx
        .recv_archived()
        .await
        .expect("srx recv_archived")
        .expect("Some archived 202");
    assert_eq!(*archived, 202u32);
    stx.close().expect("stx close");
    assert_eq!(srx.recv().await.expect("srx eof"), None);
    srx.close().expect("srx close");

    bridge_ops
        .unregister_portable_observer(&static_core_ctx, static_obs_id)
        .expect("unregister static_obs_id");
    let _ = bridge_ops.unregister_event(&static_core_ctx, static_pfx_id);
    drop(sdk_stabby);
    drop(child_sdk);
    handle_c.dispose().await.unwrap();
    drop(native_bridge_handle);

    drop(bridge_a);
    drop(bridge_b);
    handle_a.dispose().await.unwrap();
    handle_b.dispose().await.unwrap();
}
}

#[cfg(not(miri))]
cordis_test! {
async fn stabby_descriptor_validation_bridged_lanes_tasks_and_stream_limits_table() {
    extern "C" fn dummy_portable_dispatch(
        _state: *mut c_void,
        _method: AbiStr,
        codec: WireCodec,
        payload: AbiBytes,
    ) -> AbiFuture<AbiEnvelope> {
        AbiFuture::ok(AbiEnvelope::new(codec, payload))
    }
    extern "C" fn err_async_effect(_state: *mut c_void) -> AbiFuture<()> {
        AbiFuture::err(AbiError::internal("effect-err"))
    }
    extern "C" fn panic_async_effect(_state: *mut c_void) -> AbiFuture<()> {
        AbiFuture::ready(AbiOutcome::Panicked(AbiStr::from("effect-panicked")))
    }
    extern "C" fn once_event_cb(
        _state: *mut c_void,
        codec: WireCodec,
        payload: AbiBytes,
        _next: AbiAroundNext,
    ) -> AbiFuture<StabbyOption<AbiEnvelope>> {
        AbiFuture::ok(StabbyOption::Some(AbiEnvelope::new(codec, payload)))
    }
    extern "C" fn once_prefix_cb(
        _state: *mut c_void,
        _name: AbiStr,
        codec: WireCodec,
        payload: AbiBytes,
        _origin: StabbyOption<u64>,
    ) -> AbiFuture<StabbyOption<AbiEnvelope>> {
        AbiFuture::ok(StabbyOption::Some(AbiEnvelope::new(codec, payload)))
    }

    // 1. Descriptor structure validation negative table.
    let valid_base = AbiPluginDescriptor {
        name: AbiStr::from("demo.valid"),
        version: AbiStr::from("1.0.0"),
        inject: StabbyVec::new(),
        permissions: StabbyOption::None(),
        locales: StabbyOption::None(),
        flags: 0,
    };
    assert!(validate_descriptor_structure(&valid_base).is_ok());
    let mut bad_name = valid_base.clone();
    bad_name.name = AbiStr::from("");
    assert!(validate_descriptor_structure(&bad_name).is_err());
    let mut bad_ver = valid_base.clone();
    bad_ver.version = AbiStr::from("not-semver");
    assert!(validate_descriptor_structure(&bad_ver).is_err());
    let mut bad_inj = valid_base.clone();
    let mut inj_vec = StabbyVec::new();
    inj_vec.push(AbiStr::from(""));
    bad_inj.inject = inj_vec;
    assert!(validate_descriptor_structure(&bad_inj).is_err());
    let mut empty_perms = valid_base.clone();
    empty_perms.permissions = StabbyOption::Some(AbiStr::from("   "));
    assert!(validate_descriptor_structure(&empty_perms).is_err());
    let mut huge_perms = valid_base.clone();
    let oversized_json = "x".repeat(BoundaryLimits::DEFAULT.max_error_message_bytes + 8);
    huge_perms.permissions = StabbyOption::Some(AbiStr::from(oversized_json.as_str()));
    assert!(validate_descriptor_structure(&huge_perms).is_err());
    let mut empty_locales = valid_base;
    empty_locales.locales = StabbyOption::Some(AbiStr::from(""));
    assert!(validate_descriptor_structure(&empty_locales).is_err());

    // 2. RuntimeNativeBridge & BridgedMultiLaneHandle native_abi + portable validation + lookup.
    let root = CoreContext::new();
    let _nb_guard = install_native_bridge(&root).expect("install_native_bridge");
    let captured_a = Arc::new(Mutex::new(None));
    let plug_a = ForeignPlugin::new(
        "test.stabby.extra.a",
        Arc::new(CaptureExecutor(Arc::clone(&captured_a))),
    );
    let in_a = Plugin::prepare(&plug_a, ()).unwrap();
    let h_a = root.spawn(PreparedPlugin::from_input(plug_a, in_a)).await.unwrap();
    let fctx_a = captured_a.lock().take().unwrap();
    fctx_a
        .bind_portable_execution_domain(
            cordis_core::__internal::PortableExecutionDomain::reentrant(),
        )
        .unwrap();
    let mut bridge_a = make_dummy_bridge(fctx_a.clone(), "test.stabby.extra.a");
    Arc::get_mut(&mut bridge_a).unwrap().authority =
        standard_test_authority("test.stabby.extra.a");
    let ptr_a = Arc::as_ptr(&bridge_a) as *mut c_void;

    let bridge_svc = root
        .try_service::<cordis_plugin_abi::core_bridge::NativeBridgeService>()
        .unwrap();
    let bridge_ops = bridge_svc.ops();
    struct CaptureCoreCtx(Arc<Mutex<Option<CoreContext>>>);
    impl Plugin for CaptureCoreCtx {
        type Config = ();
        type Input = ();
        type PrepareError = Infallible;
        type ApplyError = Infallible;
        fn name(&self) -> std::borrow::Cow<'_, str> {
            std::borrow::Cow::Borrowed("test.stabby.extra.core_peer")
        }
        fn prepare(&self, (): ()) -> Result<(), Infallible> {
            Ok(())
        }
        fn apply(
            &self,
            ctx: CoreContext,
            (): &(),
        ) -> impl std::future::Future<Output = Result<(), Infallible>> + Send {
            *self.0.lock() = Some(ctx);
            async { Ok(()) }
        }
    }
    let cap_core = Arc::new(Mutex::new(None));
    let core_plug = CaptureCoreCtx(Arc::clone(&cap_core));
    Plugin::prepare(&core_plug, ()).unwrap();
    let h_core = root
        .spawn(PreparedPlugin::from_input(core_plug, ()))
        .await
        .unwrap();
    let core_a = cap_core.lock().take().unwrap();
    ForeignContext::try_new(core_a.clone())
        .unwrap()
        .bind_portable_execution_domain(
            cordis_core::__internal::PortableExecutionDomain::reentrant(),
        )
        .unwrap();

    // Null native_abi state, null portable state, and empty portable codec_mask fail closed.
    let u64_report = || AbiTypeReport {
        type_name: AbiStr::from("u64"),
        fingerprint: ContractFingerprint::new(0x1234_5678).unwrap(),
        size: core::mem::size_of::<u64>(),
        align: core::mem::align_of::<u64>(),
    };
    assert!(
        bridge_ops
            .provide_service(
                &core_a,
                cordis_plugin_abi::core_bridge::ProvideServiceRequest {
                    name: "bad.native".to_owned(),
                    static_native: None,
                    native_abi: Some(cordis_plugin_abi::core_bridge::BridgedNativeAbiLaneSpec {
                        abi_report: u64_report(),
                        state: AbiOwnedPtr::null(),
                        library_keepalive: None,
                    }),
                    portable: None,
                },
            )
            .is_err()
    );
    assert!(
        bridge_ops
            .provide_service(
                &core_a,
                cordis_plugin_abi::core_bridge::ProvideServiceRequest {
                    name: "bad.port.null".to_owned(),
                    static_native: None,
                    native_abi: None,
                    portable: Some(cordis_plugin_abi::core_bridge::PortableLaneSpec {
                        contract_fingerprint: None,
                        codec_mask: CodecMask::POLYGLOT,
                        state: AbiOwnedPtr::null(),
                        dispatch: dummy_portable_dispatch,
                    }),
                },
            )
            .is_err()
    );
    assert!(
        bridge_ops
            .provide_service(
                &core_a,
                cordis_plugin_abi::core_bridge::ProvideServiceRequest {
                    name: "bad.port.mask".to_owned(),
                    static_native: None,
                    native_abi: None,
                    portable: Some(cordis_plugin_abi::core_bridge::PortableLaneSpec {
                        contract_fingerprint: None,
                        codec_mask: CodecMask::EMPTY,
                        state: AbiOwnedPtr::new(1u64),
                        dispatch: dummy_portable_dispatch,
                    }),
                },
            )
            .is_err()
    );

    // Valid native_abi + portable publication, in-place set, mismatched-name rejection, and host_lookup_native_service.
    let pub_handle = bridge_ops
        .provide_service(
            &core_a,
            cordis_plugin_abi::core_bridge::ProvideServiceRequest {
                name: "bridged.multi.svc".to_owned(),
                static_native: Some(cordis_plugin_abi::core_bridge::StaticNativeLaneSpec {
                    type_id: core::any::TypeId::of::<u64>(),
                    value: Arc::new(11u64),
                }),
                native_abi: Some(cordis_plugin_abi::core_bridge::BridgedNativeAbiLaneSpec {
                    abi_report: u64_report(),
                    state: AbiOwnedPtr::new(11u64),
                    library_keepalive: None,
                }),
                portable: Some(cordis_plugin_abi::core_bridge::PortableLaneSpec {
                    contract_fingerprint: None,
                    codec_mask: CodecMask::POLYGLOT,
                    state: AbiOwnedPtr::new(11u64),
                    dispatch: dummy_portable_dispatch,
                }),
            },
        )
        .expect("provide multi-lane service");

    // Note: RuntimeNativeBridge uses its own NativeAbiTable, while bridge_a has its own NativeAbiTable;
    // exercise host_lookup_native_service on bridge_a by publishing via host_provide_service on ptr_a too.
    let host_native_pub = match host_provide_service(
        ptr_a,
        AbiProvideServiceRequest {
            name: AbiStr::from("stabby.native.u64"),
            native_lane: StabbyOption::Some(cordis_plugin_abi::stabby_v1::AbiNativeServiceLane {
                type_report: u64_report(),
                state: AbiOwnedPtr::new(99u64),
            }),
            portable_lane: StabbyOption::None(),
        },
    ) {
        AbiOutcome::Ok(id) => id,
        other => panic!("host_provide_service native failed: {other:?}"),
    };
    if let AbiOutcome::Ok(lease) =
        host_lookup_native_service(ptr_a, AbiStr::from("stabby.native.u64"), u64_report())
    {
        let val = unsafe { *(lease.endpoint_ptr() as *const u64) };
        assert_eq!(val, 99u64);
        drop(lease);
    } else {
        panic!("host_lookup_native_service failed");
    }
    let _ = host_unpublish_service(ptr_a, host_native_pub);

    // Mismatched name in BridgedMultiLaneHandle::set fails closed.
    assert!(
        pub_handle
            .set(cordis_plugin_abi::core_bridge::ProvideServiceRequest {
                name: "wrong.name".to_owned(),
                static_native: None,
                native_abi: None,
                portable: None,
            })
            .is_err()
    );
    // Dropping active lanes in BridgedMultiLaneHandle::set returns AbiMismatch, while matching lanes succeed.
    assert_eq!(
        pub_handle
            .set(cordis_plugin_abi::core_bridge::ProvideServiceRequest {
                name: "bridged.multi.svc".to_owned(),
                static_native: Some(cordis_plugin_abi::core_bridge::StaticNativeLaneSpec {
                    type_id: core::any::TypeId::of::<u64>(),
                    value: Arc::new(22u64),
                }),
                native_abi: None,
                portable: None,
            })
            .unwrap_err()
            .status,
        AbiStatusCode::AbiMismatch
    );
    pub_handle
        .set(cordis_plugin_abi::core_bridge::ProvideServiceRequest {
            name: "bridged.multi.svc".to_owned(),
            static_native: Some(cordis_plugin_abi::core_bridge::StaticNativeLaneSpec {
                type_id: core::any::TypeId::of::<u64>(),
                value: Arc::new(22u64),
            }),
            native_abi: Some(cordis_plugin_abi::core_bridge::BridgedNativeAbiLaneSpec {
                abi_report: u64_report(),
                state: AbiOwnedPtr::new(22u64),
                library_keepalive: None,
            }),
            portable: Some(cordis_plugin_abi::core_bridge::PortableLaneSpec {
                contract_fingerprint: None,
                codec_mask: CodecMask::POLYGLOT,
                state: AbiOwnedPtr::new(22u64),
                dispatch: dummy_portable_dispatch,
            }),
        })
        .expect("in-place set");
    pub_handle.remove().expect("first remove");
    pub_handle.remove().expect("idempotent second remove");
    assert_eq!(
        pub_handle
            .set(cordis_plugin_abi::core_bridge::ProvideServiceRequest {
                name: "bridged.multi.svc".to_owned(),
                static_native: None,
                native_abi: None,
                portable: None,
            })
            .unwrap_err()
            .status,
        AbiStatusCode::NotFound
    );

    assert_eq!(
        bridge_ops
            .unregister_portable_observer(&core_a, 999_999)
            .unwrap_err()
            .status,
        AbiStatusCode::NotFound
    );

    // Once-listener registration via RuntimeNativeBridge::register_event triggers once_evict.
    let once_reg = bridge_ops
        .register_event(
            &core_a,
            cordis_plugin_abi::core_bridge::RegisterEventRequest {
                event_name: "rt.once.ev",
                role: c_abi_v1::ROLE_RESPONDER,
                flags: c_abi_v1::LISTENER_FLAG_ONCE,
                codec_mask: CodecMask::POLYGLOT,
                state: AbiOwnedPtr::null(),
                callback: once_event_cb,
            },
        )
        .expect("register once event");
    let _ = bridge_ops
        .query_event(
            &core_a,
            "rt.once.ev",
            cordis_core::event::Routing::Unscoped,
            WireCodec::Json,
            AbiBytes::from_slice(b"1"),
            None,
        )
        .await;
    let _ = once_reg;

    // 3. host_spawn_task (Ok, Err, Panicked, Pending->Ready), host_on_wire_prefix (empty mask + once eviction),
    // and host_register_async_effect (Err + Panicked on disposal).
    assert!(matches!(host_spawn_task(ptr_a, AbiFuture::ok(())), AbiOutcome::Ok(())));
    assert!(matches!(
        host_spawn_task(ptr_a, AbiFuture::err(AbiError::invalid_arg("bg-err"))),
        AbiOutcome::Ok(())
    ));
    assert!(matches!(
        host_spawn_task(
            ptr_a,
            AbiFuture::ready(AbiOutcome::Panicked(AbiStr::from("bg-panic")))
        ),
        AbiOutcome::Ok(())
    ));
    let mut yielded = false;
    let pending_then_ok = AbiFuture::new(core::future::poll_fn(move |cx| {
        if !yielded {
            yielded = true;
            cx.waker().wake_by_ref();
            Poll::Pending
        } else {
            Poll::Ready(AbiOutcome::Ok(()))
        }
    }));
    assert!(matches!(host_spawn_task(ptr_a, pending_then_ok), AbiOutcome::Ok(())));
    tokio::task::yield_now().await;

    assert!(matches!(
        host_on_wire_prefix(
            ptr_a,
            AbiStr::from("empty.mask."),
            0,
            CodecMask::EMPTY,
            AbiOwnedPtr::null(),
            once_prefix_cb,
        ),
        AbiOutcome::Err(_)
    ));
    let once_pfx_id = match host_on_wire_prefix(
        ptr_a,
        AbiStr::from("once.pfx."),
        c_abi_v1::LISTENER_FLAG_ONCE,
        CodecMask::POLYGLOT,
        AbiOwnedPtr::null(),
        once_prefix_cb,
    ) {
        AbiOutcome::Ok(id) => id,
        other => panic!("once prefix failed: {other:?}"),
    };
    let _ = host_query_event(
        ptr_a,
        AbiStr::from("once.pfx.hit"),
        StabbyOption::None(),
        WireCodec::Json,
        AbiBytes::from_slice(b"7"),
        StabbyOption::None(),
    )
    .await;
    let _ = once_pfx_id;

    // 4. Stream registry negative & limit branches (token==0, mismatched token, already owned, FrameTooLarge).
    let sp = match host_stream_open(ptr_a, 2) {
        AbiOutcome::Ok(p) => p,
        other => panic!("stream_open failed: {other:?}"),
    };
    assert!(matches!(
        host_stream_close_if_unclaimed(ptr_a, sp.rx_handle, 0),
        AbiOutcome::Err(_)
    ));
    assert!(matches!(
        host_stream_close_if_unclaimed(ptr_a, sp.rx_handle, 42),
        AbiOutcome::Ok(())
    ));
    assert!(matches!(
        host_stream_close_if_unclaimed(ptr_a, 987_654_321, 42),
        AbiOutcome::Ok(())
    ));
    let tok = match host_stream_prepare_export_rx(ptr_a, sp.rx_handle) {
        AbiOutcome::Ok(t) => t,
        other => panic!("prepare_export_rx failed: {other:?}"),
    };
    assert!(matches!(
        host_stream_close_if_unclaimed(ptr_a, sp.rx_handle, tok.wrapping_add(1)),
        AbiOutcome::Err(_)
    ));
    assert!(matches!(
        host_stream_close_if_unclaimed(ptr_a, sp.rx_handle, tok),
        AbiOutcome::Ok(())
    ));
    let oversized_frame = AbiBytes::from_vec(vec![0u8; MAX_PORTABLE_PAYLOAD_BYTES + 1]);
    assert!(matches!(
        host_stream_send(ptr_a, sp.tx_handle, WireCodec::Json, oversized_frame).await,
        AbiOutcome::Err(_)
    ));
    let _ = host_stream_close(ptr_a, sp.tx_handle);

    // 5. SDK `Context::from_stabby` + `Context::from_core` typed service, portable events, logs, & dirs.
    mod typed_adder_svc {
        #[cordis_plugin_sdk::cordis_service(portable, name = "sdk.typed.adder")]
        pub trait TypedAdder {
            async fn add(&self, a: u32, b: u32) -> cordis_plugin_sdk::PluginResult<u32>;
        }
        pub struct AdderImpl(pub u32);
        impl TypedAdder for AdderImpl {
            async fn add(&self, a: u32, b: u32) -> cordis_plugin_sdk::PluginResult<u32> {
                Ok(a + b + self.0)
            }
        }
    }
    use typed_adder_svc::{AdderImpl, TypedAdderService};

    let raw_stabby = unsafe {
        AbiHostContext::from_raw_parts(
            Arc::into_raw(Arc::clone(&bridge_a)) as *mut c_void,
            &STABBY_HOST_VTABLE,
        )
    };
    let sdk_stabby = cordis_plugin_sdk::Context::from_stabby(raw_stabby);
    let sdk_static = cordis_plugin_sdk::Context::from_core(core_a.clone());

    for lvl in [
        cordis_plugin_abi::v1::LogLevel::Error,
        cordis_plugin_abi::v1::LogLevel::Warn,
        cordis_plugin_abi::v1::LogLevel::Info,
        cordis_plugin_abi::v1::LogLevel::Debug,
        cordis_plugin_abi::v1::LogLevel::Trace,
    ] {
        sdk_static.log(lvl, "", "root-target-msg");
        sdk_static.log(lvl, "sub.target", "named-target-msg");
    }
    assert!(sdk_static.data_dir().is_err());
    assert!(sdk_stabby.data_dir().is_err());
    assert!(sdk_stabby.cache_dir().is_err());
    assert!(sdk_stabby.tmp_dir().is_err());

    let stabby_pub = sdk_stabby
        .provide(TypedAdderService::new(AdderImpl(10)))
        .expect("sdk_stabby provide TypedAdderService");
    let resolved_adder = sdk_stabby
        .service::<TypedAdderService>()
        .expect("sdk_stabby resolve TypedAdderService");
    assert_eq!(resolved_adder.add(3, 4).await.unwrap(), 17);
    stabby_pub
        .set(TypedAdderService::new(AdderImpl(20)))
        .expect("stabby_pub in-place set");
    assert_eq!(resolved_adder.add(3, 4).await.unwrap(), 27);
    stabby_pub.remove().expect("stabby_pub remove");

    let static_pub = sdk_static
        .provide(TypedAdderService::new(AdderImpl(1)))
        .expect("sdk_static provide");
    static_pub
        .set(TypedAdderService::new(AdderImpl(2)))
        .expect("sdk_static set");
    static_pub.remove().expect("sdk_static remove");

    // Portable emit / query / waterfall across `sdk_stabby` and `sdk_static`.
    let _ev_obs = core_a
        .on_wire_with(
            "sdk.port.emit",
            cordis_core::event::WireCodecMask::ALL,
            cordis_core::event::observer(|_ctx, _w| async { Ok::<(), Infallible>(()) }),
            cordis_core::event::ListenerOptions::default(),
        )
        .unwrap();
    sdk_stabby
        .emit_portable(
            "sdk.port.emit",
            cordis_plugin_sdk::Routing::Unscoped,
            &42u32,
            CodecMask::ALL,
        )
        .await
        .expect("sdk_stabby emit_portable");
    sdk_static
        .emit_portable(
            "sdk.port.emit",
            cordis_plugin_sdk::Routing::Unscoped,
            &42u32,
            CodecMask::ALL,
        )
        .await
        .expect("sdk_static emit_portable");

    let _wf_reg = bridge_ops
        .register_event(
            &core_a,
            cordis_plugin_abi::core_bridge::RegisterEventRequest {
                event_name: "sdk.port.wf",
                role: c_abi_v1::ROLE_MAPPER,
                flags: 0,
                codec_mask: CodecMask::POLYGLOT,
                state: AbiOwnedPtr::null(),
                callback: once_event_cb,
            },
        )
        .unwrap();
    let wf_out = sdk_stabby
        .waterfall_portable(
            "sdk.port.wf",
            cordis_plugin_sdk::Routing::Unscoped,
            &55u32,
            CodecMask::POLYGLOT,
        )
        .await
        .expect("sdk_stabby waterfall_portable");
    assert_eq!(wf_out, 55u32);
    let wf_static = sdk_static
        .waterfall_portable(
            "sdk.port.wf",
            cordis_plugin_sdk::Routing::Unscoped,
            &66u32,
            CodecMask::POLYGLOT,
        )
        .await
        .expect("sdk_static waterfall_portable");
    assert_eq!(wf_static, 66u32);
    let (_, wf_raw) = sdk_static
        .waterfall_wire_raw(
            "sdk.port.wf",
            cordis_plugin_sdk::Routing::Unscoped,
            WireCodec::Json,
            AbiBytes::from_slice(b"88"),
            None,
        )
        .await
        .expect("sdk_static waterfall_wire_raw");
    assert_eq!(wf_raw.as_slice(), b"88");

    let _q_reg = bridge_ops
        .register_event(
            &core_a,
            cordis_plugin_abi::core_bridge::RegisterEventRequest {
                event_name: "sdk.port.q",
                role: c_abi_v1::ROLE_RESPONDER,
                flags: 0,
                codec_mask: CodecMask::POLYGLOT,
                state: AbiOwnedPtr::null(),
                callback: once_event_cb,
            },
        )
        .unwrap();
    let q_out: cordis_plugin_sdk::QueryOutcome<u32> = sdk_stabby
        .query_portable(
            "sdk.port.q",
            cordis_plugin_sdk::Routing::Unscoped,
            &77u32,
            CodecMask::POLYGLOT,
        )
        .await
        .expect("sdk_stabby query_portable");
    assert_eq!(q_out, cordis_plugin_sdk::QueryOutcome::Answer(77u32));
    let q_static: cordis_plugin_sdk::QueryOutcome<u32> = sdk_static
        .query_portable(
            "sdk.port.q",
            cordis_plugin_sdk::Routing::Unscoped,
            &99u32,
            CodecMask::POLYGLOT,
        )
        .await
        .expect("sdk_static query_portable");
    assert_eq!(q_static, cordis_plugin_sdk::QueryOutcome::Answer(99u32));

    // Register failing & panicking async effects right before disposal so their cleanup branches execute.
    let _ = host_register_async_effect(ptr_a, err_async_effect, AbiOwnedPtr::null());
    let _ = host_register_async_effect(ptr_a, panic_async_effect, AbiOwnedPtr::null());

    drop(sdk_stabby);
    drop(sdk_static);
    drop(bridge_a);
    let _ = h_core.dispose().await;
    let _ = h_a.dispose().await;
}

async fn stabby_activate_permissions_slab_and_stream_anchor_bounds_table() {
    extern "C" fn ok_apply(_: AbiHostContext, _: AbiBytes) -> AbiFuture<()> {
        AbiFuture::ok(())
    }

    // 1. `StabbyLibraryBacking` accessors & `ShardedGenerationalSlab` edge arms.
    let base_lib = make_in_process_library("stabby.perm.edge", ok_apply);
    assert_eq!(
        base_lib.backing.unload_policy(),
        NativeUnloadPolicy::RetainMapping
    );
    assert!(base_lib.backing.staged_lease().is_none());
    assert!(base_lib.backing.preloaded_runtime().is_none());

    let slab = ShardedGenerationalSlab::<u32>::new();
    assert!(slab.take(0).is_none());
    assert!(slab.take(ShardedGenerationalSlab::<u32>::pack_token(0, 0, 0)).is_none());
    assert!(slab.take(ShardedGenerationalSlab::<u32>::pack_token(0, 99, 1)).is_none());
    let tok = slab.insert(42).expect("slab insert");
    assert_eq!(slab.take(tok), Some(42));
    assert!(slab.take(tok).is_none());

    // 2. `StabbyInstance::activate` permission validation (`Some("")`, malformed JSON, denied capability).
    extern "C" fn dummy_desc() -> AbiOutcome<AbiPluginDescriptor> {
        AbiOutcome::Err(AbiError::new(
            AbiStatusCode::Unavailable,
            "unused",
            "unused",
        ))
    }
    let root = CoreContext::new();
    for bad_perm in [
        "",
        "{not-json",
        r#"{"version":1,"permissions":[{"name":"fs:write","scope":"/etc"}]}"#,
        r#"[{"name":"fs:write","scope":"/etc"}]"#,
    ] {
        let lib = Arc::new(StabbyLoadedLibrary {
            entry: StabbyPluginEntry {
                abi_version: ABI_VERSION,
                descriptor: dummy_desc,
                apply: ok_apply,
            },
            descriptor: AbiPluginDescriptor {
                name: AbiStr::from("stabby.perm.bad"),
                version: AbiStr::from("0.1.0"),
                inject: StabbyVec::new(),
                permissions: StabbyOption::Some(AbiStr::from(bad_perm)),
                locales: StabbyOption::None(),
                flags: 0,
            },
            backing: StabbyLibraryBacking::InProcess {
                policy: NativeUnloadPolicy::RetainMapping,
            },
            path: PathBuf::new(),
        });
        let exec = Arc::new(StabbyExecutor {
            library: lib,
            native_abi_table: Arc::new(NativeAbiTable::new()),
            authority: default_restricted_authority("stabby.perm.bad"),
        });
        let plugin = exec.as_plugin();
        let input = cordis_core::Plugin::prepare(&plugin, serde_json::json!({})).unwrap();
        assert!(
            root.spawn(cordis_core::PreparedPlugin::from_input(plugin, input))
                .await
                .is_err(),
            "descriptor permissions `{bad_perm}` must fail closed on activate"
        );
    }

    // 3. `CoreStreamAnchor::open_on_foreign_context` bounds & `AroundNextGuard` drop cleanup + authority-filtered portable discovery.
    let slot_a = Arc::new(Mutex::new(None));
    let plug_a = ForeignPlugin::new(
        "stabby.anchor.edge",
        Arc::new(CaptureExecutor(Arc::clone(&slot_a))),
    );
    let in_a = cordis_core::Plugin::prepare(&plug_a, ()).unwrap();
    let h_a = root
        .spawn(cordis_core::PreparedPlugin::from_input(plug_a, in_a))
        .await
        .unwrap();
    let fctx = slot_a.lock().take().unwrap();
    fctx.bind_portable_execution_domain(
        cordis_core::__internal::PortableExecutionDomain::reentrant(),
    )
    .unwrap();

    assert!(
        cordis_foreign::stream::CoreStreamAnchor::open_on_foreign_context(&fctx, 0, Box::new(|| {}))
            .is_err()
    );
    assert!(
        cordis_foreign::stream::CoreStreamAnchor::open_on_foreign_context(
            &fctx,
            usize::MAX,
            Box::new(|| {}),
        )
        .is_err()
    );

    let root_slab = RootAroundNextSlab::for_context(&fctx).unwrap();
    let dummy_next = root_slab
        .insert(AroundNextEntry {
            next: None,
            origin_tag: None,
        })
        .unwrap();
    let guard = AroundNextGuard::new(&root_slab, dummy_next);
    drop(guard);
    assert!(root_slab.take(dummy_next).is_none());

    let bridge = make_dummy_bridge(fctx.clone(), "stabby.auth.filter");
    let ptr = Arc::as_ptr(&bridge) as *mut c_void;
    extern "C" fn noop_port_call(
        _: *mut c_void,
        _: AbiStr,
        codec: WireCodec,
        payload: AbiBytes,
    ) -> AbiFuture<AbiEnvelope> {
        AbiFuture::ok(AbiEnvelope::new(codec, payload))
    }
    extern "C" fn noop_obs_cb(
        _: *mut c_void,
        _: AbiStr,
        _: StabbyOption<AbiPortableServiceEntry>,
    ) -> AbiFuture<()> {
        AbiFuture::ok(())
    }
    let restricted = default_restricted_authority("stabby.denied.observer");
    let _obs_rec = spawn_portable_service_observer(
        &fctx,
        Some(Arc::clone(&restricted)),
        AbiOwnedPtr::null(),
        noop_obs_cb,
        None,
    )
    .unwrap();
    let bridge_full = Arc::new(StabbyHostBridge {
        authority: standard_test_authority("stabby.provider"),
        context: fctx.clone(),
        scope: HostAsyncScope::bind(&fctx).unwrap(),
        native_abi_table: Arc::new(NativeAbiTable::new()),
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
        _library: base_lib,
    });
    let _ = host_provide_service(
        Arc::as_ptr(&bridge_full) as *mut c_void,
        cordis_plugin_abi::stabby_v1::AbiProvideServiceRequest {
            name: AbiStr::from("stabby.filtered.svc"),
            native_lane: StabbyOption::None(),
            portable_lane: StabbyOption::Some(
                cordis_plugin_abi::stabby_v1::AbiPortableServiceLane {
                    contract_fingerprint: StabbyOption::None(),
                    codec_mask: CodecMask::POLYGLOT,
                    state: AbiOwnedPtr::null(),
                    dispatch: noop_port_call,
                },
            ),
        },
    );
    let filtered = collect_visible_portable_services(&fctx, Some(&restricted)).unwrap();
    assert!(
        filtered.iter().all(|e| e.name.as_str() != "stabby.filtered.svc"),
        "restricted authority without service:call must filter out portable service"
    );
    let _ = ptr;
    drop(bridge_full);
    drop(bridge);
    h_a.dispose().await.unwrap();
}

async fn stabby_unload_policy_drain_all_observer_masks_and_exact_payload_limits_hold() {
    use cordis_plugin_abi::core_bridge::{
        CallPortableRequest, NativeBridgeOps, NativeBridgeService, RegisterWirePrefixRequest,
    };

    // 1. StabbyLibraryBacking::unload_policy, StabbyExecutor::effective_unload_policy,
    //    validate_descriptor_structure exact 64 KiB boundary, and StabbyBridgeHandle::drop.
    for policy in [
        NativeUnloadPolicy::RetainMapping,
        NativeUnloadPolicy::UnloadOnDrop,
    ] {
        let lib = Arc::new(StabbyLoadedLibrary {
            entry: StabbyPluginEntry {
                abi_version: ABI_VERSION,
                descriptor: super::noop_descriptor,
                apply: super::noop_apply,
            },
            descriptor: AbiPluginDescriptor {
                name: AbiStr::from("stabby.policy.unit"),
                version: AbiStr::from("0.1.0"),
                inject: StabbyVec::new(),
                permissions: StabbyOption::None(),
                locales: StabbyOption::None(),
                flags: 0,
            },
            backing: StabbyLibraryBacking::InProcess { policy },
            path: PathBuf::new(),
        });
        let exec = StabbyExecutor {
            library: lib,
            native_abi_table: Arc::new(NativeAbiTable::new()),
            authority: standard_test_authority("stabby.policy.unit"),
        };
        assert_eq!(exec.effective_unload_policy(), policy);
    }

    let limit_64k = BoundaryLimits::DEFAULT.max_error_message_bytes;
    let exact_perms = format!("[\"{}\"]", "p".repeat(limit_64k - 4));
    assert_eq!(exact_perms.len(), limit_64k);
    let over_perms = format!("[\"{}\"]", "p".repeat(limit_64k - 3));
    assert_eq!(over_perms.len(), limit_64k + 1);
    let mk_desc = |perms: &str| AbiPluginDescriptor {
        name: AbiStr::from("stabby.desc.bound"),
        version: AbiStr::from("0.1.0"),
        inject: StabbyVec::new(),
        permissions: StabbyOption::Some(AbiStr::from(perms)),
        locales: StabbyOption::None(),
        flags: 0,
    };
    assert!(validate_descriptor_structure(&mk_desc(&exact_perms)).is_ok());
    assert!(validate_descriptor_structure(&mk_desc(&over_perms)).is_err());

    let nb_root = CoreContext::new();
    let nb_handle = install_native_bridge(&nb_root).expect("install native bridge");
    assert!(nb_root.try_service::<NativeBridgeService>().is_ok());
    drop(nb_handle);
    assert!(
        nb_root.try_service::<NativeBridgeService>().is_err(),
        "dropping StabbyBridgeHandle must unpublish NativeBridgeService"
    );

    assert_eq!(host_generation(std::ptr::null_mut()), 0);

    // 2. Live bridge setup for generation_state.drain_all, handles.remove_scope/clear,
    //    PortableObserverRecord::retire, waker_lease, ensure_library_keepalive, host_log,
    //    host_with_service_realms exact 4096 boundary, observer codec masks, and payload caps.
    let root = CoreContext::new();
    let log_buf =
        Arc::new(cordis_core::logger::BufferExporter::new(8, cordis_core::logger::Level::Debug).unwrap());
    let _log_reg = root.add_exporter(log_buf.clone()).unwrap();

    let slot1 = Arc::new(Mutex::new(None));
    let plug1 = ForeignPlugin::new("stabby.unit.1", Arc::new(CaptureExecutor(Arc::clone(&slot1))));
    let h1 = root
        .spawn(PreparedPlugin::from_input(
            plug1,
            Plugin::prepare(&ForeignPlugin::new("tmp", Arc::new(CaptureExecutor(Arc::new(Mutex::new(None))))), ()).unwrap(),
        ))
        .await
        .unwrap();
    let fctx1 = slot1.lock().take().unwrap();
    fctx1
        .bind_portable_execution_domain(
            cordis_core::__internal::PortableExecutionDomain::reentrant(),
        )
        .unwrap();

    let slot2 = Arc::new(Mutex::new(None));
    let plug2 = ForeignPlugin::new("stabby.unit.2", Arc::new(CaptureExecutor(Arc::clone(&slot2))));
    let in2 = Plugin::prepare(&plug2, ()).unwrap();
    let h2 = root.spawn(PreparedPlugin::from_input(plug2, in2)).await.unwrap();
    let fctx2 = slot2.lock().take().unwrap();
    fctx2
        .bind_portable_execution_domain(
            cordis_core::__internal::PortableExecutionDomain::reentrant(),
        )
        .unwrap();

    let mut bridge1 = make_dummy_bridge(fctx1.clone(), "stabby.unit.b1");
    Arc::get_mut(&mut bridge1).unwrap().authority = standard_test_authority("stabby.unit.b1");
    let ptr1 = Arc::as_ptr(&bridge1) as *mut c_void;

    let mut bridge2 = make_dummy_bridge(fctx2.clone(), "stabby.unit.b2");
    Arc::get_mut(&mut bridge2).unwrap().authority = standard_test_authority("stabby.unit.b2");
    let ptr2 = Arc::as_ptr(&bridge2) as *mut c_void;
    assert!(host_generation(ptr2) > 1);

    assert!(bridge1.waker_lease().is_some());
    assert!(!*bridge1.lib_keepalive_registered.lock());
    bridge1.ensure_library_keepalive().expect("keepalive on live fiber");
    assert!(*bridge1.lib_keepalive_registered.lock());

    h2.dispose().await.unwrap();
    let closed_lib = make_in_process_library("stabby.closed.lib", super::noop_apply);
    let closed_bridge = StabbyHostBridge {
        context: fctx2,
        scope: bridge1.scope.clone(),
        native_abi_table: Arc::new(NativeAbiTable::new()),
        authority: standard_test_authority("stabby.closed"),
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
        _library: closed_lib,
    };
    assert!(closed_bridge.ensure_library_keepalive().is_err());

    host_log(
        ptr1,
        LogLevel::Warn,
        AbiStr::from("stabby.log.target"),
        AbiStr::from("stabby-log-message"),
    );
    assert!(
        log_buf
            .snapshot()
            .iter()
            .any(|r| r.channel() == "stabby.log.target" && r.text() == "stabby-log-message"),
        "host_log must deliver record through Core logger exporter"
    );

    // Scope remove_scope and host_with_service_realms exact 4096 boundary.
    let sid_tmp = match host_scope(ptr1) {
        AbiOutcome::Ok(id) => id,
        other => panic!("host_scope: {other:?}"),
    };
    assert!(bridge1.generation_state.handles.get_scope(sid_tmp).is_some());
    host_drop_handle(ptr1, AbiHandleKind::Scope, sid_tmp);
    assert!(
        bridge1.generation_state.handles.get_scope(sid_tmp).is_none(),
        "remove_scope must delete scope handle from table"
    );

    let mut maps_4096 = StabbyVec::with_capacity(MAX_HOST_HANDLES_PER_PLUGIN);
    for _ in 0..MAX_HOST_HANDLES_PER_PLUGIN {
        maps_4096.push(AbiRealmMapping {
            service_name: AbiStr::from("svc.realm"),
            realm_handle: 999_999,
        });
    }
    assert!(matches!(
        host_with_service_realms(ptr1, maps_4096),
        AbiOutcome::Err(ref e) if e.status == AbiStatusCode::InvalidArg
    ));
    let mut maps_4097 = StabbyVec::with_capacity(MAX_HOST_HANDLES_PER_PLUGIN + 1);
    for _ in 0..=MAX_HOST_HANDLES_PER_PLUGIN {
        maps_4097.push(AbiRealmMapping {
            service_name: AbiStr::from("svc.realm"),
            realm_handle: 999_999,
        });
    }
    assert!(matches!(
        host_with_service_realms(ptr1, maps_4097),
        AbiOutcome::Err(ref e) if e.status == AbiStatusCode::QuotaExceeded
    ));

    // Observer codec-mask bitwise intersection (JSON-only 0x01 vs unknown high bit 0x80).
    static OBS_RECORDS: Mutex<Vec<(String, Option<u8>)>> = Mutex::new(Vec::new());
    static OBS_CAPTURED_NOTIFY: tokio::sync::Notify = tokio::sync::Notify::const_new();
    extern "C" fn capture_obs_cb(
        _: *mut c_void,
        name: AbiStr,
        entry: StabbyOption<AbiPortableServiceEntry>,
    ) -> AbiFuture<()> {
        let mask_bits = Option::<AbiPortableServiceEntry>::from(entry).map(|e| e.codec_mask.bits());
        OBS_RECORDS.lock().push((name.as_str().to_owned(), mask_bits));
        OBS_CAPTURED_NOTIFY.notify_waiters();
        AbiFuture::ok(())
    }
    extern "C" fn echo_port_dispatch(
        _: *mut c_void,
        _: AbiStr,
        codec: WireCodec,
        payload: AbiBytes,
    ) -> AbiFuture<AbiEnvelope> {
        AbiFuture::ok(AbiEnvelope::new(codec, payload))
    }

    OBS_RECORDS.lock().clear();
    let _perm_obs = spawn_portable_service_observer(
        &fctx1,
        None,
        AbiOwnedPtr::new(7u8),
        capture_obs_cb,
        None,
    )
    .unwrap();
    let json_only = CodecMask::from_codec(WireCodec::Json);
    let json_pub_id = match host_provide_service(
        ptr1,
        AbiProvideServiceRequest {
            name: AbiStr::from("stabby.obs.json"),
            native_lane: StabbyOption::None(),
            portable_lane: StabbyOption::Some(AbiPortableServiceLane {
                contract_fingerprint: StabbyOption::None(),
                codec_mask: json_only,
                state: AbiOwnedPtr::new(1u8),
                dispatch: echo_port_dispatch,
            }),
        },
    ) {
        AbiOutcome::Ok(id) => id,
        other => panic!("provide stabby.obs.json: {other:?}"),
    };
    let high_contract = default_portable_contract("stabby.obs.high").unwrap();
    let high_endpoint = cordis_core::service::portable_endpoint(|req| Box::pin(async move { Ok(req) }));
    let high_pub = fctx1
        .provide_multi_lane(
            ServiceName::from("stabby.obs.high".to_owned()),
            cordis_core::service::MultiLanePayload::new().with_portable(
                high_contract,
                cordis_core::event::WireCodecMask::from_bits(0x80),
                None,
                high_endpoint,
            ),
        )
        .unwrap();
    let _ = tokio::time::timeout(std::time::Duration::from_millis(250), async {
        loop {
            let done = {
                let recs = OBS_RECORDS.lock();
                recs.iter().any(|(n, _)| n == "stabby.obs.json")
                    && recs.iter().any(|(n, _)| n == "stabby.obs.high")
            };
            if done {
                break;
            }
            OBS_CAPTURED_NOTIFY.notified().await;
        }
    })
    .await;
    {
        let recs = OBS_RECORDS.lock();
        assert!(
            recs.iter()
                .any(|(n, m)| n == "stabby.obs.json" && *m == Some(json_only.bits())),
            "observer must preserve exact CodecMask::JSON without widening bits: {recs:?}"
        );
        assert!(
            recs.iter().any(|(n, m)| n == "stabby.obs.high" && m.is_none()),
            "observer must map unrecognised high wire-codec bit to None: {recs:?}"
        );
    }
    high_pub.remove().unwrap();
    assert!(matches!(host_unpublish_service(ptr1, json_pub_id), AbiOutcome::Ok(())));

    // Exact MAX_EVENT_PAYLOAD_BYTES (4 MiB) and MAX_PORTABLE_PAYLOAD_BYTES (16 MiB) boundaries.
    let mut exact_4m_vec = Vec::with_capacity(MAX_EVENT_PAYLOAD_BYTES);
    exact_4m_vec.push(b'"');
    exact_4m_vec.resize(MAX_EVENT_PAYLOAD_BYTES - 1, b'a');
    exact_4m_vec.push(b'"');
    assert_eq!(exact_4m_vec.len(), MAX_EVENT_PAYLOAD_BYTES);
    let exact_4m = AbiBytes::from_slice(&exact_4m_vec);

    let mut exact_16m_vec = Vec::with_capacity(MAX_PORTABLE_PAYLOAD_BYTES);
    exact_16m_vec.push(b'"');
    exact_16m_vec.resize(MAX_PORTABLE_PAYLOAD_BYTES - 1, b'b');
    exact_16m_vec.push(b'"');
    assert_eq!(exact_16m_vec.len(), MAX_PORTABLE_PAYLOAD_BYTES);
    let exact_16m = AbiBytes::from_vec(exact_16m_vec);

    extern "C" fn responder_echo_cb(
        _: *mut c_void,
        codec: WireCodec,
        payload: AbiBytes,
        _: AbiAroundNext,
    ) -> AbiFuture<StabbyOption<AbiEnvelope>> {
        AbiFuture::ok(StabbyOption::Some(AbiEnvelope::new(codec, payload)))
    }
    extern "C" fn around_bound_cb(
        _: *mut c_void,
        codec: WireCodec,
        payload: AbiBytes,
        next: AbiAroundNext,
    ) -> AbiFuture<StabbyOption<AbiEnvelope>> {
        let forwarded = if payload.as_slice() == b"\"expand\"" {
            AbiBytes::from_vec(vec![b'x'; MAX_EVENT_PAYLOAD_BYTES + 1])
        } else {
            payload
        };
        let fut = next.call(codec, forwarded);
        AbiFuture::new(async move {
            match fut.await {
                AbiOutcome::Ok(env) => AbiOutcome::Ok(StabbyOption::Some(env)),
                AbiOutcome::Err(e) => AbiOutcome::Err(e),
                AbiOutcome::Panicked(p) => AbiOutcome::Panicked(p),
            }
        })
    }
    extern "C" fn prefix_bound_cb(
        _: *mut c_void,
        _: AbiStr,
        codec: WireCodec,
        payload: AbiBytes,
        _: StabbyOption<u64>,
    ) -> AbiFuture<StabbyOption<AbiEnvelope>> {
        AbiFuture::ok(StabbyOption::Some(AbiEnvelope::new(codec, payload)))
    }

    let q_reg = match host_register_event_listener(
        ptr1,
        AbiStr::from("stabby.bound4m.q"),
        c_abi_v1::ROLE_RESPONDER,
        0,
        json_only,
        AbiOwnedPtr::null(),
        responder_echo_cb,
    ) {
        AbiOutcome::Ok(id) => id,
        other => panic!("register responder: {other:?}"),
    };
    let q_out = host_query_event(
        ptr1,
        AbiStr::from("stabby.bound4m.q"),
        StabbyOption::None(),
        WireCodec::Json,
        exact_4m.clone(),
        StabbyOption::None(),
    )
    .await;
    match q_out {
        AbiOutcome::Ok(opt) => {
            let env = Option::<AbiEnvelope>::from(opt).expect("Some 4 MiB reply");
            assert_eq!(env.payload.len(), MAX_EVENT_PAYLOAD_BYTES);
        }
        other => panic!("exact 4 MiB query failed: {other:?}"),
    }
    let _ = host_unregister_event(ptr1, q_reg);

    let ar_reg = match host_register_event_listener(
        ptr1,
        AbiStr::from("stabby.bound4m.ar"),
        c_abi_v1::ROLE_AROUND,
        0,
        json_only,
        AbiOwnedPtr::null(),
        around_bound_cb,
    ) {
        AbiOutcome::Ok(id) => id,
        other => panic!("register around: {other:?}"),
    };
    let wf_ok = host_waterfall_event(
        ptr1,
        AbiStr::from("stabby.bound4m.ar"),
        StabbyOption::None(),
        WireCodec::Json,
        exact_4m.clone(),
        StabbyOption::None(),
    )
    .await;
    match wf_ok {
        AbiOutcome::Ok(env) => assert_eq!(env.payload.len(), MAX_EVENT_PAYLOAD_BYTES),
        other => panic!("exact 4 MiB around waterfall failed: {other:?}"),
    }
    let wf_over = host_waterfall_event(
        ptr1,
        AbiStr::from("stabby.bound4m.ar"),
        StabbyOption::None(),
        WireCodec::Json,
        AbiBytes::from_slice(b"\"expand\""),
        StabbyOption::None(),
    )
    .await;
    assert!(matches!(wf_over, AbiOutcome::Err(_)));
    let _ = host_unregister_event(ptr1, ar_reg);

    let rt_nb = RuntimeNativeBridge::new(Arc::clone(&bridge1.native_abi_table));
    let svc16_id = match host_provide_service(
        ptr1,
        AbiProvideServiceRequest {
            name: AbiStr::from("stabby.bound16m.svc"),
            native_lane: StabbyOption::None(),
            portable_lane: StabbyOption::Some(AbiPortableServiceLane {
                contract_fingerprint: StabbyOption::None(),
                codec_mask: json_only,
                state: AbiOwnedPtr::new(1u8),
                dispatch: echo_port_dispatch,
            }),
        },
    ) {
        AbiOutcome::Ok(id) => id,
        other => panic!("provide 16m svc: {other:?}"),
    };
    let call16 = rt_nb
        .call_portable(
            &root,
            CallPortableRequest {
                name: "stabby.bound16m.svc",
                method: "echo",
                codec: WireCodec::Json,
                payload: exact_16m,
                contract_fingerprint: None,
            },
        )
        .await;
    match call16 {
        AbiOutcome::Ok(env) => assert_eq!(env.payload.len(), MAX_PORTABLE_PAYLOAD_BYTES),
        other => panic!("exact 16 MiB call_portable failed: {other:?}"),
    }
    let _ = host_unpublish_service(ptr1, svc16_id);

    let nb_pfx_id = rt_nb
        .on_wire_prefix(
            &root,
            RegisterWirePrefixRequest {
                prefix: "nb.bound4m.",
                flags: 0,
                codec_mask: json_only,
                state: AbiOwnedPtr::null(),
                callback: prefix_bound_cb,
            },
        )
        .expect("rt_nb on_wire_prefix");
    assert!(matches!(
        rt_nb
            .emit_event(
                &root,
                "nb.bound4m.ev",
                Routing::Unscoped,
                WireCodec::Json,
                exact_4m.clone(),
                None,
            )
            .await,
        AbiOutcome::Ok(())
    ));
    match rt_nb
        .waterfall_event(
            &root,
            "nb.bound4m.ev",
            Routing::Unscoped,
            WireCodec::Json,
            exact_4m.clone(),
            None,
        )
        .await
    {
        AbiOutcome::Ok(env) => assert_eq!(env.payload.len(), MAX_EVENT_PAYLOAD_BYTES),
        other => panic!("rt_nb exact 4 MiB waterfall failed: {other:?}"),
    }
    rt_nb.unregister_event(&root, nb_pfx_id).unwrap();

    let ffi_pfx_id = match host_on_wire_prefix(
        ptr1,
        AbiStr::from("ffi.bound4m."),
        0,
        json_only,
        AbiOwnedPtr::null(),
        prefix_bound_cb,
    ) {
        AbiOutcome::Ok(id) => id,
        other => panic!("host_on_wire_prefix: {other:?}"),
    };
    match rt_nb
        .waterfall_event(
            &root,
            "ffi.bound4m.ev",
            Routing::Unscoped,
            WireCodec::Json,
            exact_4m,
            None,
        )
        .await
    {
        AbiOutcome::Ok(env) => assert_eq!(env.payload.len(), MAX_EVENT_PAYLOAD_BYTES),
        other => panic!("ffi_pfx exact 4 MiB waterfall failed: {other:?}"),
    }
    let _ = host_unregister_event(ptr1, ffi_pfx_id);

    // 3. StabbyGenerationState::drain_all, GenerationHandleTable::clear, and PortableObserverRecord::retire.
    let _drain_pub = match host_provide_service(
        ptr1,
        AbiProvideServiceRequest {
            name: AbiStr::from("stabby.drain.svc"),
            native_lane: StabbyOption::None(),
            portable_lane: StabbyOption::Some(AbiPortableServiceLane {
                contract_fingerprint: StabbyOption::None(),
                codec_mask: json_only,
                state: AbiOwnedPtr::new(1u8),
                dispatch: echo_port_dispatch,
            }),
        },
    ) {
        AbiOutcome::Ok(id) => id,
        other => panic!("provide drain svc: {other:?}"),
    };
    let _drain_ev = match host_register_event_listener(
        ptr1,
        AbiStr::from("stabby.drain.ev"),
        c_abi_v1::ROLE_OBSERVER,
        0,
        json_only,
        AbiOwnedPtr::null(),
        responder_echo_cb,
    ) {
        AbiOutcome::Ok(id) => id,
        other => panic!("register drain ev: {other:?}"),
    };
    let drain_obs_id = match host_observe_portable_services(
        ptr1,
        AbiOwnedPtr::new(99u8),
        capture_obs_cb,
    ) {
        AbiOutcome::Ok(id) => id,
        other => panic!("observe drain: {other:?}"),
    };
    let drain_obs_rec = Arc::clone(
        bridge1
            .generation_state
            .portable_observers
            .lock()
            .get(&drain_obs_id)
            .unwrap(),
    );
    let drain_sid = match host_scope(ptr1) {
        AbiOutcome::Ok(id) => id,
        other => panic!("drain scope: {other:?}"),
    };
    let drain_rid = match host_new_service_realm(ptr1) {
        AbiOutcome::Ok(id) => id,
        other => panic!("drain realm: {other:?}"),
    };
    assert!(
        collect_visible_portable_services(&fctx1, None)
            .unwrap()
            .iter()
            .any(|e| e.name.as_str() == "stabby.drain.svc")
    );
    let drain_failures = bridge1.generation_state.drain_all();
    assert!(drain_failures.is_empty());
    assert!(
        !collect_visible_portable_services(&fctx1, None)
            .unwrap()
            .iter()
            .any(|e| e.name.as_str() == "stabby.drain.svc"),
        "drain_all must unpublish retained multi-lane services"
    );
    assert!(bridge1.generation_state.handles.get_scope(drain_sid).is_none());
    assert!(bridge1.generation_state.handles.get_realm(drain_rid).is_none());
    assert!(!drain_obs_rec.active.load(Ordering::Acquire));
    assert!(drain_obs_rec.state.lock().is_none());

    drop(bridge2);
    drop(bridge1);
    h1.dispose().await.unwrap();
}
}
