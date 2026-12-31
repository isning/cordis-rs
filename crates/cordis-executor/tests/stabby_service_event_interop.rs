//! Cross-boundary integration tests for Stabby v4 native interop:
//! - Identical unmodified Rust plugins compiled as static Fibers and `stabby`
//!   `cdylib` `.so` artifacts
//! - Zero-serialization borrowed `&str` / `&[u8]` and `#[cordis_data]` structs +
//!   `#[repr(C, u8)]` enums across static ↔ `.so` and `.so` ↔ `.so`
//! - Scoped Events (`Observer`, `Responder`, `Mapper`, `Around`) and
//!   `ServiceRealm` isolation across static and `cdylib` Fibers.

#[path = "../../../tests/support/harness.rs"]
mod harness;
use harness::cordis_test;

use std::env::consts::{DLL_PREFIX, DLL_SUFFIX};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, OnceLock};

use cordis_core::{Context as CoreContext, FiberState};
use cordis_executor::{StabbyExecutor, StabbyLoadOptions, install_native_bridge};
use cordis_plugin_sdk::prelude::*;
use serde_json::json;
use stabby_interop_contract::{
    ConsumerCfg, ConsumerReport, ProviderCfg, run_consumer, run_provider,
};

#[cordis_plugin(name = "interop.static.provider")]
async fn static_provider(ctx: Context, cfg: ProviderCfg) -> PluginResult {
    run_provider(ctx, cfg).await
}

#[cordis_plugin(name = "interop.static.consumer", inject = ["sdk.interop.calc"])]
async fn static_consumer(ctx: Context, cfg: ConsumerCfg) -> PluginResult {
    run_consumer(ctx, cfg).await
}

