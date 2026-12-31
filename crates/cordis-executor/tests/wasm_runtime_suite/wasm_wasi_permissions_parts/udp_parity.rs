use super::*;

#[test]
fn udp_receive_and_strict_listen_grant_parity_are_enforced() {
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
            Some(dirs.clone()),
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
            Some(dirs.clone()),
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
            Some(dirs.clone()),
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
            Some(dirs),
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

