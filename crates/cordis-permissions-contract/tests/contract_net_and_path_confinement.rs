//! Four-section table-driven network SSRF and zero-allocation path-confinement suite
//! for `cordis-permissions-contract` (`[L0-VERUS]` IPv4, segment, and UTF-16 spec anchors).

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::Path;

use cordis_permissions_contract::{
    HostPortHost, HostPortTarget, canonicalize_ip_addr, confined_path_equal,
    confined_path_starts_with, confined_path_strip_prefix, confined_segments_starts_with,
    confined_windows_utf16_equal, confined_windows_utf16_starts_with,
    confined_windows_utf16_strip_prefix, is_non_public_ip, is_non_public_ipv4_octets,
    join_slash_segments, parse_net_host_port_target, utf16_unit_confined_ascii_eq,
    windows_utf16_units_equal_case_folded,
};

// === 1. Runner & Rig ===

struct CountingAlloc;

thread_local! {
    static COUNTING_ACTIVE: Cell<bool> = const { Cell::new(false) };
    static THREAD_ALLOCS: Cell<usize> = const { Cell::new(0) };
}

// SAFETY: Forwards every allocation directly to `std::alloc::System` while counting
// heap allocations strictly on the thread that armed `COUNTING_ACTIVE`.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = COUNTING_ACTIVE.try_with(|active| {
            if active.get() {
                let _ = THREAD_ALLOCS.try_with(|count| count.set(count.get() + 1));
            }
        });
        // SAFETY: Delegated verbatim to `System::alloc`.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: Delegated verbatim to `System::dealloc`.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL_ALLOC: CountingAlloc = CountingAlloc;

fn measure_allocations<R>(f: impl FnOnce() -> R) -> (usize, R) {
    COUNTING_ACTIVE.with(|active| active.set(false));
    THREAD_ALLOCS.with(|count| count.set(0));
    COUNTING_ACTIVE.with(|active| active.set(true));
    let out = f();
    COUNTING_ACTIVE.with(|active| active.set(false));
    let allocs = THREAD_ALLOCS.with(Cell::get);
    (allocs, out)
}

struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    const fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
}

fn assert_no_table_failures(suite_name: &str, failures: &[String]) {
    assert!(
        failures.is_empty(),
        "{suite_name} failed ({} row(s)):\n  {}",
        failures.len(),
        failures.join("\n  ")
    );
}

#[derive(Clone, Copy, Debug)]
struct NonPublicIpv4SpecAnchorCase {
    name: &'static str,
    octets: [u8; 4],
    expected_non_public: bool,
}

#[derive(Clone, Copy, Debug)]
struct ConfinedSegmentsSpecAnchorCase {
    name: &'static str,
    path_segments: &'static [&'static [u8]],
    root_segments: &'static [&'static [u8]],
    expected_confined: bool,
}

#[derive(Clone, Copy, Debug)]
struct Utf16SurrogateSpecAnchorCase {
    name: &'static str,
    left: &'static [u16],
    right: &'static [u16],
    expected_equal: bool,
}

#[derive(Clone, Copy, Debug)]
struct HostPortCase {
    name: &'static str,
    raw: &'static str,
    expected_port: Option<u16>,
    expected_domain: Option<&'static str>,
    expected_ip: Option<IpAddr>,
}

#[derive(Clone, Copy, Debug)]
struct NonPublicIpCase {
    name: &'static str,
    addr: &'static str,
    expected_non_public: bool,
    expected_canonical_v4: Option<Ipv4Addr>,
}

#[derive(Clone, Copy, Debug)]
struct ConfinedPrefixAlgebraCase {
    name: &'static str,
    path_utf16: &'static [u16],
    root_utf16: &'static [u16],
    expected_starts_with: bool,
    expected_equal: bool,
    expected_remainder: Option<&'static [u16]>,
}

// === 2. Positive & Single-Field Perturbation Table ===

