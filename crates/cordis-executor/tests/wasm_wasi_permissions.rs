//! End-to-end Wasmtime WASI filesystem, env allowlist, and outbound SSRF/network permission tests (#275 & #276).

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;

use cordis_executor::{
    PermissionedWasmStoreState, build_confined_wasi_ctx, check_wasi_socket_addr,
    check_wasm_outbound_connect, link_permissioned_host_imports,
};

fn run_permissioned_wasm_probe(
    wasm_bytes: &[u8],
    export_fn: &str,
    checker: Arc<PermissionChecker>,
    host_env: BTreeMap<String, String>,
) -> Result<(i32, Option<String>), String> {
    let mut config = wasmtime::Config::new();
    config.consume_fuel(true);
    let engine = wasmtime::Engine::new(&config).map_err(|e| e.to_string())?;
    let module = wasmtime::Module::new(&engine, wasm_bytes).map_err(|e| e.to_string())?;
    let mut linker = wasmtime::Linker::new(&engine);
    link_permissioned_host_imports(&mut linker).map_err(|e| e.to_string())?;

    let store_limits = wasmtime::StoreLimitsBuilder::new()
        .memory_size(16 * 1024 * 1024)
        .instances(4)
        .memories(2)
        .tables(4)
        .build();
    let mut store = wasmtime::Store::new(
        &engine,
        PermissionedWasmStoreState::new(checker, host_env, store_limits),
    );
    store.limiter(|s| s.store_limits_mut());
    store.set_fuel(10_000_000).map_err(|e| e.to_string())?;
    let instance = linker
        .instantiate(&mut store, &module)
        .map_err(|e| e.to_string())?;
    let func = instance
        .get_typed_func::<(), i32>(&mut store, export_fn)
        .map_err(|e| e.to_string())?;
    let rc = func.call(&mut store, ()).map_err(|e| e.to_string())?;
    Ok((rc, store.data().last_denial.clone()))
}
use cordis_permissions::{PermissionChecker, PermissionGrant, PermissionPolicyConfig, PermissionPreset};
use cordis_plugin_abi::v1::{LocalizedText, PermissionEntitlements, PermissionRequirement};
use cordis_plugin_sdk::permissions::ContainerDirs;
use wasmtime_wasi::sockets::SocketAddrUse;

fn sample_checker(
    allow_private_ips: bool,
) -> (Arc<PermissionChecker>, ContainerDirs, tempfile::TempDir) {
    let root = tempfile::tempdir().expect("create temp dir");
    let dirs = ContainerDirs {
        data_dir: root.path().join("data"),
        cache_dir: root.path().join("cache"),
        tmp_dir: root.path().join("tmp"),
    };
    let entitlements = PermissionEntitlements {
        schema_version: 1,
        defines: vec![],
        required: vec![
            PermissionRequirement::FsRead {
                targets: vec!["data".to_owned()],
                reason: LocalizedText::Plain("read data".to_owned()),
            },
            PermissionRequirement::EnvRead {
                targets: vec!["CORDIS_PUBLIC_FLAG".to_owned()],
                reason: LocalizedText::Plain("read public flag".to_owned()),
            },
            PermissionRequirement::NetConnect {
                targets: vec!["api.example.com:443".to_owned()],
                reason: LocalizedText::Plain("call upstream api".to_owned()),
                allow_private_ips,
            },
        ],
        optional: vec![],
    };
    let policy = PermissionPolicyConfig {
        preset: PermissionPreset::Standard,
        allow: ["fs.read", "env.read", "net.connect"]
            .into_iter()
            .map(str::to_owned)
            .collect(),
        allow_hosts: ["api.example.com:443", "93.184.216.34:443"]
            .into_iter()
            .chain(allow_private_ips.then_some("127.0.0.1:443"))
            .map(str::to_owned)
            .collect(),
        allow_env: ["CORDIS_PUBLIC_FLAG"].into_iter().map(str::to_owned).collect(),
        allow_private_net: allow_private_ips,
        ..Default::default()
    };
    let grant =
        PermissionGrant::compile("demo.wasm", &entitlements, None, &policy, dirs.clone()).unwrap();
    (Arc::new(PermissionChecker::new(grant)), dirs, root)
}

