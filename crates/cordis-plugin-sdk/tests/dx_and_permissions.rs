//! Tests for JS-Cordis-aligned DX, Draft 2020-12 JSON Schema generation,
//! Android-style caller permission gating (`#[cordis_require_permission]`,
//! `ctx.caller_has_permission`), and scoped container directories.
#![cfg(feature = "host-static")]

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use cordis_core::Context as CoreContext;
use cordis_plugin_sdk::permissions::{
    CallerContext, CallerPermissionCheck, ContainerDirs, with_caller_context, with_container_dirs,
};
use cordis_plugin_sdk::prelude::*;

static DEMO_DX_DISPOSED: AtomicBool = AtomicBool::new(false);

#[allow(dead_code)]
#[derive(Clone, Debug, PluginConfig)]
struct DemoConfig {
    /// Target API endpoint URL.
    endpoint: String,
    /// Maximum retry attempts.
    retries: u32,
    /// Optional proxy address.
    proxy: Option<String>,
    /// Allowed tags.
    tags: Vec<String>,
}

#[allow(dead_code)]
#[derive(Clone, Debug, serde::Deserialize, PluginConfig)]
struct SerdeAttrConfig {
    /// Renamed required field.
    #[serde(rename = "api_url")]
    endpoint: String,
    /// Optional by serde default.
    #[serde(default)]
    retries: u32,
    /// Renamed and defaulted field.
    #[serde(rename = "max_timeout_ms", default)]
    timeout_ms: u64,
}

struct MockChecker {
    grants: HashSet<(String, String)>,
}

impl CallerPermissionCheck for MockChecker {
    fn has_permission(&self, caller_plugin_id: &str, permission_id: &str) -> bool {
        self.grants
            .contains(&(caller_plugin_id.to_owned(), permission_id.to_owned()))
    }
}

#[cordis_require_permission("db.sqlite:write")]
async fn write_record(key: &str) -> PluginResult<String> {
    Ok(format!("written:{key}"))
}

#[cordis_plugin(
    name = "demo.dx.plugin",
    permissions = ["net:https", "db.sqlite:write"],
    locales = "locales",
    export = false
)]
async fn demo_dx_plugin(ctx: Context) -> PluginResult {
    ctx.on_dispose_sync(move || {
        DEMO_DX_DISPOSED.store(true, Ordering::SeqCst);
    })?;
    Ok(())
}

#[test]
fn derive_plugin_config_emits_draft_2020_12_json_schema() {
    let schema = DemoConfig::json_schema();
    assert_eq!(
        schema["$schema"],
        "https://json-schema.org/draft/2020-12/schema"
    );
    assert_eq!(schema["title"], "DemoConfig");
    assert_eq!(schema["type"], "object");
    assert_eq!(schema["additionalProperties"], false);
    assert_eq!(schema["properties"]["endpoint"]["type"], "string");
    assert_eq!(
        schema["properties"]["endpoint"]["description"],
        "Target API endpoint URL."
    );
    assert_eq!(schema["properties"]["retries"]["type"], "integer");
    assert_eq!(schema["properties"]["tags"]["type"], "array");
    assert_eq!(schema["properties"]["tags"]["items"]["type"], "string");
    assert_eq!(
        schema["properties"]["proxy"]["anyOf"][0]["type"],
        "string"
    );
    assert_eq!(
        schema["properties"]["proxy"]["anyOf"][1]["type"],
        "null"
    );

    let required = schema["required"].as_array().expect("required array");
    let names: Vec<&str> = required.iter().filter_map(|v| v.as_str()).collect();
    assert!(names.contains(&"endpoint"));
    assert!(names.contains(&"retries"));
    assert!(names.contains(&"tags"));
    assert!(!names.contains(&"proxy"), "Option<T> must not be required");
}

#[test]
fn derive_plugin_config_respects_serde_rename_and_default() {
    let schema = SerdeAttrConfig::json_schema();
    assert_eq!(schema["properties"]["api_url"]["type"], "string");
    assert!(schema["properties"].get("endpoint").is_none());
    assert_eq!(schema["properties"]["retries"]["type"], "integer");
    assert_eq!(schema["properties"]["max_timeout_ms"]["type"], "integer");
    assert!(schema["properties"].get("timeout_ms").is_none());

    let required = schema["required"].as_array().expect("required array");
    let names: Vec<&str> = required.iter().filter_map(|v| v.as_str()).collect();
    assert_eq!(names, vec!["api_url"]);
}