const NON_PUBLIC_IPV4_SPEC_ANCHOR_CASES: &[NonPublicIpv4SpecAnchorCase] = &[
    NonPublicIpv4SpecAnchorCase {
        name: "this_network_zero",
        octets: [0, 0, 0, 0],
        expected_non_public: true,
    },
    NonPublicIpv4SpecAnchorCase {
        name: "rfc1918_10_slash_8",
        octets: [10, 255, 0, 1],
        expected_non_public: true,
    },
    NonPublicIpv4SpecAnchorCase {
        name: "cgnat_lower_bound",
        octets: [100, 64, 0, 0],
        expected_non_public: true,
    },
    NonPublicIpv4SpecAnchorCase {
        name: "cgnat_upper_bound",
        octets: [100, 127, 255, 255],
        expected_non_public: true,
    },
    NonPublicIpv4SpecAnchorCase {
        name: "public_below_cgnat",
        octets: [100, 63, 255, 255],
        expected_non_public: false,
    },
    NonPublicIpv4SpecAnchorCase {
        name: "public_above_cgnat",
        octets: [100, 128, 0, 0],
        expected_non_public: false,
    },
    NonPublicIpv4SpecAnchorCase {
        name: "loopback_127",
        octets: [127, 0, 0, 1],
        expected_non_public: true,
    },
    NonPublicIpv4SpecAnchorCase {
        name: "cloud_metadata_link_local",
        octets: [169, 254, 169, 254],
        expected_non_public: true,
    },
    NonPublicIpv4SpecAnchorCase {
        name: "rfc1918_172_lower_bound",
        octets: [172, 16, 0, 1],
        expected_non_public: true,
    },
    NonPublicIpv4SpecAnchorCase {
        name: "rfc1918_172_upper_bound",
        octets: [172, 31, 255, 254],
        expected_non_public: true,
    },
    NonPublicIpv4SpecAnchorCase {
        name: "public_172_below",
        octets: [172, 15, 255, 255],
        expected_non_public: false,
    },
    NonPublicIpv4SpecAnchorCase {
        name: "public_172_above",
        octets: [172, 32, 0, 0],
        expected_non_public: false,
    },
    NonPublicIpv4SpecAnchorCase {
        name: "rfc1918_192_168",
        octets: [192, 168, 1, 1],
        expected_non_public: true,
    },
    NonPublicIpv4SpecAnchorCase {
        name: "benchmarking_198_18",
        octets: [198, 19, 255, 255],
        expected_non_public: true,
    },
    NonPublicIpv4SpecAnchorCase {
        name: "multicast_224",
        octets: [224, 0, 0, 1],
        expected_non_public: true,
    },
    NonPublicIpv4SpecAnchorCase {
        name: "reserved_240_and_broadcast_255",
        octets: [240, 0, 0, 1],
        expected_non_public: true,
    },
    NonPublicIpv4SpecAnchorCase {
        name: "limited_broadcast_255",
        octets: [255, 255, 255, 255],
        expected_non_public: true,
    },
    NonPublicIpv4SpecAnchorCase {
        name: "public_cloudflare_dns",
        octets: [1, 1, 1, 1],
        expected_non_public: false,
    },
];

const CONFINED_SEGMENTS_SPEC_ANCHOR_CASES: &[ConfinedSegmentsSpecAnchorCase] = &[
    ConfinedSegmentsSpecAnchorCase {
        name: "exact_equal_root",
        path_segments: &[b"var", b"data"],
        root_segments: &[b"var", b"data"],
        expected_confined: true,
    },
    ConfinedSegmentsSpecAnchorCase {
        name: "strict_child_beneath_root",
        path_segments: &[b"var", b"data", b"sub", b"leaf.json"],
        root_segments: &[b"var", b"data"],
        expected_confined: true,
    },
    ConfinedSegmentsSpecAnchorCase {
        name: "empty_root_matches_any",
        path_segments: &[b"data"],
        root_segments: &[],
        expected_confined: true,
    },
    ConfinedSegmentsSpecAnchorCase {
        name: "empty_both_matches",
        path_segments: &[],
        root_segments: &[],
        expected_confined: true,
    },
    ConfinedSegmentsSpecAnchorCase {
        name: "sibling_prefix_collision_data_vs_database",
        path_segments: &[b"var", b"database", b"leaf"],
        root_segments: &[b"var", b"data"],
        expected_confined: false,
    },
    ConfinedSegmentsSpecAnchorCase {
        name: "shorter_parent_of_root_rejected",
        path_segments: &[b"var"],
        root_segments: &[b"var", b"data"],
        expected_confined: false,
    },
    ConfinedSegmentsSpecAnchorCase {
        name: "empty_path_non_empty_root_rejected",
        path_segments: &[],
        root_segments: &[b"data"],
        expected_confined: false,
    },
    ConfinedSegmentsSpecAnchorCase {
        name: "first_segment_mismatch",
        path_segments: &[b"etc", b"data"],
        root_segments: &[b"var", b"data"],
        expected_confined: false,
    },
    ConfinedSegmentsSpecAnchorCase {
        name: "case_sensitive_byte_mismatch",
        path_segments: &[b"var", b"Data"],
        root_segments: &[b"var", b"data"],
        expected_confined: false,
    },
    ConfinedSegmentsSpecAnchorCase {
        name: "intra_segment_double_dot_exact_match",
        path_segments: &[b"data", b"foo..bar"],
        root_segments: &[b"data"],
        expected_confined: true,
    },
];