#[test]
fn wasi_ctx_preopens_containers_and_filters_env_and_ssrf_sockets() {
    let (checker, dirs, _root) = sample_checker(false);
    let mut host_env = BTreeMap::new();
    host_env.insert("CORDIS_PUBLIC_FLAG".to_owned(), "1".to_owned());
    host_env.insert("AWS_SECRET_ACCESS_KEY".to_owned(), "super-secret".to_owned());

    // Building the confined WASI context creates the container dirs and filters env vars.
    assert!(checker.check_env_var("CORDIS_PUBLIC_FLAG").is_ok());
    assert!(
        checker.check_env_var("AWS_SECRET_ACCESS_KEY").is_err(),
        "AWS_SECRET_ACCESS_KEY must be filtered out of confined WASI env"
    );
    let _wasi_ctx = build_confined_wasi_ctx(Arc::clone(&checker), &host_env)
        .expect("build_confined_wasi_ctx should succeed");
    assert!(dirs.data_dir.is_dir());
    assert!(dirs.cache_dir.is_dir());
    assert!(dirs.tmp_dir.is_dir());

    // Public IP outbound TCP connect is allowed under `net.connect`.
    let public_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)), 443);
    assert!(check_wasi_socket_addr(&checker, public_addr, SocketAddrUse::TcpConnect));

    // Bind (`net.listen`) is NOT granted, so even public bind is denied.
    assert!(!check_wasi_socket_addr(&checker, public_addr, SocketAddrUse::TcpBind));

    // Private / loopback / cloud metadata IPs are blocked fail-closed by default.
    for blocked_ip in [
        IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)),
        IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5)),
        IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)),
        IpAddr::V6(Ipv6Addr::LOCALHOST),
    ] {
        let addr = SocketAddr::new(blocked_ip, 80);
        assert!(
            !check_wasi_socket_addr(&checker, addr, SocketAddrUse::TcpConnect),
            "expected SSRF/private IP {blocked_ip} to be blocked"
        );
    }

    // When `allow_private_ips` is explicitly enabled, private IP connect on a granted port is permitted,
    // while ungranted ports remain blocked.
    let (private_ok_checker, _, _) = sample_checker(true);
    let local_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 443);
    assert!(check_wasi_socket_addr(
        &private_ok_checker,
        local_addr,
        SocketAddrUse::TcpConnect
    ));
    let ungranted_port_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 8080);
    assert!(!check_wasi_socket_addr(
        &private_ok_checker,
        ungranted_port_addr,
        SocketAddrUse::TcpConnect
    ));

    // Host allowlist + DNS-resolved IP SSRF guard.
    assert!(
        check_wasm_outbound_connect(
            &checker,
            "api.example.com:443",
            &[IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))]
        )
        .is_ok()
    );
    assert!(
        check_wasm_outbound_connect(
            &checker,
            "evil.example.com:443",
            &[IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))]
        )
        .is_err()
    );
    assert!(
        check_wasm_outbound_connect(
            &checker,
            "api.example.com:443",
            &[IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254))]
        )
        .is_err()
    );
}