#[cordis_plugin(name = "interop.static.portable_probe", inject = ["sdk.interop.calc"])]
async fn static_portable_probe(sdk_static: Context) -> PluginResult {
    use cordis_plugin_abi::stabby_v1::{AbiBytes, CodecMask, WireCodec};
    let mask = sdk_static.portable_service_codec_mask("sdk.interop.calc");
    assert!(mask.contains(WireCodec::Json));
    assert_eq!(
        sdk_static.portable_service_codec_mask("sdk.interop.missing"),
        CodecMask::EMPTY
    );
    let (resp_codec, resp_bytes) = sdk_static
        .call_dynamic_portable(
            "sdk.interop.calc",
            "tag",
            WireCodec::Json,
            AbiBytes::from_slice(b"null"),
        )
        .await
        .expect("call_dynamic_portable tag");
    assert_eq!(resp_codec, WireCodec::Json);
    let resp_json: serde_json::Value = serde_json::from_slice(resp_bytes.as_slice()).unwrap();
    assert_eq!(
        resp_json
            .as_str()
            .or_else(|| resp_json.get("Ok").and_then(serde_json::Value::as_str)),
        Some("sdk-bridged"),
        "{resp_json}"
    );
    assert!(
        sdk_static
            .call_dynamic_portable(
                "sdk.interop.missing",
                "tag",
                WireCodec::Json,
                AbiBytes::from_slice(b"null"),
            )
            .await
            .is_err()
    );

    sdk_static
        .emit_portable(
            "sdk.interop.notify",
            Routing::Unscoped,
            &stabby_interop_contract::InteropMsg {
                text: "via-portable".to_owned(),
            },
            CodecMask::from_codec(WireCodec::Json),
        )
        .await
        .expect("emit_portable on static");
    let q_out: QueryOutcome<String> = sdk_static
        .query_portable(
            "sdk.interop.query",
            Routing::Unscoped,
            &stabby_interop_contract::InteropMsg {
                text: "ping:q-portable".to_owned(),
            },
            CodecMask::from_codec(WireCodec::Json),
        )
        .await
        .expect("query_portable on static");
    assert_eq!(
        q_out,
        QueryOutcome::Answer("pong:sdk-bridged:ping:q-portable".to_owned())
    );
    let wf_out: String = sdk_static
        .waterfall_portable::<String>(
            "sdk.interop.pipeline",
            Routing::Unscoped,
            &"wf".to_owned(),
            CodecMask::from_codec(WireCodec::Json),
        )
        .await
        .expect("waterfall_portable on static");
    assert_eq!(wf_out, "around<sdk-bridged>([map:sdk-bridged]wf)");

    // Exercise dynamic portable service publication, disallowed codec rejection,
    // once-listener eviction, prefix query, query Miss, and service realm allocation.
    assert!(
        sdk_static
            .provide_dynamic_portable(
                "sdk.dyn.empty",
                CodecMask::EMPTY,
                |_, _, b| async move { Ok(b) }
            )
            .is_err()
    );
    let dyn_svc = sdk_static
        .provide_dynamic_portable(
            "sdk.dyn.echo",
            CodecMask::from_codec(WireCodec::Json),
            |method, _codec, payload| async move {
                if method == "fail" {
                    return Err(PluginError::with_status(
                        cordis_plugin_abi::v1::AbiStatusCode::InvalidArg,
                        "forced fail",
                    ));
                }
                Ok(payload)
            },
        )
        .expect("provide_dynamic_portable");
    let (_, echoed) = sdk_static
        .call_dynamic_portable(
            "sdk.dyn.echo",
            "ping",
            WireCodec::Json,
            AbiBytes::from_slice(b"{\"k\":7}"),
        )
        .await
        .expect("call dynamic echo");
    assert_eq!(echoed.as_slice(), b"{\"k\":7}");
    assert!(
        sdk_static
            .call_dynamic_portable(
                "sdk.dyn.echo",
                "ping",
                WireCodec::Cbor,
                AbiBytes::from_slice(b"\xa0"),
            )
            .await
            .is_err()
    );
    assert!(
        sdk_static
            .call_dynamic_portable(
                "sdk.dyn.echo",
                "fail",
                WireCodec::Json,
                AbiBytes::from_slice(b"null"),
            )
            .await
            .is_err()
    );
    dyn_svc.remove().expect("remove dynamic portable service");

    let once_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let once_hits_cb = Arc::clone(&once_hits);
    let _once_sub = sdk_static
        .on_portable_with::<String, _, _>(
            "sdk.once.ping",
            CodecMask::from_codec(WireCodec::Json),
            cordis_plugin_sdk::event::ListenerOptions::default().once(),
            move |_msg| {
                let c = Arc::clone(&once_hits_cb);
                async move {
                    c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Ok(())
                }
            },
        )
        .expect("register once listener");
    sdk_static
        .emit_portable(
            "sdk.once.ping",
            Routing::Unscoped,
            &"first".to_owned(),
            CodecMask::from_codec(WireCodec::Json),
        )
        .await
        .expect("emit first once event");
    assert_eq!(once_hits.load(std::sync::atomic::Ordering::SeqCst), 1);

    let pref_sub = sdk_static
        .on_wire_prefix_query(
            "sdk.pref.",
            CodecMask::from_codec(WireCodec::Json),
            cordis_plugin_sdk::event::ListenerOptions::default(),
            |evt, codec, _bytes, _origin| async move {
                let out = serde_json::to_vec(&format!("pref:{evt}")).unwrap();
                Ok(Some((codec, AbiBytes::from_slice(&out))))
            },
        )
        .expect("register prefix query");
    let pref_ans: QueryOutcome<String> = sdk_static
        .query_portable(
            "sdk.pref.demo",
            Routing::Unscoped,
            &"arg".to_owned(),
            CodecMask::from_codec(WireCodec::Json),
        )
        .await
        .expect("query prefix");
    assert_eq!(
        pref_ans,
        QueryOutcome::Answer("pref:sdk.pref.demo".to_owned())
    );
    pref_sub.unsubscribe().expect("unsubscribe prefix");

    let miss_ans: QueryOutcome<String> = sdk_static
        .query_portable(
            "sdk.pref.demo",
            Routing::Unscoped,
            &"arg".to_owned(),
            CodecMask::from_codec(WireCodec::Json),
        )
        .await
        .expect("query miss after unsubscribe");
    assert_eq!(miss_ans, QueryOutcome::Miss);
    let _realm = sdk_static.new_service_realm().expect("new_service_realm");
    Ok(())
}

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

