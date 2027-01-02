//! Inbound `net:listen` `denied_hosts` enforcement and fast domain parsing equivalence tests.

mod support;

use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr};

use cordis_permissions::{
    NetListenTarget, PermissionPolicyConfig, PermissionPreset, parse_host_rule,
};
use support::PolicyRig;

fn canonical_url_host_reference(raw: &str) -> Option<String> {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }
    if let Ok(ip) = lower.parse::<IpAddr>() {
        return Some(match ip {
            IpAddr::V6(v6) => v6
                .to_ipv4_mapped()
                .map_or(IpAddr::V6(v6), IpAddr::V4)
                .to_string(),
            IpAddr::V4(v4) => v4.to_string(),
        });
    }
    match url::Host::parse(&lower).ok()? {
        url::Host::Ipv4(v4) => Some(v4.to_string()),
        url::Host::Ipv6(v6) => Some(
            v6.to_ipv4_mapped()
                .map_or(IpAddr::V6(v6), IpAddr::V4)
                .to_string(),
        ),
        url::Host::Domain(domain) => {
            let trimmed = domain.trim_end_matches('.');
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        }
    }
}

#[test]
fn net_listen_enforces_denied_hosts_consistently_with_listen_ip_checks() {
    let blocked_ip = IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34));
    let allowed_ip = IpAddr::V4(Ipv4Addr::new(93, 184, 216, 35));
    let mut rig = PolicyRig::new(PermissionPreset::Standard);
    rig.policy = PermissionPolicyConfig {
        preset: PermissionPreset::Standard,
        allow: BTreeSet::from([
            "net:listen:0.0.0.0:8080".to_owned(),
            "net:listen:ingress.example.com:8443".to_owned(),
            "net:listen:allowed.example.com:9443".to_owned(),
        ]),
        deny: BTreeSet::new(),
        allow_hosts: BTreeSet::new(),
        deny_hosts: BTreeSet::from([
            "0.0.0.0:8080".to_owned(),
            "ingress.example.com:8443".to_owned(),
            format!("{blocked_ip}:9443"),
        ]),
        allow_env: BTreeSet::new(),
        allow_paths: BTreeSet::new(),
        allow_private_net: false,
        allow_private_listen: true,
    };
    let checker = rig.build_checker();

    let wild_ip = IpAddr::V4(Ipv4Addr::UNSPECIFIED);
    assert!(!checker.allows_net_listen_ip(wild_ip, Some(8080)));
    assert!(!checker.allows_net_listen(NetListenTarget::new("0.0.0.0:8080")));
    assert!(
        checker
            .check_net_listen(NetListenTarget::new("0.0.0.0").with_port(8080))
            .is_err()
    );

    assert!(!checker.allows_net_listen(NetListenTarget::new("ingress.example.com:8443")));
    assert!(
        checker
            .check_net_listen(NetListenTarget::new("ingress.example.com:8443"))
            .is_err()
    );

    assert!(!checker.allows_net_listen(
        NetListenTarget::new("allowed.example.com:9443").with_resolved_ip(blocked_ip)
    ));
    assert!(
        checker
            .check_net_listen(
                NetListenTarget::new("allowed.example.com:9443").with_resolved_ip(blocked_ip)
            )
            .is_err()
    );

    assert!(checker.allows_net_listen(
        NetListenTarget::new("allowed.example.com:9443").with_resolved_ip(allowed_ip)
    ));
    assert!(
        checker
            .check_net_listen(
                NetListenTarget::new("allowed.example.com:9443").with_resolved_ip(allowed_ip)
            )
            .is_ok()
    );
}

#[test]
fn parse_host_rule_matches_whatwg_url_host_semantics_across_edge_labels() {
    for raw_host in [
        "example.com",
        "api.example.com.",
        "example.com..",
        "a..b",
        ".a.b",
        "-bad.example",
        "bad-.example",
        "a_b.example",
        "edge-1_v2.svc.example.com",
        "_sip._tcp.example.com",
        "localhost",
        "127.1",
        "0x7f.1",
        "xn--bcher-kva.example",
    ] {
        let expected = canonical_url_host_reference(raw_host).map(|h| (h, None));
        assert_eq!(
            parse_host_rule(raw_host),
            expected,
            "fast host parser diverged from canonical url::Host::parse for `{raw_host}`"
        );
        let with_port = format!("{raw_host}:8443");
        let expected_port = canonical_url_host_reference(raw_host).map(|h| (h, Some(8443)));
        assert_eq!(
            parse_host_rule(&with_port),
            expected_port,
            "fast host:port parser diverged from canonical url::Host::parse for `{with_port}`"
        );
    }
}