#[test]
fn real_wasm_guest_is_enforced_for_fs_env_and_network_ssrf() {
    let (checker, dirs, root) = sample_checker(false);
    std::fs::create_dir_all(&dirs.data_dir).unwrap();
    let allowed_file = dirs.data_dir.join("config.json");
    std::fs::write(&allowed_file, "{}").unwrap();
    let escaped_file = root.path().join("outside_secret.txt");
    std::fs::write(&escaped_file, "nope").unwrap();

    let mut host_env = BTreeMap::new();
    host_env.insert("CORDIS_PUBLIC_FLAG".to_owned(), "enabled".to_owned());
    host_env.insert("AWS_SECRET_ACCESS_KEY".to_owned(), "secret".to_owned());

    fn escape_wat_str(s: &str) -> String {
        s.replace('\\', "\\\\").replace('"', "\\\"")
    }
    let allowed_path_str = allowed_file.to_string_lossy().to_string();
    let escaped_path_str = escaped_file.to_string_lossy().to_string();
    let allowed_path_wat = escape_wat_str(&allowed_path_str);
    let escaped_path_wat = escape_wat_str(&escaped_path_str);

    let allowed_len = allowed_path_str.len();
    let escaped_len = escaped_path_str.len();
    let allowed_off = 0usize;
    let escaped_off = allowed_off + allowed_len + 16;
    let env_ok_off = escaped_off + escaped_len + 16;
    let env_secret_off = env_ok_off + 32;
    let net_host_ok_off = env_secret_off + 32;
    let net_ip_ok_off = net_host_ok_off + 32;
    let net_ip_ssrf_off = net_ip_ok_off + 32;
    let net_host_evil_off = net_ip_ssrf_off + 32;
    let min_pages = ((net_host_evil_off + 64) / 65_536) + 1;

    let wat_src = format!(
        r#"(module
          (import "cordis_host" "fs_read" (func $fs_read (param i32 i32) (result i32)))
          (import "cordis_host" "env_has" (func $env_has (param i32 i32) (result i32)))
          (import "cordis_host" "net_connect" (func $net_connect (param i32 i32 i32 i32) (result i32)))
          (memory (export "memory") {min_pages})
          (data (i32.const {allowed_off}) "{allowed_path_wat}")
          (data (i32.const {escaped_off}) "{escaped_path_wat}")
          (data (i32.const {env_ok_off}) "CORDIS_PUBLIC_FLAG")
          (data (i32.const {env_secret_off}) "AWS_SECRET_ACCESS_KEY")
          (data (i32.const {net_host_ok_off}) "api.example.com:443")
          (data (i32.const {net_ip_ok_off}) "93.184.216.34")
          (data (i32.const {net_ip_ssrf_off}) "169.254.169.254")
          (data (i32.const {net_host_evil_off}) "evil.example.com:443")

          (func (export "probe_fs_ok") (result i32)
            (call $fs_read (i32.const {allowed_off}) (i32.const {allowed_len})))
          (func (export "probe_fs_escape") (result i32)
            (call $fs_read (i32.const {escaped_off}) (i32.const {escaped_len})))
          (func (export "probe_env_ok") (result i32)
            (call $env_has (i32.const {env_ok_off}) (i32.const 18)))
          (func (export "probe_env_secret") (result i32)
            (call $env_has (i32.const {env_secret_off}) (i32.const 21)))
          (func (export "probe_net_ok") (result i32)
            (call $net_connect (i32.const {net_host_ok_off}) (i32.const 19) (i32.const {net_ip_ok_off}) (i32.const 13)))
          (func (export "probe_net_ssrf") (result i32)
            (call $net_connect (i32.const {net_host_ok_off}) (i32.const 19) (i32.const {net_ip_ssrf_off}) (i32.const 15)))
          (func (export "probe_net_unlisted") (result i32)
            (call $net_connect (i32.const {net_host_evil_off}) (i32.const 20) (i32.const {net_ip_ok_off}) (i32.const 13)))
        )"#,
    );

    let wasm_bytes = wat::parse_str(&wat_src).expect("parse WAT probe module");

    assert_eq!(
        run_permissioned_wasm_probe(&wasm_bytes, "probe_fs_ok", Arc::clone(&checker), host_env.clone())
            .unwrap()
            .0,
        0
    );
    let (rc, denial) = run_permissioned_wasm_probe(
        &wasm_bytes,
        "probe_fs_escape",
        Arc::clone(&checker),
        host_env.clone(),
    )
    .unwrap();
    assert_eq!(rc, -1);
    assert!(denial.is_some());

    assert_eq!(
        run_permissioned_wasm_probe(&wasm_bytes, "probe_env_ok", Arc::clone(&checker), host_env.clone())
            .unwrap()
            .0,
        0
    );
    assert_eq!(
        run_permissioned_wasm_probe(
            &wasm_bytes,
            "probe_env_secret",
            Arc::clone(&checker),
            host_env.clone()
        )
        .unwrap()
        .0,
        -1
    );

    assert_eq!(
        run_permissioned_wasm_probe(&wasm_bytes, "probe_net_ok", Arc::clone(&checker), host_env.clone())
            .unwrap()
            .0,
        0
    );
    assert_eq!(
        run_permissioned_wasm_probe(
            &wasm_bytes,
            "probe_net_ssrf",
            Arc::clone(&checker),
            host_env.clone()
        )
        .unwrap()
        .0,
        -1
    );
    assert_eq!(
        run_permissioned_wasm_probe(
            &wasm_bytes,
            "probe_net_unlisted",
            Arc::clone(&checker),
            host_env
        )
        .unwrap()
        .0,
        -1
    );
}