const UTF16_SURROGATE_SPEC_ANCHOR_CASES: &[Utf16SurrogateSpecAnchorCase] = &[
    Utf16SurrogateSpecAnchorCase {
        name: "ascii_case_fold_match",
        left: &[b'D' as u16, b'a' as u16, b'T' as u16, b'a' as u16],
        right: &[b'd' as u16, b'A' as u16, b't' as u16, b'A' as u16],
        expected_equal: true,
    },
    Utf16SurrogateSpecAnchorCase {
        name: "identical_unpaired_high_surrogate",
        left: &[b'f' as u16, 0xD800],
        right: &[b'F' as u16, 0xD800],
        expected_equal: true,
    },
    Utf16SurrogateSpecAnchorCase {
        name: "distinct_unpaired_high_surrogates_never_alias",
        left: &[b'f' as u16, 0xD800],
        right: &[b'f' as u16, 0xD801],
        expected_equal: false,
    },
    Utf16SurrogateSpecAnchorCase {
        name: "unpaired_high_vs_replacement_char_never_alias",
        left: &[0xD800],
        right: &[0xFFFD],
        expected_equal: false,
    },
    Utf16SurrogateSpecAnchorCase {
        name: "identical_unpaired_low_surrogate",
        left: &[0xDC00, b'x' as u16],
        right: &[0xDC00, b'X' as u16],
        expected_equal: true,
    },
    Utf16SurrogateSpecAnchorCase {
        name: "distinct_unpaired_low_surrogates_never_alias",
        left: &[0xDC00],
        right: &[0xDFFF],
        expected_equal: false,
    },
    Utf16SurrogateSpecAnchorCase {
        name: "high_vs_low_surrogate_never_alias",
        left: &[0xD800],
        right: &[0xDC00],
        expected_equal: false,
    },
    Utf16SurrogateSpecAnchorCase {
        name: "ascii_bracket_at_boundary_no_false_fold",
        left: &[b'[' as u16],
        right: &[b'{' as u16],
        expected_equal: false,
    },
    Utf16SurrogateSpecAnchorCase {
        name: "ascii_at_sign_vs_backtick_no_false_fold",
        left: &[b'@' as u16],
        right: &[b'`' as u16],
        expected_equal: false,
    },
    Utf16SurrogateSpecAnchorCase {
        name: "length_mismatch_rejected",
        left: &[b'a' as u16, b'b' as u16],
        right: &[b'a' as u16],
        expected_equal: false,
    },
];

