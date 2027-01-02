use super::*;

fn write_core_wasm_echo(dir: &Path, trap: bool) -> PathBuf {
    let body = if trap {
        "unreachable"
    } else {
        r#"
        (local $st i32)
        (local.set $st
          (call $host_call (i32.const 1) (i32.const 1024) (i32.const 52) (i32.const 512) (i32.const 516)))
        (if (i32.ne (local.get $st) (i32.const 0)) (then (return (local.get $st))))
        (local.set $st
          (call $host_call (i32.const 2) (i32.const 1152) (i32.const 69) (i32.const 512) (i32.const 516)))
        (if (i32.ne (local.get $st) (i32.const 0)) (then (return (local.get $st))))
        (call $host_call (i32.const 3) (i32.const 1280) (i32.const 50) (i32.const 512) (i32.const 516))
        "#
    };
    let wat = format!(
        r#"
(module
  (import "cordis" "cordis_host_call" (func $host_call (param i32 i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 2)
  (global $bump (mut i32) (i32.const 4096))
  (data (i32.const 1024) "{{\"service\":\"corewasm.echo\",\"codecs\":[\"cbor\",\"json\"]}}")
  (data (i32.const 1152) "{{\"service\":\"rust.host.math\",\"method\":\"add\",\"payload\":{{\"a\":20,\"b\":22}}}}")
  (data (i32.const 1280) "{{\"event\":\"corewasm.started\",\"payload\":{{\"ok\":true}}}}")
  (func (export "cordis_alloc") (param $len i32) (result i32)
    (local $ptr i32)
    (local.set $ptr (global.get $bump))
    (global.set $bump (i32.add (global.get $bump) (i32.add (local.get $len) (i32.const 16))))
    (local.get $ptr))
  (func (export "cordis_free") (param i32 i32) nop)
  (func (export "cordis_service_dispatch")
    (param i32 i32 i32) (param $req_ptr i32) (param $req_len i32)
    (param $out_ptr_ptr i32) (param $out_len_ptr i32) (result i32)
    (local $dst i32) (local $i i32)
    (local.set $dst (call 1 (local.get $req_len)))
    (block $done
      (loop $copy
        (br_if $done (i32.ge_u (local.get $i) (local.get $req_len)))
        (i32.store8 (i32.add (local.get $dst) (local.get $i))
                    (i32.load8_u (i32.add (local.get $req_ptr) (local.get $i))))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $copy)))
    (i32.store (local.get $out_ptr_ptr) (local.get $dst))
    (i32.store (local.get $out_len_ptr) (local.get $req_len))
    (i32.const 0))
  (func (export "cordis_plugin_entry") (param i32 i32) (result i32)
    {body})
)
"#
    );
    let wasm = wat::parse_str(&wat).expect("parse core wasm");
    let path = dir.join(if trap {
        "trap_core.wasm"
    } else {
        "echo_core.wasm"
    });
    std::fs::write(&path, wasm).unwrap();
    path
}

fn entry(key: &str, config: serde_json::Value) -> PluginEntry {
    let mut e = PluginEntry::new(config);
    e.key = Some(key.to_owned());
    e
}

cordis_test! {
    async fn unified_plan_routes_all_artifact_lanes_and_drains_cleanly() {
        let dir = tempfile::TempDir::new().expect("create tempdir");
        let stabby_so = ensure_stabby_lifecycle_so();
        let c_so = compile_c_echo_so(dir.path());
        let core_wasm = write_core_wasm_echo(dir.path(), false);
        let wasm_comp_path = dir.path().join("marker_component.wasm");
        std::fs::write(&wasm_comp_path, wat::parse_str("(component)").unwrap()).unwrap();
        let js_path = dir.path().join("js_echo.mjs");
        std::fs::write(&js_path, "export const name = 'js.echo';\n").unwrap();
        // 1. Verify automatic artifact detection across all 5 filesystem kinds
        assert_eq!(
            detect_artifact_kind(stabby_so).unwrap(),
            ArtifactKind::NativeCdylib
        );
        assert_eq!(
            detect_artifact_kind(&c_so).unwrap(),
            ArtifactKind::NativeCdylib
        );
        assert_eq!(
            detect_artifact_kind(&core_wasm).unwrap(),
            ArtifactKind::CoreWasmModule
        );
        assert_eq!(
            detect_artifact_kind(&wasm_comp_path).unwrap(),
            ArtifactKind::WasmComponent
        );
        assert_eq!(
            detect_artifact_kind(&js_path).unwrap(),
            ArtifactKind::JsPackage
        );
        // 2. Wire one UnifiedArtifactResolver with Standard permission preset
        let perm_cfg = cordis_loader::permissions_host::HostPermissionsConfig::from_toml_str(
            "[permissions]\npreset = \"standard\"\n",
        )
        .expect("parse standard permission config");
        let perm_store = Arc::new(parking_lot::RwLock::new(
            cordis_loader::permissions_host::HostPermissionStore::open(
                dir.path().join("cordis.permissions.lock.json"),
                perm_cfg,
            )
            .expect("open standard permission store"),
        ));
        let resolver = UnifiedArtifactResolver::new()
            .expect("init resolver")
            .with_permission_store(perm_store, dir.path().join("containers"));
        let wasm_backend = cordis_backend_wasm::WasmBackend::new().expect("init WasmBackend");
        let native_backend = cordis_backend_native::NativeBackend::new()
            .with_native_abi_table(Arc::clone(resolver.native_abi_table()))
            .with_stabby_unload_policy(NativeUnloadPolicy::RetainMapping)
            .with_c_abi_unload_policy(NativeUnloadPolicy::UnloadOnDrop);
        resolver.register_backend(wasm_backend.clone());
        resolver.register_backend(native_backend.clone());
        let math_calls = Arc::new(AtomicUsize::new(0));
        let math_calls_c = Arc::clone(&math_calls);
        resolver.register_static("static.math", move |_| {
            let plugin = ForeignPlugin::new(
                "static.math",
                Arc::new(RustMathExec {
                    calls: Arc::clone(&math_calls_c),
                }),
            );
            let input = plugin.prepare(())?;
            Ok::<_, Infallible>(PreparedPlugin::from_input(plugin, input))
        });
        let static_echo_calls = Arc::new(AtomicUsize::new(0));
        let static_echo_c = Arc::clone(&static_echo_calls);
        resolver.register_static("static.echo", move |_| {
            let plugin = ForeignPlugin::new(
                "static.echo",
                Arc::new(EchoProviderExec {
                    service: "static.echo".to_owned(),
                    calls: Arc::clone(&static_echo_c),
                }),
            );
            let input = plugin.prepare(())?;
            Ok::<_, Infallible>(PreparedPlugin::from_input(plugin, input))
        });
        let js_echo_calls = Arc::new(AtomicUsize::new(0));
        let js_echo_c = Arc::clone(&js_echo_calls);
        resolver.register_js_handler(move |path, _| {
            assert!(path.extension().and_then(|e| e.to_str()) == Some("mjs"));
            let plugin = ForeignPlugin::new(
                "js.echo",
                Arc::new(EchoProviderExec {
                    service: "js.echo".to_owned(),
                    calls: Arc::clone(&js_echo_c),
                }),
            );
            let input = plugin.prepare(())?;
            Ok::<_, Infallible>(PreparedPlugin::from_input(plugin, input))
        });
        resolver.register_artifact_path("stabby.lifecycle", stabby_so);
        resolver.register_artifact_path("c.echo", &c_so);
        resolver.register_artifact_path("core.wasm.echo", &core_wasm);
        resolver.register_artifact_path("js.echo", &js_path);
        // 3. Build ONE declarative LoadPlan covering Static, Stabby .so, C .so, Core Wasm, JS
        let mut builder = LoadPlanBuilder::new();
        builder
            .add_plugin(None, entry("static.math", serde_json::Value::Null))
            .unwrap();
        builder
            .add_plugin(None, entry("static.echo", serde_json::Value::Null))
            .unwrap();
        let stabby_log = dir.path().join("stabby_lifecycle.log");
        builder
            .add_plugin(
                None,
                entry(
                    "stabby.lifecycle",
                    serde_json::json!({ "label": "matrix", "log_path": stabby_log.to_string_lossy() }),
                ),
            )
            .unwrap();
        builder
            .add_plugin(None, entry("c.echo", serde_json::Value::Null))
            .unwrap();
        builder
            .add_plugin(None, entry("core.wasm.echo", serde_json::Value::Null))
            .unwrap();
        builder
            .add_plugin(None, entry("js.echo", serde_json::Value::Null))
            .unwrap();
        let plan = builder.finish().unwrap();
        let root = Context::new();
        let observed_events = Arc::new(Mutex::new(Vec::<String>::new()));
        let obs_c = Arc::clone(&observed_events);
        let obs_reg = root
            .on_wire_prefix_with(
                "",
                cordis_core::event::WireCodecMask::ALL,
                move |_, name, _| {
                    let obs_c = Arc::clone(&obs_c);
                    let name = name.to_owned();
                    async move {
                        obs_c.lock().push(name);
                        Ok::<Option<cordis_core::event::OpaqueWirePayload>, Infallible>(None)
                    }
                },
                cordis_core::event::ListenerOptions::default().global(),
            )
            .expect("register wire event observer");
        let outcome = plan.load_with_backends(&root, &resolver).await;
        assert_eq!(outcome.entries().len(), 6);
        for row in outcome.entries() {
            match row {
                EntryOutcome::Spawned { fiber_handle, .. } => {
                    assert_eq!(fiber_handle.state(), FiberState::Active)
                }
                other => panic!("expected Spawned, got {other:?}"),
            }
        }
        // C `.so` and Core Wasm both called `rust.host.math` during activation
        assert_eq!(math_calls.load(Ordering::SeqCst), 2);
        // Both C `.so` and Core Wasm emitted bridged events
        {
            let evs = observed_events.lock();
            assert!(evs.iter().any(|e| e == "matrix.c.started"));
            assert!(evs.iter().any(|e| e == "corewasm.started"));
        }
        // 4. Cross-lane Service conformance matrix (CBOR + JSON across every lane)
        for svc in ["static.echo", "c.echo", "corewasm.echo", "js.echo"] {
            let mut cbor_req = Vec::new();
            ciborium::into_writer(&serde_json::json!({"target": svc}), &mut cbor_req).unwrap();
            let resp = call_portable_service(
                &root,
                svc,
                CodecSet::polyglot_default(),
                CodecId::Cbor,
                cbor_req.clone(),
            )
            .await;
            assert_eq!(resp.codec, CodecId::Cbor);
            assert_eq!(resp.payload, cbor_req);
            let json_req = format!(r#"{{"target":"{svc}"}}"#).into_bytes();
            let resp_json = call_portable_service(
                &root,
                svc,
                CodecSet::new(vec![CodecId::Json]),
                CodecId::Json,
                json_req.clone(),
            )
            .await;
            assert_eq!(resp_json.codec, CodecId::Json);
            assert_eq!(resp_json.payload, json_req);
        }
        assert_eq!(static_echo_calls.load(Ordering::SeqCst), 2);
        assert_eq!(js_echo_calls.load(Ordering::SeqCst), 2);
        // 5. Full teardown -> zero leaked Stores, C instances, Fibers, or services
        drop(obs_reg);
        let _receipt = outcome.shutdown().await;
        assert_eq!(
            wasm_backend.executor().live_store_count()
                + native_backend.c_abi_executor().live_instance_count(),
            0
        );
        let snap = root.runtime_snapshot();
        assert!(
            snap.fibers()
                .iter()
                .all(|f| f.state() != FiberState::Active || f.name() == "root"),
            "expected no live plugin fibers after shutdown"
        );
        assert_eq!(snap.services().len(), 0);
        // Verify stabby lifecycle plugin actually executed and recorded its log entry.
        let stabby_log_text =
            std::fs::read_to_string(&stabby_log).expect("stabby lifecycle log must be written");
        assert!(
            stabby_log_text.contains("matrix"),
            "expected stabby lifecycle log to contain 'matrix', got: {stabby_log_text}"
        );
    }
}

cordis_test! {
    async fn pending_convergence_realm_isolation_and_failure_rollback() {
        let dir = tempfile::TempDir::new().expect("create tempdir");
        let trap_wasm = write_core_wasm_echo(dir.path(), true);
        let resolver = UnifiedArtifactResolver::new().expect("init resolver");
        let wasm_backend = cordis_backend_wasm::WasmBackend::new().expect("init WasmBackend");
        let native_backend = cordis_backend_native::NativeBackend::new()
            .with_native_abi_table(Arc::clone(resolver.native_abi_table()));
        resolver.register_backend(wasm_backend.clone());
        resolver.register_backend(native_backend.clone());
        resolver.register_artifact_path("bad.trap.wasm", &trap_wasm);
        let calls_a = Arc::new(AtomicUsize::new(0));
        let calls_b = Arc::new(AtomicUsize::new(0));
        let ca = Arc::clone(&calls_a);
        let cb = Arc::clone(&calls_b);
        resolver.register_static("realm.provider.a", move |_| {
            let plugin = ForeignPlugin::new(
                "realm.provider.a",
                Arc::new(EchoProviderExec {
                    service: "shared.slot".to_owned(),
                    calls: Arc::clone(&ca),
                }),
            );
            let input = plugin.prepare(())?;
            Ok::<_, Infallible>(PreparedPlugin::from_input(plugin, input))
        });
        resolver.register_static("realm.provider.b", move |_| {
            let plugin = ForeignPlugin::new(
                "realm.provider.b",
                Arc::new(EchoProviderExec {
                    service: "shared.slot".to_owned(),
                    calls: Arc::clone(&cb),
                }),
            );
            let input = plugin.prepare(())?;
            Ok::<_, Infallible>(PreparedPlugin::from_input(plugin, input))
        });

        // Consumer waiting on `late.svc` via declarative `inject`
        struct WaitPlugin;
        impl Plugin for WaitPlugin {
            type Config = ();
            type Input = ();
            type PrepareError = Infallible;
            type ApplyError = Infallible;
            fn prepare(&self, (): ()) -> Result<(), Infallible> {
                Ok(())
            }
            async fn apply(&self, _: Context, _: &()) -> Result<(), Infallible> {
                Ok(())
            }
        }
        resolver.register_static("pending.consumer", |req| {
            let mut spec = cordis_core::InjectSpec::none();
            for dep in req.inject() {
                if let InjectEntry::Required(name) = dep {
                    spec = spec.require(name.clone());
                }
            }
            Ok::<_, Infallible>(PreparedPlugin::from_input(WaitPlugin, ()).with_inject_overlay(spec))
        });

        // Two isolated providers for the same service name `shared.slot` + one pending consumer + one trapping wasm
        let mut e_a = entry("realm.provider.a", serde_json::Value::Null);
        e_a.isolate.push(IsolateEntry {
            service: "shared.slot".to_owned(),
            policy: RealmPolicy::Private,
        });
        let mut e_b = entry("realm.provider.b", serde_json::Value::Null);
        e_b.isolate.push(IsolateEntry {
            service: "shared.slot".to_owned(),
            policy: RealmPolicy::Private,
        });
        let mut e_wait = entry("pending.consumer", serde_json::Value::Null);
        e_wait
            .inject
            .push(InjectEntry::Required("late.svc".to_owned()));

        let mut builder = LoadPlanBuilder::new();
        builder.add_plugin(None, e_a).unwrap();
        builder.add_plugin(None, e_b).unwrap();
        builder.add_plugin(None, e_wait).unwrap();
        builder
            .add_plugin(None, entry("bad.trap.wasm", serde_json::Value::Null))
            .unwrap();
        let plan = builder.finish().unwrap();

        let root = Context::new();
        let outcome = plan.load_with_backends(&root, &resolver).await;
        let entries = outcome.entries();

        // Isolated realm providers both succeed without colliding
        assert!(matches!(
            &entries[0],
            EntryOutcome::Spawned { fiber_handle, .. } if fiber_handle.state() == FiberState::Active
        ));
        assert!(matches!(
            &entries[1],
            EntryOutcome::Spawned { fiber_handle, .. } if fiber_handle.state() == FiberState::Active
        ));
        // Pending consumer waits for `late.svc`
        let wait_handle = match &entries[2] {
            EntryOutcome::Spawned { fiber_handle, .. } => {
                assert_eq!(fiber_handle.state(), FiberState::Pending);
                fiber_handle.clone()
            }
            other => panic!("expected Spawned(Pending), got {other:?}"),
        };
        // Trapping wasm fails cleanly without poisoning other entries or leaking Stores
        assert!(matches!(&entries[3], EntryOutcome::Failed { .. }));
        assert_eq!(
            wasm_backend.executor().live_store_count()
                + native_backend.c_abi_executor().live_instance_count(),
            0
        );

        // Providing `late.svc` converges the Pending consumer to Active!
        let late_provider = ForeignPlugin::new(
            "late.provider",
            Arc::new(EchoProviderExec {
                service: "late.svc".to_owned(),
                calls: Arc::new(AtomicUsize::new(0)),
            }),
        );
        let late_input = late_provider.prepare(()).unwrap();
        let late_handle = root
            .spawn(PreparedPlugin::from_input(late_provider, late_input))
            .await
            .expect("spawn late.svc");
        let deadline = Instant::now() + Duration::from_secs(2);
        while wait_handle.state() != FiberState::Active {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for pending consumer to converge to Active"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(wait_handle.state(), FiberState::Active);

        // Full teardown -> zero leaks
        late_handle.dispose().await.unwrap();
        let _ = outcome.shutdown().await;
        assert_eq!(
            wasm_backend.executor().live_store_count()
                + native_backend.c_abi_executor().live_instance_count(),
            0
        );
        let snap = root.runtime_snapshot();
        assert!(
            snap.fibers()
                .iter()
                .all(|f| f.state() != FiberState::Active || f.name() == "root"),
            "expected no live plugin fibers after shutdown"
        );
        assert_eq!(snap.services().len(), 0);
    }
}
