use super::*;

#[test]
fn unbindable_listen_entries_and_non_ip_hosts_do_not_unlock_wasi_accept_or_ephemeral_bind() {
    let root = tempfile::tempdir().expect("create temp dir");
    let dirs = ContainerDirs::try_new(
        root.path().join("data"),
        root.path().join("cache"),
        root.path().join("tmp"),
    )
    .expect("valid ContainerDirs");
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
                allow: ["net:listen:127.0.0.1:8080".to_owned()]
                    .into_iter()
                    .collect(),
                allow_private_listen: false,
                ..Default::default()
            },
            Some(dirs.clone()),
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
            Some(dirs.clone()),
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
            Some(dirs.clone()),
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
            Some(dirs),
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
    let dirs = ContainerDirs::try_new(
        root.path().join("data"),
        root.path().join("cache"),
        root.path().join("tmp"),
    )
    .expect("valid ContainerDirs");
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
                allow: ["net:listen:93.184.216.34".to_owned()]
                    .into_iter()
                    .collect(),
                deny: ["net:listen:93.184.216.34:8080".to_owned()]
                    .into_iter()
                    .collect(),
                ..Default::default()
            },
            Some(dirs.clone()),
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
            Some(dirs),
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
