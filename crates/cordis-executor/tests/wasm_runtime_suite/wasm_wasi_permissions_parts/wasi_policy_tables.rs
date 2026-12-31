//! 4-section table-driven tests for lazy WASI container directory creation,
//! orthogonal `net:listen` vs `net:http` / `net:https` / `net:connect` policy
//! checks, and `64 KiB` WIT `0.4.0` descriptor `permissions-json` bounds.

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;

use cordis_core::Context as CoreContext;
use cordis_executor::{
    WasmComponentDefinition, WasmtimeExecutor, build_confined_wasi_ctx, check_wasi_socket_addr,
};
use cordis_permissions::{
    ContainerDirs, NetConnectTarget, PermissionChecker, PermissionEntitlements, PermissionGrant,
    PermissionPolicyConfig, PermissionPreset, PluginAuthority,
};
use wasmtime_wasi::sockets::SocketAddrUse;

use crate::harness::{self, cordis_test};

// ============================================================================
// Section 1: Helpers & Builders
// ============================================================================

fn compile_table_checker(
    plugin_id: &str,
    policy: &PermissionPolicyConfig,
    dirs: Option<ContainerDirs>,
) -> Arc<PermissionChecker> {
    let grant = PermissionGrant::compile(
        plugin_id,
        &PermissionEntitlements::default(),
        None,
        policy,
        dirs,
    )
    .expect("compile WASI table grant");
    Arc::new(PermissionChecker::new(grant))
}