#[test]
fn verus_net_and_path_spec_anchor_tables_hold() {
    let mut failures = Vec::new();

    for row in NON_PUBLIC_IPV4_SPEC_ANCHOR_CASES {
        let got = is_non_public_ipv4_octets(row.octets);
        let got_ip = is_non_public_ip(IpAddr::V4(Ipv4Addr::from(row.octets)));
        if got != row.expected_non_public || got_ip != row.expected_non_public {
            failures.push(format!(
                "IPV4 [{}] {:?}: octets={got}, ip={got_ip}, expected={}",
                row.name, row.octets, row.expected_non_public
            ));
        }
    }

    for row in CONFINED_SEGMENTS_SPEC_ANCHOR_CASES {
        let got = confined_segments_starts_with(row.path_segments, row.root_segments);
        if got != row.expected_confined {
            failures.push(format!(
                "SEGMENTS [{}]: got={got}, expected={}",
                row.name, row.expected_confined
            ));
        }
    }

    for row in UTF16_SURROGATE_SPEC_ANCHOR_CASES {
        let got = utf16_unit_confined_ascii_eq(row.left, row.right);
        let got_full = windows_utf16_units_equal_case_folded(row.left, row.right);
        if got != row.expected_equal || got_full != row.expected_equal {
            failures.push(format!(
                "UTF16 [{}]: verus_core={got}, full={got_full}, expected={}",
                row.name, row.expected_equal
            ));
        }
    }

    assert_no_table_failures("verus_net_and_path_spec_anchors", &failures);
}

// === 3. Boundary & Fail-Closed Table ===

impl HostPortCase {
    const fn reject(name: &'static str, raw: &'static str) -> Self {
        Self {
            name,
            raw,
            expected_port: None,
            expected_domain: None,
            expected_ip: None,
        }
    }
}

const HOST_PORT_CASES: &[HostPortCase] = &[
    HostPortCase {
        name: "domain_https",
        raw: "Api.Example.COM.:443",
        expected_port: Some(443),
        expected_domain: Some("api.example.com"),
        expected_ip: None,
    },
    HostPortCase {
        name: "ipv4_min_port",
        raw: "127.0.0.1:1",
        expected_port: Some(1),
        expected_domain: None,
        expected_ip: Some(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))),
    },
    HostPortCase {
        name: "ipv6_max_port",
        raw: "[::1]:65535",
        expected_port: Some(65535),
        expected_domain: None,
        expected_ip: Some(IpAddr::V6(Ipv6Addr::LOCALHOST)),
    },
    HostPortCase {
        name: "ipv4_mapped_ipv6_canonicalized",
        raw: "[::ffff:127.0.0.1]:9000",
        expected_port: Some(9000),
        expected_domain: None,
        expected_ip: Some(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))),
    },
    HostPortCase::reject("zero_port_rejected", "api.example.com:0"),
    HostPortCase::reject("overflow_port_rejected", "api.example.com:65536"),
    HostPortCase::reject("plus_port_rejected", "api.example.com:+80"),
    HostPortCase::reject("wildcard_host_rejected", "*.example.com:443"),
    HostPortCase::reject("unbracketed_ipv6_rejected", "::1:8080"),
    HostPortCase::reject("bracketed_ipv6_missing_port_rejected", "[::1]"),
    HostPortCase::reject("domain_missing_port_rejected", "api.example.com"),
    HostPortCase::reject("domain_invalid_char_rejected", "api$bad.example.com:443"),
    HostPortCase::reject("empty_brackets_rejected", "[]:8080"),
    HostPortCase::reject("numeric_shorthand_ipv4_rejected", "127.1:8080"),
    HostPortCase::reject("hex_ipv4_lower_rejected", "0x7f.0.0.1:8080"),
    HostPortCase::reject("hex_ipv4_upper_rejected", "0X7F.0.0.1:8080"),
    HostPortCase::reject("url_path_rejected", "api.example.com/v1:443"),
    HostPortCase::reject("backslash_host_rejected", "api\\example.com:443"),
    HostPortCase::reject("padded_whitespace_rejected", " api.example.com:443 "),
    HostPortCase::reject("userinfo_rejected", "admin@api.example.com:443"),
    HostPortCase::reject("leading_dot_domain_rejected", ".example.com:443"),
    HostPortCase::reject("double_dot_domain_rejected", "api..example.com:443"),
];

impl NonPublicIpCase {
    const fn row(
        name: &'static str,
        addr: &'static str,
        expected_non_public: bool,
        expected_canonical_v4: Option<Ipv4Addr>,
    ) -> Self {
        Self {
            name,
            addr,
            expected_non_public,
            expected_canonical_v4,
        }
    }