#[test]
fn net_listen_is_decoupled_from_outbound_connect_and_private_net() {
    let root = tempfile::tempdir().expect("create temp dir");
    let dirs = ContainerDirs {
        data_dir: root.path().join("data"),
        cache_dir: root.path().join("cache"),
        tmp_dir: root.path().join("tmp"),
    };
    let entitlements = PermissionEntitlements {
        schema_version: 1,
        defines: vec![],
        required: vec![PermissionRequirement::NetListen {
            targets: vec!["127.0.0.1:8080".to_owned()],
            reason: LocalizedText::Plain("listen on loopback".to_owned()),
        }],
        optional: vec![],
    };
    let lock = cordis_permissions::lock_entry_from_entitlements(
        "demo.listen",
        "sha256:test",
        &entitlements,
    );
    let policy = PermissionPolicyConfig {
        preset: PermissionPreset::Standard,
        allow_hosts: ["93.184.216.34:443"].into_iter().map(str::to_owned).collect(),
        allow_private_net: false,
        allow_private_listen: true,
        ..Default::default()
    };
    let grant =
        PermissionGrant::compile("demo.listen", &entitlements, Some(&lock), &policy, dirs).unwrap();
    assert!(!grant.allow_private_net());
    assert!(grant.allow_private_listen());
    let checker = PermissionChecker::new(grant);

    // Loopback listen on granted target succeeds even though `allow_private_net` is false.
    let listen_ok = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 8080);
    assert!(check_wasi_socket_addr(&checker, listen_ok, SocketAddrUse::TcpBind));
    assert!(check_wasi_socket_addr(&checker, listen_ok, SocketAddrUse::TcpListen));

    // Unlisted port on loopback is rejected for listen.
    let listen_wrong_port = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 9090);
    assert!(!check_wasi_socket_addr(&checker, listen_wrong_port, SocketAddrUse::TcpBind));

    // Outbound `granted_hosts` IP is NOT permitted for `net.listen`.
    let outbound_only = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)), 443);
    assert!(!check_wasi_socket_addr(&checker, outbound_only, SocketAddrUse::TcpBind));

    // Loopback target granted for `net.listen` does NOT grant outbound `net.connect`.
    assert!(!check_wasi_socket_addr(&checker, listen_ok, SocketAddrUse::TcpConnect));
}

#[test]
fn wasi_ctx_does_not_create_container_dirs_when_fs_read_is_omitted() {
    let root = tempfile::tempdir().expect("create temp dir");
    let dirs = ContainerDirs {
        data_dir: root.path().join("no_fs_data"),
        cache_dir: root.path().join("no_fs_cache"),
        tmp_dir: root.path().join("no_fs_tmp"),
    };
    let entitlements = PermissionEntitlements {
        schema_version: 1,
        defines: vec![],
        required: vec![],
        optional: vec![],
    };
    let policy = PermissionPolicyConfig {
        preset: PermissionPreset::Standard,
        ..Default::default()
    };
    let grant =
        PermissionGrant::compile("demo.nofs", &entitlements, None, &policy, dirs.clone()).unwrap();
    let checker = Arc::new(PermissionChecker::new(grant));
    let _wasi_ctx = build_confined_wasi_ctx(checker, &BTreeMap::new())
        .expect("build_confined_wasi_ctx should succeed without fs.read");
    assert!(!dirs.data_dir.exists(), "data_dir must not be created");
    assert!(!dirs.cache_dir.exists(), "cache_dir must not be created");
    assert!(!dirs.tmp_dir.exists(), "tmp_dir must not be created");
}