fn build_oversize_permissions_descriptor_component(json_len: usize) -> Vec<u8> {
    let payload = format!("[\"{}\"]", "a".repeat(json_len));
    let total_len = payload.len();
    let escaped = payload.replace('"', "\\\"");
    let wat_src = format!(
        r#"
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
  (alias export $types "close-reason" (type $t-close-reason))
  (alias export $types "service-envelope" (type $t-service-envelope))
  (alias export $types "event-envelope" (type $t-event-envelope))
  (alias export $types "portable-service-entry" (type $t-portable-service-entry))
  (alias export $types "plugin-error" (type $t-plugin-error))
  (alias export $types "plugin-descriptor" (type $t-plugin-descriptor))
  (import "cordis:plugin/host@0.4.0" (instance $host
    (export "context" (type $h-ctx (sub resource)))
  ))
  (alias export $host "context" (type $t-ctx))
  (core module $mem_mod
    (memory (export "memory") 4)
    (global $bump (mut i32) (i32.const 131072))
    (func (export "cabi_realloc") (param i32 i32 i32 i32) (result i32)
      (local $ptr i32)
      (local.set $ptr (global.get $bump))
      (global.set $bump (i32.add (local.get $ptr) (i32.const 1024)))
      (local.get $ptr))
  )
  (core instance $mem_inst (instantiate $mem_mod))
  (alias core export $mem_inst "memory" (core memory $mem))
  (alias core export $mem_inst "cabi_realloc" (core func $realloc))
  (core module $guest_mod
    (import "env" "memory" (memory 4))
    (data (i32.const 0) "wasi-oversize-desc")
    (data (i32.const 24) "WASI Oversize Desc")
    (data (i32.const 48) "0.4.0")
    (data (i32.const 64) "\00")
    (data (i32.const 1024) "{escaped}")
    (func (export "descriptor") (result i32)
      (i32.store (i32.const 600) (i32.const 0))
      (i32.store (i32.const 604) (i32.const 18))
      (i32.store (i32.const 608) (i32.const 24))
      (i32.store (i32.const 612) (i32.const 18))
      (i32.store (i32.const 616) (i32.const 48))
      (i32.store (i32.const 620) (i32.const 5))
      (i32.store (i32.const 624) (i32.const 64))
      (i32.store (i32.const 628) (i32.const 1))
      (i32.store (i32.const 632) (i32.const 0))
      (i32.store (i32.const 636) (i32.const 0))
      (i32.store (i32.const 640) (i32.const 1))
      (i32.store (i32.const 644) (i32.const 1024))
      (i32.store (i32.const 648) (i32.const {total_len}))
      (i32.store (i32.const 652) (i32.const 0))
      (i32.store (i32.const 656) (i32.const 0))
      (i32.store (i32.const 660) (i32.const 0))
      (i32.const 600))
    (func (export "activate") (param i32 i32 i32 i32) (result i32)
      (i32.store8 (i32.const 900) (i32.const 0)) (i32.const 900))
    (func (export "rehydrate") (param i32 i32 i32 i32) (result i32)
      (i32.store8 (i32.const 900) (i32.const 0)) (i32.const 900))
    (func (export "invoke-service") (param i32 i32 i32 i32 i32 i32) (result i32)
      (i32.store8 (i32.const 960) (i32.const 0)) (i32.const 960))
    (func (export "invoke-event") (param i32 i32 i32 i32 i32 i32 i32 i64) (result i32)
      (i32.store8 (i32.const 1024) (i32.const 0)) (i32.const 1024))
    (func (export "on-portable-service-change") (param i32 i32 i32 i32 i32 i32 i32 i32 i32 i64) (result i32)
      (i32.store8 (i32.const 1100) (i32.const 0)) (i32.const 1100))
    (func (export "dispose") (param i32) (result i32)
      (i32.store8 (i32.const 1100) (i32.const 0)) (i32.const 1100))
  )
  (core instance $guest_inst (instantiate $guest_mod
    (with "env" (instance (export "memory" (memory $mem))))))
  (func $l_desc (result $t-plugin-descriptor) (canon lift (core func $guest_inst "descriptor") (memory $mem) (realloc $realloc)))
  (func $l_act (param "ctx" (own $t-ctx)) (param "config-codec" $t-codec) (param "config" (list u8)) (result (result (error $t-plugin-error))) (canon lift (core func $guest_inst "activate") (memory $mem) (realloc $realloc)))
  (func $l_reh (param "ctx" (own $t-ctx)) (param "config-codec" $t-codec) (param "config" (list u8)) (result (result (error $t-plugin-error))) (canon lift (core func $guest_inst "rehydrate") (memory $mem) (realloc $realloc)))
  (func $l_svc (param "callback-id" u32) (param "request" $t-service-envelope) (result (result $t-service-envelope (error $t-plugin-error))) (canon lift (core func $guest_inst "invoke-service") (memory $mem) (realloc $realloc)))
  (func $l_evt (param "callback-id" u32) (param "event" $t-event-envelope) (result (result (option $t-event-envelope) (error $t-plugin-error))) (canon lift (core func $guest_inst "invoke-event") (memory $mem) (realloc $realloc)))
  (func $l_psc (param "callback-id" u32) (param "service-name" string) (param "entry" (option $t-portable-service-entry)) (result (result (error $t-plugin-error))) (canon lift (core func $guest_inst "on-portable-service-change") (memory $mem) (realloc $realloc)))
  (func $l_dsp (param "reason" $t-close-reason) (result (result (error $t-plugin-error))) (canon lift (core func $guest_inst "dispose") (memory $mem) (realloc $realloc)))
  (instance $ge
    (export "context" (type $t-ctx))
    (export "codec" (type $t-codec))
    (export "close-reason" (type $t-close-reason))
    (export "service-envelope" (type $t-service-envelope))
    (export "event-envelope" (type $t-event-envelope))
    (export "portable-service-entry" (type $t-portable-service-entry))
    (export "plugin-descriptor" (type $t-plugin-descriptor))
    (export "plugin-error" (type $t-plugin-error))
    (export "descriptor" (func $l_desc))
    (export "activate" (func $l_act))
    (export "rehydrate" (func $l_reh))
    (export "invoke-service" (func $l_svc))
    (export "invoke-event" (func $l_evt))
    (export "on-portable-service-change" (func $l_psc))
    (export "dispose" (func $l_dsp)))
  (export "cordis:plugin/guest@0.4.0" (instance $ge))
)
"#
    );
    wat::parse_str(&wat_src).expect("valid oversize descriptor component")
}