    const fn v4(name: &'static str, addr: &'static str, non_pub: bool, o: [u8; 4]) -> Self {
        Self::row(
            name,
            addr,
            non_pub,
            Some(Ipv4Addr::new(o[0], o[1], o[2], o[3])),
        )
    }

    const fn v6(name: &'static str, addr: &'static str, expected_non_public: bool) -> Self {
        Self::row(name, addr, expected_non_public, None)
    }
}

const IP_CLASSIFICATION_CASES: &[NonPublicIpCase] = &[
    NonPublicIpCase::v4("v4_public_google_dns", "8.8.8.8", false, [8, 8, 8, 8]),
    NonPublicIpCase::v4("v4_ietf_protocol", "192.0.0.8", true, [192, 0, 0, 8]),
    NonPublicIpCase::v4("v4_public_192_0_1", "192.0.1.1", false, [192, 0, 1, 1]),
    NonPublicIpCase::v4("v4_testnet1", "192.0.2.1", true, [192, 0, 2, 1]),
    NonPublicIpCase::v4("v4_testnet2", "198.51.100.1", true, [198, 51, 100, 1]),
    NonPublicIpCase::v4("v4_testnet3", "203.0.113.1", true, [203, 0, 113, 1]),
    NonPublicIpCase::v4("v4_reserved_240", "240.0.0.1", true, [240, 0, 0, 1]),
    NonPublicIpCase::v4(
        "v4_broadcast",
        "255.255.255.255",
        true,
        [255, 255, 255, 255],
    ),
    NonPublicIpCase::v6("v6_public_cloudflare", "2606:4700:4700::1111", false),
    NonPublicIpCase::v6("v6_public_google", "2001:4860:4860::8888", false),
    NonPublicIpCase::v6("v6_loopback", "::1", true),
    NonPublicIpCase::v6("v6_unspecified", "::", true),
    NonPublicIpCase::v6("v6_multicast", "ff02::1", true),
    NonPublicIpCase::v6("v6_ula_fc", "fc00::1", true),
    NonPublicIpCase::v6("v6_ula_fd", "fd12:3456:789a::1", true),
    NonPublicIpCase::v6("v6_below_ula_public", "fbff::1", false),
    NonPublicIpCase::v6("v6_above_ula_public", "fe00::1", false),
    NonPublicIpCase::v6("v6_link_local", "fe80::1", true),
    NonPublicIpCase::v6("v6_below_link_local_public", "fe7f::1", false),
    NonPublicIpCase::v6("v6_site_local_deprecated", "fec0::1", true),
    NonPublicIpCase::v6("v6_discard_only", "100::1", true),
    NonPublicIpCase::v6("v6_discard_outside_64_seg1", "100:1::1", false),
    NonPublicIpCase::v6("v6_discard_outside_64_seg2", "100:0:1::1", false),
    NonPublicIpCase::v6("v6_discard_outside_64_seg3", "100:0:0:1::1", false),
    NonPublicIpCase::v6("v6_nat64_local", "64:ff9b:1::1", true),
    NonPublicIpCase::v6("v6_nat64_outside_seg2", "64:ff9b:2::1", false),
    NonPublicIpCase::v6("v6_nat64_metadata", "64:ff9b::169.254.169.254", true),
    NonPublicIpCase::v6("v6_nat64_public", "64:ff9b::8.8.8.8", false),
    NonPublicIpCase::v6("v6_nat64_nonzero_mid_seg", "64:ff9b:0:0:0:1:a00:1", false),
    NonPublicIpCase::row(
        "v6_mapped_loopback",
        "::ffff:127.0.0.1",
        true,
        Some(Ipv4Addr::LOCALHOST),
    ),
    NonPublicIpCase::row(
        "v6_mapped_public",
        "::ffff:1.1.1.1",
        false,
        Some(Ipv4Addr::new(1, 1, 1, 1)),
    ),
    NonPublicIpCase::v6("v6_compat_private", "::10.0.0.1", true),
    NonPublicIpCase::v6("v6_compat_public", "::8.8.8.8", false),
    NonPublicIpCase::v6("v6_translated_private", "::ffff:0:10.0.0.1", true),
    NonPublicIpCase::v6("v6_translated_public", "::ffff:0:8.8.8.8", false),
    NonPublicIpCase::v6("v6_translated_nonzero_seg5", "::ffff:0:1:a00:1", false),
    NonPublicIpCase::v6("v6_6to4_private", "2002:0a00:0001::1", true),
    NonPublicIpCase::v6("v6_6to4_public", "2002:0808:0808::1", false),
    NonPublicIpCase::v6("v6_teredo", "2001:0000:4136:e378:8000:63bf:3fff:fdd2", true),
    NonPublicIpCase::v6("v6_benchmarking_2001_2", "2001:2::1", true),
    NonPublicIpCase::v6("v6_benchmarking_outside_48", "2001:2:1::1", false),
    NonPublicIpCase::v6("v6_orchid_v1", "2001:10::1", true),
    NonPublicIpCase::v6("v6_orchid_v2", "2001:2f::1", true),
    NonPublicIpCase::v6("v6_outside_orchid_2001_30", "2001:30::1", false),
    NonPublicIpCase::v6("v6_documentation_2001_db8", "2001:db8::42", true),
    NonPublicIpCase::v6("v6_outside_doc_2001_db9", "2001:db9::1", false),
    NonPublicIpCase::v6("v6_documentation_3fff", "3fff:0fff::1", true),
    NonPublicIpCase::v6("v6_outside_doc_3fff_1000", "3fff:1000::1", false),
    NonPublicIpCase::v6("v6_srv6_5f00", "5f00::1", true),
    NonPublicIpCase::v6("v6_outside_srv6_5f01", "5f01::1", false),
];