#[test]
fn target_specific_net_listen_policy_allow_works_without_bare_net_listen() {
    let root = tempfile::tempdir().expect("create temp dir");
    let dirs = ContainerDirs {
        data_dir: root.path().join("data"),
        cache_dir: root.path().join("cache"),
        tmp_dir: root.path().join("tmp"),
    };
    let entitlements = PermissionEntitlements {
        schema_version: 1,
        defines: vec![],
        required: vec![],
        optional: vec![],
    };
    let policy = PermissionPolicyConfig {
        preset: PermissionPreset::Standard,
        allow: ["net:listen:93.184.216.34:8080".to_owned()].into_iter().collect(),
        ..Default::default()
    };
    let grant = PermissionGrant::compile("demo.listen_target", &entitlements, None, &policy, dirs)
        .expect("compile grant");
    let checker = PermissionChecker::new(grant);

    let allowed = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)), 8080);
    let wrong_port = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)), 8081);
    let wrong_host = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)), 8080);

    assert!(check_wasi_socket_addr(
        &checker,
        allowed,
        SocketAddrUse::TcpBind
    ));
    assert!(!check_wasi_socket_addr(
        &checker,
        wrong_port,
        SocketAddrUse::TcpBind
    ));
    assert!(!check_wasi_socket_addr(
        &checker,
        wrong_host,
        SocketAddrUse::TcpBind
    ));
    assert!(!check_wasi_socket_addr(
        &checker,
        allowed,
        SocketAddrUse::TcpConnect
    ));
}

#[test]
fn tcp_accept_allows_remote_peer_for_granted_listener_and_enforces_denials() {
    let root = tempfile::tempdir().expect("create temp dir");
    let dirs = ContainerDirs {
        data_dir: root.path().join("data"),
        cache_dir: root.path().join("cache"),
        tmp_dir: root.path().join("tmp"),
    };
    let entitlements = PermissionEntitlements {
        schema_version: 1,
        defines: vec![],
        required: vec![],
        optional: vec![],
    };
    let policy = PermissionPolicyConfig {
        preset: PermissionPreset::Standard,
        allow: ["net:listen:93.184.216.34:8080".to_owned()]
            .into_iter()
            .collect(),
        deny_hosts: ["8.8.8.8".to_owned()].into_iter().collect(),
        ..Default::default()
    };
    let grant =
        PermissionGrant::compile("demo.accept", &entitlements, None, &policy, dirs.clone())
            .expect("compile grant");
    let checker = PermissionChecker::new(grant);

    // Remote client with ephemeral source port is accepted on a granted listener.
    let public_peer = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)), 54_321);
    assert!(check_wasi_socket_addr(
        &checker,
        public_peer,
        SocketAddrUse::TcpAccept
    ));

    // Explicitly denied peer host is rejected.
    let denied_peer = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)), 54_321);
    assert!(!check_wasi_socket_addr(
        &checker,
        denied_peer,
        SocketAddrUse::TcpAccept
    ));

    // Private peer is rejected when `allow_private_listen` is false.
    let private_peer = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5)), 54_321);
    assert!(!check_wasi_socket_addr(
        &checker,
        private_peer,
        SocketAddrUse::TcpAccept
    ));

    // A plugin without any listen grant cannot accept connections.
    let no_listen_policy = PermissionPolicyConfig {
        preset: PermissionPreset::Standard,
        ..Default::default()
    };
    let no_listen_grant =
        PermissionGrant::compile("demo.no_listen", &entitlements, None, &no_listen_policy, dirs)
            .expect("compile no-listen grant");
    let no_listen_checker = PermissionChecker::new(no_listen_grant);
    assert!(!check_wasi_socket_addr(
        &no_listen_checker,
        public_peer,
        SocketAddrUse::TcpAccept
    ));
}