#[test]
fn cordis_plugin_exposes_declared_permissions_and_locales_metadata() {
    assert_eq!(
        demo_dx_plugin::DECLARED_PERMISSIONS,
        &["net:https", "db.sqlite:write"]
    );
    assert_eq!(demo_dx_plugin::LOCALES_PATH, Some("locales"));
}

#[tokio::test]
async fn demo_dx_plugin_spawns_and_runs_on_dispose_sync() {
    DEMO_DX_DISPOSED.store(false, Ordering::SeqCst);
    let root = CoreContext::new();
    let handle = root
        .spawn(demo_dx_plugin.prepare_plugin(()).unwrap())
        .await
        .expect("demo_dx_plugin should spawn");
    handle
        .ready()
        .await
        .expect("demo_dx_plugin should become ready");
    assert!(
        !DEMO_DX_DISPOSED.load(Ordering::SeqCst),
        "on_dispose_sync must not fire before disposal"
    );
    handle.dispose().await.expect("demo_dx_plugin should dispose");
    assert!(
        DEMO_DX_DISPOSED.load(Ordering::SeqCst),
        "on_dispose_sync must run when plugin is disposed"
    );
}

#[tokio::test]
async fn require_permission_and_container_dirs_enforce_fail_closed_semantics() {
    let root = CoreContext::new();
    let ctx = Context::from_core(root.clone());

    // Fail-closed outside caller context.
    assert_eq!(ctx.caller_plugin_id(), None);
    assert!(!ctx.caller_has_permission("db.sqlite:write"));
    let err = write_record("k1").await.unwrap_err();
    assert_eq!(err.code.as_deref(), Some("cordis/permission-denied"));

    // Fail-closed when container dirs are not mounted.
    assert_eq!(
        ctx.data_dir().unwrap_err().code.as_deref(),
        Some("cordis/permission-denied")
    );

    // Granted caller passes both `ctx.caller_has_permission` and `#[cordis_require_permission]`.
    let mut grants = HashSet::new();
    grants.insert(("plugin.allowed".to_owned(), "db.sqlite:write".to_owned()));
    let checker = Arc::new(MockChecker { grants });

    let allowed_caller = CallerContext {
        plugin_id: "plugin.allowed".to_owned(),
        checker: checker.clone(),
    };
    let ok = with_caller_context(allowed_caller, async {
        assert_eq!(ctx.caller_plugin_id().as_deref(), Some("plugin.allowed"));
        assert!(ctx.caller_has_permission("db.sqlite:write"));
        assert!(!ctx.caller_has_permission("db.sqlite:admin"));
        write_record("k2").await
    })
    .await
    .expect("allowed caller should succeed");
    assert_eq!(ok, "written:k2");

    // Denied caller is rejected.
    let denied_caller = CallerContext {
        plugin_id: "plugin.denied".to_owned(),
        checker,
    };
    let denied_err = with_caller_context(denied_caller, write_record("k3"))
        .await
        .unwrap_err();
    assert_eq!(denied_err.code.as_deref(), Some("cordis/permission-denied"));

    // Mounted container dirs resolve cleanly.
    let dirs = ContainerDirs {
        data_dir: PathBuf::from("/var/lib/cordis/plugins/demo/data"),
        cache_dir: PathBuf::from("/var/cache/cordis/plugins/demo"),
        tmp_dir: PathBuf::from("/tmp/cordis/plugins/demo"),
    };
    with_container_dirs(dirs.clone(), async {
        assert_eq!(ctx.data_dir().unwrap(), dirs.data_dir);
        assert_eq!(ctx.cache_dir().unwrap(), dirs.cache_dir);
        assert_eq!(ctx.tmp_dir().unwrap(), dirs.tmp_dir);
    })
    .await;
}