const fn ascii_utf16<const N: usize>(bytes: &[u8; N]) -> [u16; N] {
    let mut out = [0u16; N];
    let mut i = 0;
    while i < N {
        out[i] = bytes[i] as u16;
        i += 1;
    }
    out
}

const WIN_VERBATIM_CHILD_ARR: [u16; 15] = ascii_utf16(b"\\\\?\\C:\\Data\\Sub");
const WIN_DOS_ROOT_ARR: [u16; 7] = ascii_utf16(b"c:\\data");
const WIN_DOS_SIBLING_ARR: [u16; 11] = ascii_utf16(b"c:\\database");
const WIN_SUB_REM_ARR: [u16; 3] = ascii_utf16(b"Sub");
const WIN_UNC_VERBATIM_ARR: [u16; 16] = ascii_utf16(b"\\\\?\\UNC\\Srv\\Sh\\a");
const WIN_UNC_ROOT_ARR: [u16; 8] = ascii_utf16(b"\\\\srv\\sh");
const WIN_UNC_BAD_EMPTY_SRV_ARR: [u16; 13] = ascii_utf16(b"\\\\?\\UNC\\\\Sh\\a");
const WIN_A_REM_ARR: [u16; 1] = ascii_utf16(b"a");
const WIN_VERBATIM_CHILD: &[u16] = &WIN_VERBATIM_CHILD_ARR;
const WIN_DOS_ROOT: &[u16] = &WIN_DOS_ROOT_ARR;
const WIN_DOS_SIBLING: &[u16] = &WIN_DOS_SIBLING_ARR;
const WIN_SUB_REM: &[u16] = &WIN_SUB_REM_ARR;
const WIN_UNC_VERBATIM: &[u16] = &WIN_UNC_VERBATIM_ARR;
const WIN_UNC_ROOT: &[u16] = &WIN_UNC_ROOT_ARR;
const WIN_UNC_BAD_EMPTY_SRV: &[u16] = &WIN_UNC_BAD_EMPTY_SRV_ARR;
const WIN_A_REM: &[u16] = &WIN_A_REM_ARR;
const WIN_SURROGATE_D800: &[u16] = &[b'c' as u16, b':' as u16, b'\\' as u16, 0xD800];
const WIN_SURROGATE_D801: &[u16] = &[b'C' as u16, b':' as u16, b'\\' as u16, 0xD801];