#[test]
fn outbound_only_plugin_allows_implicit_ephemeral_bind_but_blocks_explicit_listen() {
    let root = tempfile::tempdir().expect("create temp dir");
    let dirs = ContainerDirs {
        data_dir: root.path().join("data"),
        cache_dir: root.path().join("cache"),
        tmp_dir: root.path().join("tmp"),
    };
    let entitlements = PermissionEntitlements {
        schema_version: 1,
        defines: vec![],
        required: vec![],
        optional: vec![],
    };
    let policy = PermissionPolicyConfig {
        preset: PermissionPreset::Standard,
        allow: ["net:connect".to_owned()].into_iter().collect(),
        allow_hosts: ["93.184.216.34:443".to_owned()].into_iter().collect(),
        ..Default::default()
    };
    let grant = PermissionGrant::compile("demo.outbound", &entitlements, None, &policy, dirs)
        .expect("compile outbound grant");
    let checker = PermissionChecker::new(grant);

    let unspec_v4 = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0);
    let unspec_v6 = SocketAddr::new(IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED), 0);
    assert!(check_wasi_socket_addr(
        &checker,
        unspec_v4,
        SocketAddrUse::TcpBind
    ));
    assert!(check_wasi_socket_addr(
        &checker,
        unspec_v4,
        SocketAddrUse::UdpBind
    ));
    assert!(check_wasi_socket_addr(
        &checker,
        unspec_v6,
        SocketAddrUse::TcpBind
    ));

    // Explicit listen or non-zero / non-unspecified binds remain rejected.
    assert!(!check_wasi_socket_addr(
        &checker,
        unspec_v4,
        SocketAddrUse::TcpListen
    ));
    assert!(!check_wasi_socket_addr(
        &checker,
        SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 8080),
        SocketAddrUse::TcpBind
    ));
    assert!(!check_wasi_socket_addr(
        &checker,
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        SocketAddrUse::TcpBind
    ));
    assert!(!check_wasi_socket_addr(
        &checker,
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)), 443),
        SocketAddrUse::TcpBind
    ));
}

#[test]
fn udp_receive_and_strict_listen_grant_parity_are_enforced() {
    let root = tempfile::tempdir().expect("create temp dir");
    let dirs = ContainerDirs {
        data_dir: root.path().join("data"),
        cache_dir: root.path().join("cache"),
        tmp_dir: root.path().join("tmp"),
    };
    let entitlements = PermissionEntitlements {
        schema_version: 1,
        defines: vec![],
        required: vec![],
        optional: vec![],
    };

    // 1. Listener-only UDP plugin receives public datagrams, rejects denied/private peers.
    let listen_policy = PermissionPolicyConfig {
        preset: PermissionPreset::Standard,
        allow: ["net:listen:93.184.216.34:8080".to_owned()]
            .into_iter()
            .collect(),
        deny_hosts: ["8.8.8.8".to_owned()].into_iter().collect(),
        ..Default::default()
    };
    let listen_checker = PermissionChecker::new(
        PermissionGrant::compile(
            "demo.udp_listen",
            &entitlements,
            None,
            &listen_policy,
            dirs.clone(),
        )
        .expect("compile listen grant"),
    );
    let public_peer = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)), 54_321);
    let denied_peer = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)), 54_321);
    let private_peer = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5)), 54_321);
    assert!(check_wasi_socket_addr(
        &listen_checker,
        public_peer,
        SocketAddrUse::UdpReceive
    ));
    assert!(!check_wasi_socket_addr(
        &listen_checker,
        denied_peer,
        SocketAddrUse::UdpReceive
    ));
    assert!(!check_wasi_socket_addr(
        &listen_checker,
        private_peer,
        SocketAddrUse::UdpReceive
    ));

    // 2. Outbound-only UDP client receives replies only from `granted_hosts`.
    let outbound_policy = PermissionPolicyConfig {
        preset: PermissionPreset::Standard,
        allow: ["net:connect".to_owned()].into_iter().collect(),
        allow_hosts: ["93.184.216.34:53".to_owned()].into_iter().collect(),
        ..Default::default()
    };
    let outbound_checker = PermissionChecker::new(
        PermissionGrant::compile(
            "demo.udp_client",
            &entitlements,
            None,
            &outbound_policy,
            dirs.clone(),
        )
        .expect("compile outbound grant"),
    );
    let allowed_reply = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)), 53);
    assert!(check_wasi_socket_addr(
        &outbound_checker,
        allowed_reply,
        SocketAddrUse::UdpReceive
    ));
    assert!(!check_wasi_socket_addr(
        &outbound_checker,
        public_peer,
        SocketAddrUse::UdpReceive
    ));

    // 3. Trusted preset and bare `net:listen` without concrete targets deny `TcpAccept`.
    let trusted_checker = PermissionChecker::new(
        PermissionGrant::compile(
            "demo.trusted_no_listen",
            &entitlements,
            None,
            &PermissionPolicyConfig {
                preset: PermissionPreset::Trusted,
                ..Default::default()
            },
            dirs.clone(),
        )
        .expect("compile trusted grant"),
    );
    assert!(!check_wasi_socket_addr(
        &trusted_checker,
        public_peer,
        SocketAddrUse::TcpAccept
    ));

    let bare_listen_checker = PermissionChecker::new(
        PermissionGrant::compile(
            "demo.bare_listen",
            &entitlements,
            None,
            &PermissionPolicyConfig {
                preset: PermissionPreset::Standard,
                allow: ["net:listen".to_owned()].into_iter().collect(),
                ..Default::default()
            },
            dirs,
        )
        .expect("compile bare listen grant"),
    );
    assert!(!check_wasi_socket_addr(
        &bare_listen_checker,
        public_peer,
        SocketAddrUse::TcpAccept
    ));
    assert!(!check_wasi_socket_addr(
        &bare_listen_checker,
        public_peer,
        SocketAddrUse::UdpReceive
    ));
}