// ============================================================================
// Section 2: Lazy Container Directory & Protocol Family Orthogonality Tables
// ============================================================================

struct LazyContainerDirCase {
    name: &'static str,
    allow: &'static [&'static str],
    deny: &'static [&'static str],
    provide_dirs: bool,
    expect_dirs_created: bool,
}

const LAZY_CONTAINER_DIR_CASES: &[LazyContainerDirCase] = &[
    LazyContainerDirCase {
        name: "fs_read_denied_does_not_create_container_dirs_on_disk",
        allow: &[],
        deny: &["fs:read"],
        provide_dirs: true,
        expect_dirs_created: false,
    },
    LazyContainerDirCase {
        name: "restricted_preset_without_fs_read_does_not_create_container_dirs",
        allow: &["event:emit"],
        deny: &[],
        provide_dirs: true,
        expect_dirs_created: false,
    },
    LazyContainerDirCase {
        name: "fs_read_granted_with_some_dirs_creates_all_three_container_dirs",
        allow: &["fs:read"],
        deny: &[],
        provide_dirs: true,
        expect_dirs_created: true,
    },
    LazyContainerDirCase {
        name: "fs_read_granted_with_none_dirs_skips_disk_creation_cleanly",
        allow: &["fs:read", "fs:write"],
        deny: &[],
        provide_dirs: false,
        expect_dirs_created: false,
    },
];

#[test]
fn lazy_container_directory_creation_table_holds() {
    for case in LAZY_CONTAINER_DIR_CASES {
        let root = tempfile::tempdir().expect("tempdir");
        let data_path = root.path().join("data");
        let cache_path = root.path().join("cache");
        let tmp_path = root.path().join("tmp");
        let dirs = if case.provide_dirs {
            Some(
                ContainerDirs::try_new(&data_path, &cache_path, &tmp_path)
                    .expect("valid ContainerDirs"),
            )
        } else {
            None
        };
        let policy = PermissionPolicyConfig {
            preset: PermissionPreset::Restricted,
            allow: case.allow.iter().copied().map(str::to_owned).collect(),
            deny: case.deny.iter().copied().map(str::to_owned).collect(),
            ..Default::default()
        };
        let checker = compile_table_checker("wasi.lazy.dirs", &policy, dirs);
        let _ctx = build_confined_wasi_ctx(checker, &BTreeMap::new())
            .expect("build_confined_wasi_ctx succeeds");

        assert_eq!(
            data_path.exists(),
            case.expect_dirs_created,
            "case `{}`: data_dir.exists() mismatch",
            case.name
        );
        assert_eq!(
            cache_path.exists(),
            case.expect_dirs_created,
            "case `{}`: cache_dir.exists() mismatch",
            case.name
        );
        assert_eq!(
            tmp_path.exists(),
            case.expect_dirs_created,
            "case `{}`: tmp_dir.exists() mismatch",
            case.name
        );
    }
}

struct NetProtocolOrthogonalityCase {
    name: &'static str,
    allow: &'static [&'static str],
    deny: &'static [&'static str],
    allow_hosts: &'static [&'static str],
    is_https: Option<bool>,
    port: u16,
    expect_connect_ok: bool,
}

const NET_PROTOCOL_CASES: &[NetProtocolOrthogonalityCase] = &[
    NetProtocolOrthogonalityCase {
        name: "denying_net_https_does_not_block_authorized_net_http",
        allow: &["net:http"],
        deny: &["net:https"],
        allow_hosts: &["93.184.216.34:80"],
        is_https: Some(false),
        port: 80,
        expect_connect_ok: true,
    },
    NetProtocolOrthogonalityCase {
        name: "denying_net_https_blocks_https_target",
        allow: &["net:http", "net:https"],
        deny: &["net:https"],
        allow_hosts: &["93.184.216.34:443"],
        is_https: Some(true),
        port: 443,
        expect_connect_ok: false,
    },
    NetProtocolOrthogonalityCase {
        name: "net_listen_alone_never_grants_outbound_net_connect",
        allow: &["net:listen:93.184.216.34:8080"],
        deny: &[],
        allow_hosts: &["93.184.216.34:80"],
        is_https: Some(false),
        port: 80,
        expect_connect_ok: false,
    },
];