#[allow(dead_code)]
#[derive(Clone, Debug, serde::Deserialize, PluginConfig)]
#[serde(rename_all = "camelCase")]
struct SerdeContainerAndSkipConfig {
    /// Renamed via container rename_all.
    max_retries: u32,
    /// Explicit field rename overrides container rename_all.
    #[serde(rename = "custom_url")]
    base_url: String,
    /// Completely skipped field.
    #[serde(skip)]
    internal_cache: String,
    /// Skipped on deserialization.
    #[serde(skip_deserializing)]
    computed_token: String,
}

#[test]
fn derive_plugin_config_supports_serde_skip_and_container_rename_all() {
    let schema = SerdeContainerAndSkipConfig::json_schema();
    let props = schema["properties"].as_object().expect("properties object");
    assert!(props.contains_key("maxRetries"));
    assert!(props.contains_key("custom_url"));
    assert!(!props.contains_key("max_retries"));
    assert!(!props.contains_key("base_url"));
    assert!(!props.contains_key("internal_cache"));
    assert!(!props.contains_key("internalCache"));
    assert!(!props.contains_key("computed_token"));
    assert!(!props.contains_key("computedToken"));

    let required: Vec<&str> = schema["required"]
        .as_array()
        .expect("required array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert_eq!(required, vec!["maxRetries", "custom_url"]);
}

#[allow(dead_code)]
#[derive(Clone, Debug, serde::Deserialize, PluginConfig)]
struct SerdeFlattenConfig {
    /// Regular required field.
    name: String,
    /// Flattened extra key-value map.
    #[serde(flatten)]
    extra: std::collections::BTreeMap<String, String>,
}

#[test]
fn derive_plugin_config_handles_serde_flatten() {
    let schema = SerdeFlattenConfig::json_schema();
    let props = schema["properties"].as_object().expect("properties object");
    assert!(props.contains_key("name"));
    assert!(
        !props.contains_key("extra"),
        "flattened field identifier must not be emitted as a literal property"
    );
    assert!(
        schema.get("additionalProperties").is_none(),
        "additionalProperties: false must be omitted when any field is flattened"
    );

    let required: Vec<&str> = schema["required"]
        .as_array()
        .expect("required array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert_eq!(required, vec!["name"]);
}



#[allow(dead_code)]
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, PluginConfig)]
#[serde(rename_all(serialize = "camelCase"))]
struct SerdeSerializeOnlyRenameConfig {
    /// Serialize-only container rename_all must not alter deserialization schema.
    max_retries: u32,
    /// Serialize-only field rename must not alter deserialization schema.
    #[serde(rename(serialize = "outName"))]
    api_endpoint: String,
    /// Deserialize rename must still be respected when both are present.
    #[serde(rename(serialize = "outToken", deserialize = "in_token"))]
    auth_token: String,
}