fn standard_test_authority(plugin_id: &str) -> std::sync::Arc<cordis_permissions::PluginAuthority> {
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
    std::sync::Arc::new(cordis_permissions::PluginAuthority::from_grant(grant))
}

fn provider_so_path() -> PathBuf {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| build_fixture("stabby-provider-fixture", "stabby_provider_fixture"))
        .clone()
}

fn consumer_so_path() -> PathBuf {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| build_fixture("stabby-consumer-fixture", "stabby_consumer_fixture"))
        .clone()
}

fn read_report(path: &Path) -> ConsumerReport {
    let raw = std::fs::read_to_string(path).expect("consumer report file must exist");
    serde_json::from_str(&raw).expect("valid ConsumerReport JSON")
}

fn read_lines(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

cordis_test!(
    timeout_ms = 180_000,
    async fn static_and_stabby_cdylib_bidirectional_interop_services_and_events() {
        let provider_exec = Arc::new(
            StabbyExecutor::load(provider_so_path(), StabbyLoadOptions::new())
                .expect("load provider cdylib")
                .with_authority(standard_test_authority("stabby.provider")),
        );
        let consumer_exec = Arc::new(
            StabbyExecutor::load(consumer_so_path(), StabbyLoadOptions::new())
                .expect("load consumer cdylib")
                .with_authority(standard_test_authority("stabby.consumer")),
        );

        // --- Direction A: .so provider -> static consumer ---
        {
            let root = CoreContext::new();
            let _bridge = install_native_bridge(&root).expect("install native bridge");
            let temp_dir = tempfile::tempdir().expect("create temp dir");
            let log_path = temp_dir.path().join("dir_a_obs.log");
            let report_path = temp_dir.path().join("dir_a_report.json");

            let provider = root
                .spawn(
                    provider_exec
                        .prepare_plugin(json!({
                            "tag": "so-v1",
                            "log_path": log_path.to_string_lossy(),
                            "global_events": false
                        }))
                        .expect("prepare .so provider"),
                )
                .await
                .expect("spawn .so provider");
            assert_eq!(provider.ready().await.unwrap(), FiberState::Active);

            let consumer = root
                .spawn(
                    static_consumer
                        .prepare_plugin(ConsumerCfg {
                            report_path: report_path.to_string_lossy().into_owned(),
                            scoped_events: false,
                        })
                        .expect("prepare static consumer"),
                )
                .await
                .expect("spawn static consumer");
            assert_eq!(consumer.ready().await.unwrap(), FiberState::Active);

            let report = read_report(&report_path);
            assert_eq!(
                report,
                ConsumerReport {
                    tag: "so-v1".to_owned(),
                    borrowed_len: 604, // "cordis".len() * 100 + 4 bytes (zero-copy)
                    sum: 7,
                    scaled: 100,
                    query_answer: Some("pong:so-v1:ping:42".to_owned()),
                    pipeline_output: "around<so-v1>([map:so-v1]body)".to_owned(),
                }
            );
            assert_eq!(read_lines(&log_path), vec!["obs:so-v1:hello".to_owned()]);

            consumer.dispose().await.unwrap();
            provider.dispose().await.unwrap();
        }

        // --- Direction B: static provider -> .so consumer ---
        {
            let root = CoreContext::new();
            let _bridge = install_native_bridge(&root).expect("install native bridge");
            let temp_dir = tempfile::tempdir().expect("create temp dir");
            let log_path = temp_dir.path().join("dir_b_obs.log");
            let report_path = temp_dir.path().join("dir_b_report.json");

            let provider = root
                .spawn(
                    static_provider
                        .prepare_plugin(ProviderCfg {
                            tag: "static-v1".to_owned(),
                            log_path: Some(log_path.to_string_lossy().into_owned()),
                            global_events: false,
                        })
                        .expect("prepare static provider"),
                )
                .await
                .expect("spawn static provider");
            assert_eq!(provider.ready().await.unwrap(), FiberState::Active);

            let consumer = root
                .spawn(
                    consumer_exec
                        .prepare_plugin(json!({
                            "report_path": report_path.to_string_lossy(),
                            "scoped_events": false
                        }))
                        .expect("prepare .so consumer"),
                )
                .await
                .expect("spawn .so consumer");
            assert_eq!(consumer.ready().await.unwrap(), FiberState::Active);

            let report = read_report(&report_path);
            assert_eq!(
                report,
                ConsumerReport {
                    tag: "static-v1".to_owned(),
                    borrowed_len: 604,
                    sum: 7,
                    scaled: 100,
                    query_answer: Some("pong:static-v1:ping:42".to_owned()),
                    pipeline_output: "around<static-v1>([map:static-v1]body)".to_owned(),
                }
            );
            assert_eq!(
                read_lines(&log_path),
                vec!["obs:static-v1:hello".to_owned()]
            );

            consumer.dispose().await.unwrap();
            provider.dispose().await.unwrap();
        }
    }
);

cordis_test!(
    timeout_ms = 180_000,
    async fn stabby_cdylib_to_cdylib_interop_with_service_realm_and_scope_isolation() {
        let provider_exec = Arc::new(
            StabbyExecutor::load(provider_so_path(), StabbyLoadOptions::new())
                .expect("load provider cdylib")
                .with_authority(standard_test_authority("stabby.provider")),
        );
        let consumer_exec = Arc::new(
            StabbyExecutor::load(consumer_so_path(), StabbyLoadOptions::new())
                .expect("load consumer cdylib")
                .with_authority(standard_test_authority("stabby.consumer")),
        );

        let root = CoreContext::new();
        let _bridge = install_native_bridge(&root).expect("install native bridge");

        // Two isolated tenants sharing one Runtime, each with its own ServiceRealm
        // and descendant Scope.
        let tenant_a = root
            .with_isolated_service("sdk.interop.calc")
            .with_child_scope();
        let tenant_b = root
            .with_isolated_service("sdk.interop.calc")
            .with_child_scope();

        let temp_dir = tempfile::tempdir().expect("create temp dir");
        let log_a = temp_dir.path().join("tenant_a_obs.log");
        let log_b = temp_dir.path().join("tenant_b_obs.log");
        let report_a = temp_dir.path().join("tenant_a_report.json");
        let report_b = temp_dir.path().join("tenant_b_report.json");

        let prov_a = tenant_a
            .spawn(
                provider_exec
                    .prepare_plugin(json!({
                        "tag": "tenant-a",
                        "log_path": log_a.to_string_lossy(),
                        "global_events": false
                    }))
                    .unwrap(),
            )
            .await
            .unwrap();
        let prov_b = tenant_b
            .spawn(
                provider_exec
                    .prepare_plugin(json!({
                        "tag": "tenant-b",
                        "log_path": log_b.to_string_lossy(),
                        "global_events": false
                    }))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(prov_a.ready().await.unwrap(), FiberState::Active);
        assert_eq!(prov_b.ready().await.unwrap(), FiberState::Active);

        let cons_a = tenant_a
            .spawn(
                consumer_exec
                    .prepare_plugin(json!({
                        "report_path": report_a.to_string_lossy(),
                        "scoped_events": true
                    }))
                    .unwrap(),
            )
            .await
            .unwrap();
        let cons_b = tenant_b
            .spawn(
                consumer_exec
                    .prepare_plugin(json!({
                        "report_path": report_b.to_string_lossy(),
                        "scoped_events": true
                    }))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cons_a.ready().await.unwrap(), FiberState::Active);
        assert_eq!(cons_b.ready().await.unwrap(), FiberState::Active);

        let rep_a = read_report(&report_a);
        let rep_b = read_report(&report_b);
        // Each tenant's .so consumer resolved ONLY its own isolated ServiceRealm's .so provider.
        assert_eq!(rep_a.tag, "tenant-a");
        assert_eq!(rep_a.borrowed_len, 604);
        assert_eq!(rep_a.sum, 7);
        assert_eq!(rep_a.scaled, 100);
        assert_eq!(rep_b.tag, "tenant-b");
        assert_eq!(rep_b.borrowed_len, 604);
        assert_eq!(rep_b.sum, 7);
        assert_eq!(rep_b.scaled, 100);

        // Sibling Fiber scopes are isolated under `Routing::Scoped`: neither consumer's
        // scoped query reached the sibling provider's non-global listener (`Miss`).
        assert_eq!(rep_a.query_answer, None);
        assert_eq!(rep_b.query_answer, None);
        assert!(read_lines(&log_a).is_empty());
        assert!(read_lines(&log_b).is_empty());

        // Registering a global listener on a .so provider makes it reachable under
        // `Routing::Scoped` across descendant scopes, matching static `ListenerOptions::global()`.
        let global_log = temp_dir.path().join("global_obs.log");
        let global_report = temp_dir.path().join("global_report.json");
        let tenant_c = root
            .with_isolated_service("sdk.interop.calc")
            .with_child_scope();
        let prov_c = tenant_c
            .spawn(
                provider_exec
                    .prepare_plugin(json!({
                        "tag": "global-c",
                        "log_path": global_log.to_string_lossy(),
                        "global_events": true
                    }))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(prov_c.ready().await.unwrap(), FiberState::Active);

        let cons_c = tenant_c
            .spawn(
                consumer_exec
                    .prepare_plugin(json!({
                        "report_path": global_report.to_string_lossy(),
                        "scoped_events": true
                    }))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cons_c.ready().await.unwrap(), FiberState::Active);

        let rep_c = read_report(&global_report);
        assert_eq!(rep_c.tag, "global-c");
        assert_eq!(rep_c.query_answer.as_deref(), Some("pong:global-c:ping:42"));
        assert_eq!(
            rep_c.pipeline_output,
            "around<global-c>([map:global-c]body)"
        );
        assert_eq!(
            read_lines(&global_log),
            vec!["obs:global-c:hello".to_owned()]
        );

        cons_c.dispose().await.unwrap();
        prov_c.dispose().await.unwrap();

        cons_a.dispose().await.unwrap();
        cons_b.dispose().await.unwrap();
        prov_a.dispose().await.unwrap();
        prov_b.dispose().await.unwrap();
    }
);

cordis_test!(
    timeout_ms = 180_000,
    async fn unbridged_static_and_sdk_portable_helpers_cover_direct_and_bridged_lanes() {
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let root_unbridged = CoreContext::new();
        let unbridged_log = temp_dir.path().join("unbridged_obs.log");
        let unbridged_rep_unscoped = temp_dir.path().join("unbridged_unscoped.json");
        let unbridged_rep_scoped = temp_dir.path().join("unbridged_scoped.json");

        let prov = root_unbridged
            .spawn(
                static_provider
                    .prepare_plugin(ProviderCfg {
                        tag: "unbridged".to_owned(),
                        log_path: Some(unbridged_log.to_string_lossy().into_owned()),
                        global_events: true,
                    })
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(prov.ready().await.unwrap(), FiberState::Active);

        for (scoped, rep_path) in [
            (false, &unbridged_rep_unscoped),
            (true, &unbridged_rep_scoped),
        ] {
            let cons = root_unbridged
                .spawn(
                    static_consumer
                        .prepare_plugin(ConsumerCfg {
                            report_path: rep_path.to_string_lossy().into_owned(),
                            scoped_events: scoped,
                        })
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(cons.ready().await.unwrap(), FiberState::Active);
            let rep = read_report(rep_path);
            assert_eq!(rep.tag, "unbridged");
            assert_eq!(rep.sum, 7);
            assert_eq!(rep.scaled, 100);
            assert_eq!(rep.query_answer.as_deref(), Some("pong:unbridged:ping:42"));
            assert_eq!(
                rep.pipeline_output,
                "around<unbridged>([map:unbridged]body)"
            );
            cons.dispose().await.unwrap();
        }
        prov.dispose().await.unwrap();

        // Bridged Static SDK Context portable helpers (`portable_service_codec_mask`,
        // `call_dynamic_portable`, `emit_portable`, `query_portable`, `waterfall_portable`).
        let root_bridged = CoreContext::new();
        let _bridge = install_native_bridge(&root_bridged).expect("install native bridge");
        let bridged_log = temp_dir.path().join("bridged_sdk.log");
        let prov_b = root_bridged
            .spawn(
                static_provider
                    .prepare_plugin(ProviderCfg {
                        tag: "sdk-bridged".to_owned(),
                        log_path: Some(bridged_log.to_string_lossy().into_owned()),
                        global_events: true,
                    })
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(prov_b.ready().await.unwrap(), FiberState::Active);

        let probe_b = root_bridged
            .spawn(static_portable_probe.prepare_plugin(()).unwrap())
            .await
            .unwrap();
        assert_eq!(probe_b.ready().await.unwrap(), FiberState::Active);

        // Exercise `RuntimeNativeBridge` catalog listing & observer registration/unregistration.
        struct BridgeCatalogProbe;
        impl cordis_core::Plugin for BridgeCatalogProbe {
            type Config = ();
            type Input = ();
            type PrepareError = std::convert::Infallible;
            type ApplyError = std::convert::Infallible;
            fn prepare(&self, (): ()) -> Result<(), Self::PrepareError> {
                Ok(())
            }
            async fn apply(&self, ctx: CoreContext, (): &()) -> Result<(), Self::ApplyError> {
                use cordis_plugin_abi::bytes::AbiStr;
                use cordis_plugin_abi::core_bridge::NativeBridgeService;
                use cordis_plugin_abi::future::AbiFuture;
                use cordis_plugin_abi::stabby_v1::stabby::option::Option as StabbyOption;
                use cordis_plugin_abi::stabby_v1::{AbiOwnedPtr, AbiPortableServiceEntry};
                extern "C" fn noop_obs(
                    _state: *mut core::ffi::c_void,
                    _name: AbiStr,
                    _entry: StabbyOption<AbiPortableServiceEntry>,
                ) -> AbiFuture<()> {
                    AbiFuture::ready(cordis_plugin_abi::v1::AbiOutcome::Ok(()))
                }
                let bridge = ctx
                    .try_service::<NativeBridgeService>()
                    .expect("NativeBridgeService installed");
                let list = bridge
                    .ops()
                    .list_portable_services(&ctx)
                    .expect("list_portable_services");
                assert!(list.iter().any(|e| e.name.as_str() == "sdk.interop.calc"));
                let obs_id = bridge
                    .ops()
                    .observe_portable_services(&ctx, AbiOwnedPtr::null(), noop_obs)
                    .expect("observe_portable_services");
                bridge
                    .ops()
                    .unregister_portable_observer(&ctx, obs_id)
                    .expect("unregister_portable_observer");
                assert!(
                    bridge
                        .ops()
                        .unregister_portable_observer(&ctx, obs_id)
                        .is_err()
                );
                Ok(())
            }
        }
        let cat_probe = root_bridged
            .spawn(cordis_core::PreparedPlugin::from_input(
                BridgeCatalogProbe,
                (),
            ))
            .await
            .unwrap();
        assert_eq!(cat_probe.ready().await.unwrap(), FiberState::Active);
        cat_probe.dispose().await.unwrap();

        probe_b.dispose().await.unwrap();
        prov_b.dispose().await.unwrap();
    }
);