#[test]
fn net_protocol_family_and_listen_orthogonality_table_holds() {
    let public_ip = IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34));
    for case in NET_PROTOCOL_CASES {
        let policy = PermissionPolicyConfig {
            preset: PermissionPreset::Restricted,
            allow: case.allow.iter().copied().map(str::to_owned).collect(),
            deny: case.deny.iter().copied().map(str::to_owned).collect(),
            allow_hosts: case
                .allow_hosts
                .iter()
                .copied()
                .map(str::to_owned)
                .collect(),
            ..Default::default()
        };
        let checker = compile_table_checker("wasi.net.proto", &policy, None);
        let res = checker.check_net_connect(NetConnectTarget {
            host: "93.184.216.34",
            port: Some(case.port),
            resolved_ip: Some(public_ip),
            is_https: case.is_https,
        });
        assert_eq!(
            res.is_ok(),
            case.expect_connect_ok,
            "case `{}`: expected ok={}, got {res:?}",
            case.name,
            case.expect_connect_ok
        );
    }
}

// ============================================================================
// Section 3 & 4: Fail-Closed Trusted Empty Hosts & 64 KiB Descriptor Cap
// ============================================================================

#[test]
fn trusted_preset_with_empty_granted_hosts_fails_closed_for_wasi_outbound_sockets() {
    let root = tempfile::tempdir().expect("create temp dir");
    let dirs = ContainerDirs::try_new(
        root.path().join("data"),
        root.path().join("cache"),
        root.path().join("tmp"),
    )
    .expect("valid ContainerDirs");
    let policy = PermissionPolicyConfig {
        preset: PermissionPreset::Trusted,
        ..Default::default()
    };
    let checker = compile_table_checker("demo.trusted_empty", &policy, Some(dirs));
    assert!(checker.grant().granted_hosts().is_empty());

    let public_peer = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)), 443);
    let unspec_v4 = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0);

    assert!(!check_wasi_socket_addr(
        &checker,
        public_peer,
        SocketAddrUse::TcpConnect
    ));
    assert!(!check_wasi_socket_addr(
        &checker,
        unspec_v4,
        SocketAddrUse::TcpBind
    ));
    assert!(!check_wasi_socket_addr(
        &checker,
        unspec_v4,
        SocketAddrUse::UdpBind
    ));
    assert!(!check_wasi_socket_addr(
        &checker,
        public_peer,
        SocketAddrUse::UdpReceive
    ));
}

cordis_test!(
    timeout_ms = 60_000,
    async fn descriptor_permissions_json_exceeding_64_kib_fails_closed_at_instantiate() {
        let executor = WasmtimeExecutor::new().expect("executor");
        let wasm = build_oversize_permissions_descriptor_component(65_540);
        let auth = Arc::new(PluginAuthority::from_grant(
            PermissionGrant::compile(
                "wasi.oversize",
                &PermissionEntitlements::default(),
                None,
                &PermissionPolicyConfig {
                    preset: PermissionPreset::Trusted,
                    ..Default::default()
                },
                None,
            )
            .unwrap(),
        ));
        let def = WasmComponentDefinition::from_bytes("wasi.oversize", "wasi.oversize", wasm)
            .expect("component def")
            .with_authority(auth);
        let root = CoreContext::new();
        let err = root
            .spawn(executor.prepare_plugin(def).expect("prepare"))
            .await
            .expect_err("> 64 KiB descriptor permissions-json must fail closed");
        assert!(
            err.to_string().contains("65536") || err.to_string().contains("permissions_json"),
            "unexpected oversize descriptor error: {err}"
        );
        assert_eq!(executor.live_store_count(), 0);
    }
);