#[test]
fn trusted_preset_with_empty_granted_hosts_fails_closed_for_wasi_outbound_sockets() {
    let root = tempfile::tempdir().expect("create temp dir");
    let dirs = ContainerDirs {
        data_dir: root.path().join("data"),
        cache_dir: root.path().join("cache"),
        tmp_dir: root.path().join("tmp"),
    };
    let entitlements = PermissionEntitlements {
        schema_version: 1,
        defines: vec![],
        required: vec![],
        optional: vec![],
    };
    let policy = PermissionPolicyConfig {
        preset: PermissionPreset::Trusted,
        ..Default::default()
    };
    let grant =
        PermissionGrant::compile("demo.trusted_empty", &entitlements, None, &policy, dirs)
            .expect("compile trusted grant");
    assert!(grant.granted_hosts().is_empty());
    let checker = PermissionChecker::new(grant);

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

#[test]
fn unbindable_listen_entries_and_non_ip_hosts_do_not_unlock_wasi_accept_or_ephemeral_bind() {
    let root = tempfile::tempdir().expect("create temp dir");
    let dirs = ContainerDirs {
        data_dir: root.path().join("data"),
        cache_dir: root.path().join("cache"),
        tmp_dir: root.path().join("tmp"),
    };
    let entitlements = PermissionEntitlements {
        schema_version: 1,
        defines: vec![],
        required: vec![],
        optional: vec![],
    };
    let public_peer = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)), 54_321);
    let unspec_v4 = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0);

    // Private listen target without `allow_private_listen` cannot unlock TcpAccept/UdpReceive.
    let unbindable_private = PermissionChecker::new(
        PermissionGrant::compile(
            "demo.unbindable_private",
            &entitlements,
            None,
            &PermissionPolicyConfig {
                preset: PermissionPreset::Standard,
                allow: ["net:listen:127.0.0.1:8080".to_owned()].into_iter().collect(),
                allow_private_listen: false,
                ..Default::default()
            },
            dirs.clone(),
        )
        .expect("compile grant"),
    );
    assert!(!check_wasi_socket_addr(
        &unbindable_private,
        public_peer,
        SocketAddrUse::TcpAccept
    ));
    assert!(!check_wasi_socket_addr(
        &unbindable_private,
        public_peer,
        SocketAddrUse::UdpReceive
    ));

    // Listen target blocked by `deny_hosts` cannot unlock TcpAccept/UdpReceive.
    let denied_listen = PermissionChecker::new(
        PermissionGrant::compile(
            "demo.denied_listen",
            &entitlements,
            None,
            &PermissionPolicyConfig {
                preset: PermissionPreset::Standard,
                allow: ["net:listen:93.184.216.34:8080".to_owned()]
                    .into_iter()
                    .collect(),
                deny_hosts: ["93.184.216.34:8080".to_owned()].into_iter().collect(),
                ..Default::default()
            },
            dirs.clone(),
        )
        .expect("compile grant"),
    );
    assert!(!check_wasi_socket_addr(
        &denied_listen,
        public_peer,
        SocketAddrUse::TcpAccept
    ));
    assert!(!check_wasi_socket_addr(
        &denied_listen,
        public_peer,
        SocketAddrUse::UdpReceive
    ));

    // Hostname-only `net:listen:<host>` cannot unlock raw-socket TcpAccept/UdpReceive.
    let hostname_listen = PermissionChecker::new(
        PermissionGrant::compile(
            "demo.hostname_listen",
            &entitlements,
            None,
            &PermissionPolicyConfig {
                preset: PermissionPreset::Standard,
                allow: ["net:listen:api.example.com:8080".to_owned()]
                    .into_iter()
                    .collect(),
                ..Default::default()
            },
            dirs.clone(),
        )
        .expect("compile grant"),
    );
    assert!(!check_wasi_socket_addr(
        &hostname_listen,
        public_peer,
        SocketAddrUse::TcpAccept
    ));
    assert!(!check_wasi_socket_addr(
        &hostname_listen,
        public_peer,
        SocketAddrUse::UdpReceive
    ));

    // Hostname-only `allow_hosts` cannot unlock raw-socket ephemeral TcpBind/UdpBind.
    let hostname_only = PermissionChecker::new(
        PermissionGrant::compile(
            "demo.hostname_only",
            &entitlements,
            None,
            &PermissionPolicyConfig {
                preset: PermissionPreset::Standard,
                allow: ["net:connect".to_owned()].into_iter().collect(),
                allow_hosts: ["api.example.com:443".to_owned()].into_iter().collect(),
                ..Default::default()
            },
            dirs,
        )
        .expect("compile grant"),
    );
    assert!(!check_wasi_socket_addr(
        &hostname_only,
        unspec_v4,
        SocketAddrUse::TcpBind
    ));
    assert!(!check_wasi_socket_addr(
        &hostname_only,
        unspec_v4,
        SocketAddrUse::UdpBind
    ));
}