const WINDOWS_UTF16_CASES: &[ConfinedPrefixAlgebraCase] = &[
    ConfinedPrefixAlgebraCase {
        name: "verbatim_disk_folds_to_dos_root",
        path_utf16: WIN_VERBATIM_CHILD,
        root_utf16: WIN_DOS_ROOT,
        expected_starts_with: true,
        expected_equal: false,
        expected_remainder: Some(WIN_SUB_REM),
    },
    ConfinedPrefixAlgebraCase {
        name: "verbatim_disk_equals_dos_root",
        path_utf16: WIN_VERBATIM_CHILD.split_at(11).0,
        root_utf16: WIN_DOS_ROOT,
        expected_starts_with: true,
        expected_equal: true,
        expected_remainder: Some(&[]),
    },
    ConfinedPrefixAlgebraCase {
        name: "sibling_prefix_data_vs_database_rejected",
        path_utf16: WIN_DOS_SIBLING,
        root_utf16: WIN_DOS_ROOT,
        expected_starts_with: false,
        expected_equal: false,
        expected_remainder: None,
    },
    ConfinedPrefixAlgebraCase {
        name: "verbatim_unc_folds_to_standard_unc",
        path_utf16: WIN_UNC_VERBATIM,
        root_utf16: WIN_UNC_ROOT,
        expected_starts_with: true,
        expected_equal: false,
        expected_remainder: Some(WIN_A_REM),
    },
    ConfinedPrefixAlgebraCase {
        name: "verbatim_unc_empty_server_never_matches_unc_root",
        path_utf16: WIN_UNC_BAD_EMPTY_SRV,
        root_utf16: WIN_UNC_ROOT,
        expected_starts_with: false,
        expected_equal: false,
        expected_remainder: None,
    },
    ConfinedPrefixAlgebraCase {
        name: "identical_unpaired_surrogate_matches",
        path_utf16: WIN_SURROGATE_D800,
        root_utf16: WIN_SURROGATE_D800,
        expected_starts_with: true,
        expected_equal: true,
        expected_remainder: Some(&[]),
    },
    ConfinedPrefixAlgebraCase {
        name: "distinct_unpaired_surrogates_rejected",
        path_utf16: WIN_SURROGATE_D801,
        root_utf16: WIN_SURROGATE_D800,
        expected_starts_with: false,
        expected_equal: false,
        expected_remainder: None,
    },
];

