//! End-to-end Wasmtime WASI filesystem, env allowlist, and outbound SSRF/network permission tests (#275 & #276).

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;

use cordis_executor::{
    build_confined_wasi_ctx, check_wasi_socket_addr, check_wasm_outbound_connect,
    run_permissioned_wasm_probe,
};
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
            PermissionRequirement {
                domain: "fs.read".to_owned(),
                targets: vec!["data".to_owned()],
                reason: LocalizedText::Plain("read data".to_owned()),
                allow_private_ips: false,
            },
            PermissionRequirement {
                domain: "env.read".to_owned(),
                targets: vec!["CORDIS_PUBLIC_FLAG".to_owned()],
                reason: LocalizedText::Plain("read public flag".to_owned()),
                allow_private_ips: false,
            },
            PermissionRequirement {
                domain: "net.connect".to_owned(),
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

    let allowed_path_str = allowed_file.to_string_lossy().to_string();
    let escaped_path_str = escaped_file.to_string_lossy().to_string();

    let wat_src = format!(
        r#"(module
          (import "cordis_host" "fs_read" (func $fs_read (param i32 i32) (result i32)))
          (import "cordis_host" "env_has" (func $env_has (param i32 i32) (result i32)))
          (import "cordis_host" "net_connect" (func $net_connect (param i32 i32 i32 i32) (result i32)))
          (memory (export "memory") 1)
          (data (i32.const 0) "{allowed_path_str}")
          (data (i32.const 256) "{escaped_path_str}")
          (data (i32.const 512) "CORDIS_PUBLIC_FLAG")
          (data (i32.const 560) "AWS_SECRET_ACCESS_KEY")
          (data (i32.const 600) "api.example.com:443")
          (data (i32.const 640) "93.184.216.34")
          (data (i32.const 680) "169.254.169.254")
          (data (i32.const 720) "evil.example.com:443")

          (func (export "probe_fs_ok") (result i32)
            (call $fs_read (i32.const 0) (i32.const {allowed_len})))
          (func (export "probe_fs_escape") (result i32)
            (call $fs_read (i32.const 256) (i32.const {escaped_len})))
          (func (export "probe_env_ok") (result i32)
            (call $env_has (i32.const 512) (i32.const 18)))
          (func (export "probe_env_secret") (result i32)
            (call $env_has (i32.const 560) (i32.const 21)))
          (func (export "probe_net_ok") (result i32)
            (call $net_connect (i32.const 600) (i32.const 19) (i32.const 640) (i32.const 13)))
          (func (export "probe_net_ssrf") (result i32)
            (call $net_connect (i32.const 600) (i32.const 19) (i32.const 680) (i32.const 15)))
          (func (export "probe_net_unlisted") (result i32)
            (call $net_connect (i32.const 720) (i32.const 20) (i32.const 640) (i32.const 13)))
        )"#,
        allowed_len = allowed_path_str.len(),
        escaped_len = escaped_path_str.len(),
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