#[test]
fn derive_plugin_config_ignores_serialize_only_serde_renames() {
    let schema = SerdeSerializeOnlyRenameConfig::json_schema();
    let props = schema["properties"].as_object().expect("properties object");
    assert!(props.contains_key("max_retries"));
    assert!(!props.contains_key("maxRetries"));
    assert!(props.contains_key("api_endpoint"));
    assert!(!props.contains_key("outName"));
    assert!(props.contains_key("in_token"));
    assert!(!props.contains_key("outToken"));
    assert!(!props.contains_key("auth_token"));

    let required: Vec<&str> = schema["required"]
        .as_array()
        .expect("required array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert_eq!(required, vec!["max_retries", "api_endpoint", "in_token"]);
}

#[allow(dead_code)]
#[derive(Clone, Debug, serde::Deserialize, PluginConfig)]
struct NestedPluginConfig {
    /// Target host name.
    host: String,
    /// Optional port override.
    port: Option<u16>,
}

#[allow(dead_code)]
#[derive(Clone, Debug, serde::Deserialize)]
enum OpaqueCustomEnum {
    Fast,
    Safe,
}

impl JsonSchemaType for OpaqueCustomEnum {
    fn schema() -> serde_json::Value {
        serde_json::json!({})
    }
}

#[allow(dead_code)]
#[derive(Clone, Debug, serde::Deserialize, PluginConfig)]
struct NestedAndOpaqueOptionConfig {
    /// Required identifier.
    id: String,
    /// Optional nested PluginConfig struct.
    nested: Option<NestedPluginConfig>,
    /// Optional opaque custom enum without ConfigFieldSchema.
    mode: Option<OpaqueCustomEnum>,
    /// Fully qualified std::option::Option with opaque enum.
    fallback_mode: std::option::Option<OpaqueCustomEnum>,
    /// Fully qualified core::option::Option with nested PluginConfig.
    backup_nested: core::option::Option<NestedPluginConfig>,
}

#[test]
fn derive_plugin_config_handles_option_nested_and_opaque_fields() {
    let schema = NestedAndOpaqueOptionConfig::json_schema();
    let props = schema["properties"].as_object().expect("properties object");

    let required: Vec<&str> = schema["required"]
        .as_array()
        .expect("required array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert_eq!(
        required,
        vec!["id"],
        "Option<NestedPluginConfig> and Option<OpaqueCustomEnum> must not be required"
    );

    // Option<NestedPluginConfig> emits nested PluginConfig schema inside anyOf with null.
    let nested_any_of = props["nested"]["anyOf"]
        .as_array()
        .expect("nested anyOf array");
    assert_eq!(nested_any_of.len(), 2);
    assert_eq!(nested_any_of[0]["title"], "NestedPluginConfig");
    assert_eq!(nested_any_of[0]["type"], "object");
    assert_eq!(nested_any_of[0]["properties"]["host"]["type"], "string");
    assert_eq!(nested_any_of[1]["type"], "null");
    assert_eq!(
        props["nested"]["description"],
        "Optional nested PluginConfig struct."
    );

    // core::option::Option<NestedPluginConfig> behaves identically.
    let backup_any_of = props["backup_nested"]["anyOf"]
        .as_array()
        .expect("backup_nested anyOf array");
    assert_eq!(backup_any_of[0]["title"], "NestedPluginConfig");
    assert_eq!(backup_any_of[1]["type"], "null");

    // Option<OpaqueCustomEnum> emits unconstrained inner schema {} + null inside anyOf.
    let mode_any_of = props["mode"]["anyOf"]
        .as_array()
        .expect("mode anyOf array");
    assert_eq!(mode_any_of.len(), 2);
    assert_eq!(mode_any_of[0], serde_json::json!({}));
    assert_eq!(mode_any_of[1]["type"], "null");

    // std::option::Option<OpaqueCustomEnum> behaves identically.
    let fallback_any_of = props["fallback_mode"]["anyOf"]
        .as_array()
        .expect("fallback_mode anyOf array");
    assert_eq!(fallback_any_of[0], serde_json::json!({}));
    assert_eq!(fallback_any_of[1]["type"], "null");
}

#[derive(serde::Deserialize, PluginConfig)]
struct UnitCfg;

#[derive(serde::Deserialize, PluginConfig)]
#[allow(dead_code)]
struct TupleCfg(u32, String);

#[derive(serde::Deserialize, PluginConfig)]
#[allow(dead_code)]
struct GenericCfg<T> {
    value: T,
}

#[test]
fn derive_plugin_config_supports_unit_tuple_and_generic_structs() {
    let u = UnitCfg::json_schema();
    assert_eq!(u["type"], "null");

    let t = TupleCfg::json_schema();
    assert_eq!(t["type"], "array");
    assert_eq!(t["prefixItems"].as_array().map(Vec::len), Some(2));

    let g = GenericCfg::<i64>::json_schema();
    assert_eq!(g["type"], "object");
    assert!(g["properties"]["value"].is_object());
}

#[derive(serde::Deserialize, PluginConfig)]
struct NonCloneCfg {
    label: String,
}

#[cordis_plugin(name = "test.non-clone-cfg")]
async fn non_clone_plugin(_ctx: Context, cfg: NonCloneCfg) -> PluginResult {
    assert!(!cfg.label.is_empty());
    Ok(())
}

#[tokio::test]
async fn cordis_plugin_supports_non_clone_config_under_host_static() {
    let root = CoreContext::new();
    let cfg = NonCloneCfg {
        label: "once".to_owned(),
    };
    let prepared = non_clone_plugin.prepare_plugin(cfg).expect("prepare");
    let handle = root.spawn(prepared).await.expect("spawn");
    handle.ready().await.expect("ready");
    handle.dispose().await.expect("dispose");
}

#[test]
fn service_return_preserves_service_error_variants_and_status() {
    let err = cordis_plugin_sdk::ServiceError::PermissionDenied {
        detail: "missing vault.read".to_owned(),
    };
    let plugin_err =
        <Result<u32, cordis_plugin_sdk::ServiceError> as cordis_plugin_sdk::ServiceReturn>::into_result(
            Err(err),
        )
        .expect_err("must be err");
    assert_eq!(
        plugin_err.status_code(),
        cordis_plugin_sdk::AbiStatusCode::PermissionDenied
    );

    let roundtrip =
        <Result<u32, cordis_plugin_sdk::ServiceError> as cordis_plugin_sdk::ServiceReturn>::from_err(
            plugin_err,
        )
        .expect_err("must roundtrip err");
    assert!(matches!(
        roundtrip,
        cordis_plugin_sdk::ServiceError::PermissionDenied { .. }
    ));
}

#[test]
fn dispatch_error_wire_codec_unsupported_preserves_codec_changed_status() {
    let err = cordis_core::event::DispatchError::WireCodecUnsupported {
        incoming_codec: cordis_core::event::WireCodecId::from(cordis_plugin_sdk::WireCodec::Json),
        bucket_codec_mask: cordis_core::event::WireCodecMask::EMPTY,
    };
    let pe = cordis_plugin_sdk::PluginError::from(err);
    assert_eq!(
        pe.status_code(),
        cordis_plugin_sdk::AbiStatusCode::CodecChanged
    );
    let ee = EventError::from_plugin_error("demo/ev", pe);
    assert!(matches!(ee, EventError::CodecChanged { ref event } if event == "demo/ev"));
}

#[cordis_service(name = "demo.guarded", portable)]
trait DemoGuardedSvc {
    async fn secret(&self) -> PluginResult<u32>;
}

struct DemoGuardedSvcImpl;
impl DemoGuardedSvc for DemoGuardedSvcImpl {
    #[cordis_require_permission("demo:secret")]
    async fn secret(&self) -> PluginResult<u32> {
        Ok(99)
    }
}

#[tokio::test(flavor = "current_thread")]
async fn static_portable_dispatch_preserves_tls_caller_permission_checker() {
    use cordis_plugin_sdk::{
        AbiStatusCode, PortableDispatch, WireCodec, WireResult, decode_portable, encode_portable,
    };

    struct StaticChecker(bool);
    impl CallerPermissionCheck for StaticChecker {
        fn has_permission(&self, _caller: &str, perm: &str) -> bool {
            self.0 && perm == "demo:secret"
        }
    }

    let root = CoreContext::new();
    let static_ctx = Context::from_core(root.clone());
    let svc = DemoGuardedSvcService::new(DemoGuardedSvcImpl);
    let req = encode_portable(WireCodec::Json, &()).expect("encode");

    let allow_caller = CallerContext {
        plugin_id: "static-caller-allow".to_owned(),
        checker: Arc::new(StaticChecker(true)),
    };
    let ok_bytes = with_caller_context(
        allow_caller,
        svc.dispatch_portable_with_ctx(
            Some(&static_ctx),
            "secret".to_owned(),
            WireCodec::Json,
            req.clone(),
        ),
    )
    .await
    .expect("static caller with permission must succeed");
    match decode_portable::<WireResult<u32>>(WireCodec::Json, &ok_bytes).expect("decode") {
        WireResult::Ok(v) => assert_eq!(v, 99),
        WireResult::Err(e) => panic!("unexpected err: {e:?}"),
    }

    let deny_caller = CallerContext {
        plugin_id: "static-caller-deny".to_owned(),
        checker: Arc::new(StaticChecker(false)),
    };
    let deny_bytes = with_caller_context(
        deny_caller,
        svc.dispatch_portable_with_ctx(
            Some(&static_ctx),
            "secret".to_owned(),
            WireCodec::Json,
            req,
        ),
    )
    .await
    .expect("dispatch returns WireResult::Err");
    match decode_portable::<WireResult<u32>>(WireCodec::Json, &deny_bytes).expect("decode err") {
        WireResult::Err(denied) => {
            assert_eq!(denied.status_code(), AbiStatusCode::PermissionDenied);
        }
        WireResult::Ok(v) => panic!("denied static caller succeeded with {v}"),
    }
}