#[test]
fn net_host_ip_and_windows_utf16_boundary_tables_hold() {
    let mut failures = Vec::new();

    for row in HOST_PORT_CASES {
        match HostPortTarget::parse(row.raw) {
            Ok(parsed) => {
                if Some(parsed.port) != row.expected_port {
                    failures.push(format!("HOST_PORT port [{}]: got={:?}", row.name, parsed));
                }
                match (&parsed.host, row.expected_domain, row.expected_ip) {
                    (HostPortHost::Domain(d), Some(exp_d), None) if d == exp_d => {}
                    (HostPortHost::Ip(ip), None, Some(exp_ip)) if *ip == exp_ip => {}
                    _ => failures.push(format!("HOST_PORT host [{}]: got={:?}", row.name, parsed)),
                }
            }
            Err(err) => {
                if row.expected_port.is_some() {
                    failures.push(format!("HOST_PORT unexpected err [{}]: {err}", row.name));
                }
            }
        }
    }

    for row in IP_CLASSIFICATION_CASES {
        let ip: IpAddr = row.addr.parse().expect("valid IP literal");
        if is_non_public_ip(ip) != row.expected_non_public {
            failures.push(format!(
                "IP_CLASS [{}] {}: got={}, expected={}",
                row.name,
                row.addr,
                is_non_public_ip(ip),
                row.expected_non_public
            ));
        }
        let canon = canonicalize_ip_addr(ip);
        if let Some(exp_v4) = row.expected_canonical_v4
            && canon != IpAddr::V4(exp_v4)
        {
            failures.push(format!(
                "IP_CANON [{}]: got={canon}, expected={exp_v4}",
                row.name
            ));
        }
    }

    for row in WINDOWS_UTF16_CASES {
        let got_starts = confined_windows_utf16_starts_with(row.path_utf16, row.root_utf16);
        let got_eq = confined_windows_utf16_equal(row.path_utf16, row.root_utf16);
        let got_rem = confined_windows_utf16_strip_prefix(row.path_utf16, row.root_utf16);
        if got_starts != row.expected_starts_with
            || got_eq != row.expected_equal
            || got_rem != row.expected_remainder
        {
            failures.push(format!(
                "WIN_UTF16 [{}]: starts={got_starts}, eq={got_eq}, rem={got_rem:?}",
                row.name
            ));
        }
    }

    let upper_umlaut: Vec<u16> = "Orden_Ü".encode_utf16().collect();
    let lower_umlaut: Vec<u16> = "orden_ü".encode_utf16().collect();
    if !windows_utf16_units_equal_case_folded(&upper_umlaut, &lower_umlaut) {
        failures.push("non-ASCII UTF-16 case folding failed for U+00DC/U+00FC".to_owned());
    }

    if confined_path_strip_prefix(
        Path::new("/srv/./data/./nested/leaf.txt"),
        Path::new("/srv/data"),
    ) != Some(Path::new("nested/leaf.txt"))
        || confined_path_strip_prefix(Path::new("./foo"), Path::new(".")).map(Path::as_os_str)
            != Some(std::ffi::OsStr::new("foo"))
        || !confined_path_starts_with(Path::new("./data/nested"), Path::new("./data"))
        || confined_path_starts_with(Path::new("/srv/database/leaf.txt"), Path::new("/srv/data"))
        || !confined_path_equal(Path::new("/srv/./data/."), Path::new("/srv/data"))
        || confined_path_equal(Path::new("/srv/data/sub"), Path::new("/srv/data"))
    {
        failures.push("confined_path_* component boundary / CurDir algebra failed".to_owned());
    }

    if join_slash_segments(["", "./locales/", "/en//", ".", "messages.json"])
        != "locales/en/messages.json"
    {
        failures.push("join_slash_segments normalization failed".to_owned());
    }

    assert_no_table_failures("net_host_ip_and_windows_utf16_boundary", &failures);
}

// === 4. Concurrency / SplitMix64 / CountingAlloc Probes ===

#[test]
fn hot_ip_and_path_confinement_predicates_allocate_zero_heap_memory() {
    let path = Path::new("/var/lib/cordis/./plugins/weather/data/./cache.json");
    let root = Path::new("/var/lib/cordis/plugins/weather");
    let v4 = IpAddr::V4(Ipv4Addr::new(100, 64, 12, 9));
    let v6 = IpAddr::V6(Ipv6Addr::new(0x2606, 0x4700, 0x4700, 0, 0, 0, 0, 0x1111));

    let (allocs, ()) = measure_allocations(|| {
        assert!(is_non_public_ip(v4));
        assert!(!is_non_public_ip(v6));
        assert!(confined_path_starts_with(path, root));
        assert_eq!(
            confined_path_strip_prefix(path, root),
            Some(Path::new("data/./cache.json"))
        );
        assert!(confined_path_equal(
            root,
            Path::new("/var/lib/cordis/./plugins/weather")
        ));
        assert!(confined_windows_utf16_starts_with(
            WIN_VERBATIM_CHILD,
            WIN_DOS_ROOT
        ));
    });

    assert_eq!(
        allocs, 0,
        "hot IP and path confinement predicates must perform 0 heap allocations, saw {allocs}"
    );
}

#[test]
fn splitmix64_differential_oracle_matches_verus_utf16_surrogate_confinement() {
    let mut rng = SplitMix64::new(0xC02D_1505_A110_CA7E);

    for _ in 0..512usize {
        let s1 = 0xD800u16 + ((rng.next_u64() as u16) & 0x07FF);
        let s2 = 0xD800u16 + ((rng.next_u64() as u16) & 0x07FF);
        let left = [b'a' as u16, s1, b'Z' as u16];
        let right = [b'A' as u16, s2, b'z' as u16];
        assert_eq!(
            utf16_unit_confined_ascii_eq(&left, &right),
            s1 == s2,
            "surrogate pair ({s1:#06x}, {s2:#06x}) must compare by exact u16 identity"
        );
    }

    assert!(parse_net_host_port_target("api.example.com:443").is_ok());
}