#[test]
fn portless_listen_grant_with_single_port_denial_still_allows_accept_on_other_ports() {
    let root = tempfile::tempdir().expect("create temp dir");
    let dirs = ContainerDirs {
        data_dir: root.path().join("data"),
        cache_dir: root.path().join("cache"),
        tmp_dir: root.path().join("tmp"),
    };
    let entitlements = PermissionEntitlements {
        schema_version: 1,
        defines: vec![],
        required: vec![],
        optional: vec![],
    };
    let public_peer = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)), 54_321);
    let allowed_listen = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)), 9090);
    let denied_listen = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)), 8080);

    let checker = PermissionChecker::new(
        PermissionGrant::compile(
            "demo.portless_listen_partial_deny",
            &entitlements,
            None,
            &PermissionPolicyConfig {
                preset: PermissionPreset::Standard,
                allow: ["net:listen:93.184.216.34".to_owned()].into_iter().collect(),
                deny: ["net:listen:93.184.216.34:8080".to_owned()]
                    .into_iter()
                    .collect(),
                ..Default::default()
            },
            dirs.clone(),
        )
        .expect("compile grant"),
    );

    assert!(check_wasi_socket_addr(
        &checker,
        allowed_listen,
        SocketAddrUse::TcpBind
    ));
    assert!(check_wasi_socket_addr(
        &checker,
        allowed_listen,
        SocketAddrUse::TcpListen
    ));
    assert!(!check_wasi_socket_addr(
        &checker,
        denied_listen,
        SocketAddrUse::TcpBind
    ));
    assert!(check_wasi_socket_addr(
        &checker,
        public_peer,
        SocketAddrUse::TcpAccept
    ));
    assert!(check_wasi_socket_addr(
        &checker,
        public_peer,
        SocketAddrUse::UdpReceive
    ));

    // Exact-port denial shadowing the only listen grant must still block TcpAccept/UdpReceive.
    let fully_shadowed = PermissionChecker::new(
        PermissionGrant::compile(
            "demo.fully_shadowed_listen",
            &entitlements,
            None,
            &PermissionPolicyConfig {
                preset: PermissionPreset::Standard,
                allow: ["net:listen:93.184.216.34:8080".to_owned()]
                    .into_iter()
                    .collect(),
                deny: ["net:listen:93.184.216.34:8080".to_owned()]
                    .into_iter()
                    .collect(),
                ..Default::default()
            },
            dirs,
        )
        .expect("compile grant"),
    );
    assert!(!check_wasi_socket_addr(
        &fully_shadowed,
        public_peer,
        SocketAddrUse::TcpAccept
    ));
    assert!(!check_wasi_socket_addr(
        &fully_shadowed,
        public_peer,
        SocketAddrUse::UdpReceive
    ));
}
