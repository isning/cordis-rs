//! Pure, zero-engine permission contract types, validators, and feature-gated
//! confined filesystem primitives for Cordis plugins.
//!
//! This crate sits at Level 0 of the workspace dependency graph:
//! - Zero internal crate dependencies.
//! - Zero runtime permission-engine dependencies.
//! - `default = []` is 100% pure Rust (`0` `libc`, `0` OS filesystem access) so
//!   proc-macros (`cordis-plugin-macros`), `cordis-plugin-abi`, `cordis-plugin-sdk`,
//!   and `wasm32-unknown-unknown` targets depend on canonical validators and path
//!   confinement algebra without pulling in OS dependencies.
//! - Optional `serde` support for manifest serialization/deserialization.
//! - Optional `fs` support (non-`wasm32` hosts) providing `is_symlink_or_reparse`,
//!   Win32 reparse constants, `windows_final_path_for_file`, and bounded regular-file
//!   readers (`open_regular_file`, `read_open_file_bounded`, `read_regular_file_bounded`).

#![warn(missing_docs)]

#[cfg(verus)]
use vstd::prelude::*;

use std::borrow::Borrow;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;

/// Current schema version for [`PermissionEntitlements`].
pub const PERMISSIONS_SCHEMA_VERSION: u32 = 1;

/// Maximum Unicode scalar value length retained after sanitizing a localized
/// permission display string.
pub const MAX_LOCALIZED_TEXT_CHARS: usize = 256;

/// Maximum UTF-8 byte length of a bounded Cordis identifier (`validate_identifier_256`).
pub const MAX_IDENTIFIER_BYTES: usize = 256;

/// Built-in permission namespaces reserved by the Cordis host and WASI runtime.
///
/// Custom plugin permissions (`<namespace>:<action>`) are rejected if their
/// namespace matches any of these prefixes exactly or starts with `<prefix>.`.
pub const RESERVED_PERMISSION_NAMESPACES: [&str; 9] = [
    "cordis", "fs", "net", "env", "sys", "wasi", "service", "event", "js",
];

// ============================================================================
// Layer 0 Formally Verified Pure Validator & Confinement Cores
// ============================================================================

#[cfg(verus)]
verus! {

/// Specification of allowed ASCII byte classes in a canonical plugin identifier.
pub open spec fn spec_is_plugin_id_byte(b: u8) -> bool {
    (b'a' <= b && b <= b'z')
        || (b'0' <= b && b <= b'9')
        || b == b'.'
        || b == b'_'
        || b == b'-'
}

/// Specification of allowed leading ASCII byte in a canonical plugin identifier.
pub open spec fn spec_is_plugin_id_start(b: u8) -> bool {
    (b'a' <= b && b <= b'z') || (b'0' <= b && b <= b'9')
}

/// Specification predicate asserting no adjacent `..` pair at index `i`.
pub open spec fn spec_no_double_dot_at(bytes: Seq<u8>, i: int) -> bool {
    !(bytes[i] == b'.' && bytes[i + 1] == b'.')
}

/// Complete mathematical specification of a valid canonical plugin identifier byte slice.
pub open spec fn spec_valid_plugin_id_bytes(bytes: Seq<u8>) -> bool {
    1 <= bytes.len()
        && bytes.len() <= 64
        && spec_is_plugin_id_start(bytes[0])
        && bytes[bytes.len() - 1] != b'.'
        && bytes[bytes.len() - 1] != b'-'
        && (forall|i: int| 0 <= i < bytes.len() ==> #[trigger] spec_is_plugin_id_byte(bytes[i]))
        && (forall|i: int|
            0 <= i < bytes.len() - 1 ==> #[trigger] spec_no_double_dot_at(bytes, i))
}

/// Verified byte-level canonical plugin identifier validator (`1..=64` ASCII `[a-z0-9._-]`).
pub fn validate_plugin_id_bytes(bytes: &[u8]) -> (ok: bool)
    ensures
        ok <==> spec_valid_plugin_id_bytes(bytes@),
{
    let n = bytes.len();
    if n == 0 || n > 64 {
        return false;
    }
    let first = bytes[0];
    if !((b'a' <= first && first <= b'z') || (b'0' <= first && first <= b'9')) {
        return false;
    }
    let last = bytes[n - 1];
    if last == b'.' || last == b'-' {
        return false;
    }
    let mut idx: usize = 0;
    while idx < n
        invariant
            0 <= idx <= n,
            n == bytes@.len(),
            1 <= n <= 64,
            spec_is_plugin_id_start(bytes@[0]),
            bytes@[n - 1] != b'.' && bytes@[n - 1] != b'-',
            forall|k: int| 0 <= k < idx ==> #[trigger] spec_is_plugin_id_byte(bytes@[k]),
            forall|k: int| 0 <= k < idx - 1 ==> #[trigger] spec_no_double_dot_at(bytes@, k),
        decreases n - idx,
    {
        let b = bytes[idx];
        let allowed = (b'a' <= b && b <= b'z')
            || (b'0' <= b && b <= b'9')
            || b == b'.'
            || b == b'_'
            || b == b'-';
        if !allowed {
            assert(!spec_is_plugin_id_byte(bytes@[idx as int]));
            return false;
        }
        if idx > 0 && bytes[idx - 1] == b'.' && b == b'.' {
            assert(!spec_no_double_dot_at(bytes@, (idx - 1) as int));
            return false;
        }
        idx += 1;
    }
    true
}

/// Packs four IPv4 octets into their mathematical 32-bit unsigned integer address (`0..2^32`).
pub open spec fn spec_ipv4_to_int(a: u8, b: u8, c: u8, d: u8) -> int {
    (a as int) * 16_777_216 + (b as int) * 65_536 + (c as int) * 256 + (d as int)
}

/// Mathematical CIDR prefix-interval membership `[base, base + 2^(32 - prefix_len))`.
pub open spec fn spec_ipv4_in_cidr(
    addr: int,
    base_a: int,
    base_b: int,
    base_c: int,
    base_d: int,
    span: int,
) -> bool {
    let base = base_a * 16_777_216 + base_b * 65_536 + base_c * 256 + base_d;
    base <= addr && addr < base + span
}

/// Complete mathematical CIDR specification of non-public IPv4 addresses across all 14 RFC blocks.
pub open spec fn spec_is_non_public_ipv4_octets(a: u8, b: u8, c: u8, d: u8) -> bool {
    let addr = spec_ipv4_to_int(a, b, c, d);
    spec_ipv4_in_cidr(addr, 0, 0, 0, 0, 16_777_216)             // 0.0.0.0/8 (RFC 791 "this network")
        || spec_ipv4_in_cidr(addr, 10, 0, 0, 0, 16_777_216)     // 10.0.0.0/8 (RFC 1918)
        || spec_ipv4_in_cidr(addr, 100, 64, 0, 0, 4_194_304)    // 100.64.0.0/10 (RFC 6598 CGNAT)
        || spec_ipv4_in_cidr(addr, 127, 0, 0, 0, 16_777_216)    // 127.0.0.0/8 (RFC 1122 loopback)
        || spec_ipv4_in_cidr(addr, 169, 254, 0, 0, 65_536)      // 169.254.0.0/16 (RFC 3927 link-local / metadata)
        || spec_ipv4_in_cidr(addr, 172, 16, 0, 0, 1_048_576)    // 172.16.0.0/12 (RFC 1918)
        || spec_ipv4_in_cidr(addr, 192, 0, 0, 0, 256)           // 192.0.0.0/24 (RFC 6890 IETF protocol)
        || spec_ipv4_in_cidr(addr, 192, 0, 2, 0, 256)           // 192.0.2.0/24 (RFC 5737 TEST-NET-1)
        || spec_ipv4_in_cidr(addr, 192, 168, 0, 0, 65_536)      // 192.168.0.0/16 (RFC 1918)
        || spec_ipv4_in_cidr(addr, 198, 18, 0, 0, 131_072)      // 198.18.0.0/15 (RFC 2544 benchmarking)
        || spec_ipv4_in_cidr(addr, 198, 51, 100, 0, 256)        // 198.51.100.0/24 (RFC 5737 TEST-NET-2)
        || spec_ipv4_in_cidr(addr, 203, 0, 113, 0, 256)         // 203.0.113.0/24 (RFC 5737 TEST-NET-3)
        || spec_ipv4_in_cidr(addr, 224, 0, 0, 0, 268_435_456)   // 224.0.0.0/4 (RFC 5771 multicast)
        || spec_ipv4_in_cidr(addr, 240, 0, 0, 0, 268_435_456)   // 240.0.0.0/4 (RFC 1112 reserved + broadcast)
}

/// Verified IPv4 non-public address classifier covering loopback, RFC1918, CGNAT, link-local,
/// cloud metadata (`169.254.0.0/16`), documentation, benchmarking, multicast, reserved, and broadcast.
pub fn is_non_public_ipv4_octets(octets: [u8; 4]) -> (non_public: bool)
    ensures
        non_public <==> spec_is_non_public_ipv4_octets(
            octets@[0],
            octets@[1],
            octets@[2],
            octets@[3],
        ),
{
    let a = octets[0];
    let b = octets[1];
    let c = octets[2];
    a == 0
        || a == 10
        || (a == 100 && b >= 64 && b <= 127)
        || a == 127
        || (a == 169 && b == 254)
        || (a == 172 && b >= 16 && b <= 31)
        || (a == 192 && b == 0 && c == 0)
        || (a == 192 && b == 0 && c == 2)
        || (a == 192 && b == 168)
        || (a == 198 && (b == 18 || b == 19))
        || (a == 198 && b == 51 && c == 100)
        || (a == 203 && b == 0 && c == 113)
        || (a >= 224 && a <= 239)
        || a >= 240
}

/// Helper byte-slice equality with biconditional sequence postcondition.
fn slice_bytes_equal(a: &[u8], b: &[u8]) -> (eq: bool)
    ensures
        eq <==> (a@ == b@),
{
    if a.len() != b.len() {
        return false;
    }
    let n = a.len();
    let mut i: usize = 0;
    while i < n
        invariant
            0 <= i <= n,
            n == a@.len(),
            n == b@.len(),
            forall|k: int| 0 <= k < i ==> a@[k] == b@[k],
        decreases n - i,
    {
        if a[i] != b[i] {
            assert(a@[i as int] != b@[i as int]);
            return false;
        }
        i += 1;
    }
    assert(a@ =~= b@);
    true
}

/// Specification predicate asserting segment equality at component index `i`.
pub open spec fn spec_segment_eq_at(path_segs: Seq<&[u8]>, root_segs: Seq<&[u8]>, i: int) -> bool {
    path_segs[i]@ == root_segs[i]@
}

/// Mathematical specification of component-boundary path prefix containment.
pub open spec fn spec_confined_segments_starts_with(
    path_segs: Seq<&[u8]>,
    root_segs: Seq<&[u8]>,
) -> bool {
    root_segs.len() <= path_segs.len()
        && (forall|i: int|
            0 <= i < root_segs.len() ==> #[trigger] spec_segment_eq_at(path_segs, root_segs, i))
}

/// Verified component-boundary prefix containment core (`/data` never matches `/database`).
pub fn confined_segments_starts_with(path_segs: &[&[u8]], root_segs: &[&[u8]]) -> (is_prefix: bool)
    ensures
        is_prefix <==> spec_confined_segments_starts_with(path_segs@, root_segs@),
{
    if root_segs.len() > path_segs.len() {
        return false;
    }
    let m = root_segs.len();
    let mut idx: usize = 0;
    while idx < m
        invariant
            0 <= idx <= m,
            m == root_segs@.len(),
            m <= path_segs@.len(),
            forall|k: int|
                0 <= k < idx ==> #[trigger] spec_segment_eq_at(path_segs@, root_segs@, k),
        decreases m - idx,
    {
        if !slice_bytes_equal(path_segs[idx], root_segs[idx]) {
            assert(!spec_segment_eq_at(path_segs@, root_segs@, idx as int));
            return false;
        }
        idx += 1;
    }
    true
}

/// Specification of ASCII case-folding on UTF-16 code units that preserves exact `u16` identity
/// for unpaired surrogates (`0xD800..=0xDFFF`) instead of collapsing them to `U+FFFD`.
pub open spec fn spec_fold_utf16_ascii_preserve_surrogate(u: u16) -> u16 {
    if 0x0041u16 <= u && u <= 0x005Au16 {
        (u + 32) as u16
    } else {
        u
    }
}

/// Trigger helper for pointwise folded UTF-16 code-unit equality at index `i`.
pub open spec fn spec_utf16_unit_eq_at(a: Seq<u16>, b: Seq<u16>, i: int) -> bool {
    spec_fold_utf16_ascii_preserve_surrogate(a[i])
        == spec_fold_utf16_ascii_preserve_surrogate(b[i])
}

/// Complete specification of ASCII-folded UTF-16 code-unit slice equality preserving surrogates.
pub open spec fn spec_utf16_unit_confined_ascii_eq(a: Seq<u16>, b: Seq<u16>) -> bool {
    a.len() == b.len()
        && (forall|i: int| 0 <= i < a.len() ==> #[trigger] spec_utf16_unit_eq_at(a, b, i))
}

/// Verified UTF-16 code-unit comparator folding ASCII `A..=Z` while requiring exact `u16`
/// equality on unpaired surrogates (`0xD800` vs `0xD801` never alias via `U+FFFD`).
pub fn utf16_unit_confined_ascii_eq(a: &[u16], b: &[u16]) -> (eq: bool)
    ensures
        eq <==> spec_utf16_unit_confined_ascii_eq(a@, b@),
{
    if a.len() != b.len() {
        return false;
    }
    let n = a.len();
    let mut idx: usize = 0;
    while idx < n
        invariant
            0 <= idx <= n,
            n == a@.len(),
            n == b@.len(),
            forall|k: int| 0 <= k < idx ==> #[trigger] spec_utf16_unit_eq_at(a@, b@, k),
        decreases n - idx,
    {
        let ua = a[idx];
        let ub = b[idx];
        let fa: u16 = if 0x0041 <= ua && ua <= 0x005A { ua + 32 } else { ua };
        let fb: u16 = if 0x0041 <= ub && ub <= 0x005A { ub + 32 } else { ub };
        if fa != fb {
            assert(!spec_utf16_unit_eq_at(a@, b@, idx as int));
            return false;
        }
        idx += 1;
    }
    true
}

} // verus!

/// Verified byte-level canonical plugin identifier validator (`1..=64` ASCII `[a-z0-9._-]`).
#[cfg(not(verus))]
#[must_use]
pub fn validate_plugin_id_bytes(bytes: &[u8]) -> bool {
    let n = bytes.len();
    if n == 0 || n > 64 {
        return false;
    }
    let first = bytes[0];
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    let last = bytes[n - 1];
    if last == b'.' || last == b'-' {
        return false;
    }
    let mut idx = 0usize;
    while idx < n {
        let b = bytes[idx];
        let allowed =
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-');
        if !allowed {
            return false;
        }
        if idx > 0 && bytes[idx - 1] == b'.' && b == b'.' {
            return false;
        }
        idx += 1;
    }
    true
}

/// Verified IPv4 non-public address classifier covering loopback, RFC1918, CGNAT, link-local,
/// cloud metadata (`169.254.0.0/16`), documentation, benchmarking, multicast, reserved, and broadcast.
#[cfg(not(verus))]
#[must_use]
pub fn is_non_public_ipv4_octets(octets: [u8; 4]) -> bool {
    let [a, b, c, _] = octets;
    a == 0
        || a == 10
        || (a == 100 && (64..=127).contains(&b))
        || a == 127
        || (a == 169 && b == 254)
        || (a == 172 && (16..=31).contains(&b))
        || (a == 192 && b == 0 && c == 0)
        || (a == 192 && b == 0 && c == 2)
        || (a == 192 && b == 168)
        || (a == 198 && (b == 18 || b == 19))
        || (a == 198 && b == 51 && c == 100)
        || (a == 203 && b == 0 && c == 113)
        || (224..=239).contains(&a)
        || a >= 240
}

/// Verified component-boundary prefix containment core (`/data` never matches `/database`).
#[cfg(not(verus))]
#[must_use]
pub fn confined_segments_starts_with(path_segs: &[&[u8]], root_segs: &[&[u8]]) -> bool {
    if root_segs.len() > path_segs.len() {
        return false;
    }
    let mut idx = 0usize;
    while idx < root_segs.len() {
        if path_segs[idx] != root_segs[idx] {
            return false;
        }
        idx += 1;
    }
    true
}

/// Verified UTF-16 code-unit comparator folding ASCII `A..=Z` while requiring exact `u16`
/// equality on unpaired surrogates (`0xD800` vs `0xD801` never alias via `U+FFFD`).
#[cfg(not(verus))]
#[must_use]
pub fn utf16_unit_confined_ascii_eq(a: &[u16], b: &[u16]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut idx = 0usize;
    while idx < a.len() {
        let ua = a[idx];
        let ub = b[idx];
        let fa = if (0x0041..=0x005A).contains(&ua) {
            ua + 32
        } else {
            ua
        };
        let fb = if (0x0041..=0x005A).contains(&ub) {
            ub + 32
        } else {
            ub
        };
        if fa != fb {
            return false;
        }
        idx += 1;
    }
    true
}

// ============================================================================
// Pure Validators, Network/IP Classifiers & Zero-Alloc Path Confinement Algebra
// ============================================================================

/// Returns `true` if `c` is a Unicode bidirectional override or isolate control scalar.
#[must_use]
pub const fn is_bidi_control(c: char) -> bool {
    matches!(
        c,
        '\u{061C}'
            | '\u{200E}'
            | '\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}'
    )
}

/// Validates a canonical plugin identifier (e.g. `org.example.weather`).
///
/// Rules:
/// - Length `1..=64` ASCII bytes.
/// - Allowed characters: `[a-z0-9._-]`.
/// - Must start with `[a-z0-9]` and must not end with `.` or `-`.
/// - Must not contain `..`.
pub fn validate_plugin_id(id: &str) -> Result<(), &'static str> {
    if validate_plugin_id_bytes(id.as_bytes()) {
        Ok(())
    } else {
        Err(
            "plugin id must be 1..=64 ASCII bytes matching [a-z0-9][a-z0-9._-]* without '..' or trailing '.'/'-'",
        )
    }
}

/// Validates a strict SemVer 2.0.0 version string without leading or trailing whitespace.
pub fn validate_semver_version(version: &str) -> Result<(), &'static str> {
    let (before_build, build_opt) = match version.split_once('+') {
        Some((pre, build)) => (pre, Some(build)),
        None => (version, None),
    };
    let (core, pre_opt) = match before_build.split_once('-') {
        Some((c, pre)) => (c, Some(pre)),
        None => (before_build, None),
    };

    let mut core_parts = core.split('.');
    let (Some(major), Some(minor), Some(patch), None) = (
        core_parts.next(),
        core_parts.next(),
        core_parts.next(),
        core_parts.next(),
    ) else {
        return Err("semver core version must have exact MAJOR.MINOR.PATCH form");
    };
    for num in [major, minor, patch] {
        if !num.bytes().all(|b| b.is_ascii_digit()) {
            return Err("semver numeric component must contain only ASCII digits");
        }
        if num.len() > 1 && num.starts_with('0') {
            return Err("semver numeric component must not have leading zeros");
        }
        if num.parse::<u64>().is_err() {
            return Err("semver numeric component overflows u64");
        }
    }

    if let Some(pre) = pre_opt {
        if pre.is_empty() {
            return Err("semver prerelease identifier must not be empty");
        }
        for ident in pre.split('.') {
            if ident.is_empty()
                || !ident
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            {
                return Err("semver prerelease identifier must match [0-9A-Za-z-]+");
            }
            let all_digits = ident.bytes().all(|b| b.is_ascii_digit());
            if all_digits && ident.len() > 1 && ident.starts_with('0') {
                return Err("numeric semver prerelease identifier must not have leading zeros");
            }
        }
    }

    if let Some(build) = build_opt {
        if build.is_empty() {
            return Err("semver build metadata identifier must not be empty");
        }
        for ident in build.split('.') {
            if ident.is_empty()
                || !ident
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            {
                return Err("semver build metadata identifier must match [0-9A-Za-z-]+");
            }
        }
    }

    Ok(())
}

/// Validates a bounded Cordis identifier (`1..=256` UTF-8 bytes, no leading/trailing
/// whitespace, NUL, control characters, or Unicode bidirectional overrides).
pub fn validate_identifier_256(id: &str) -> Result<(), &'static str> {
    if id.is_empty() || id.len() > MAX_IDENTIFIER_BYTES {
        return Err("identifier must be 1..=256 UTF-8 bytes");
    }
    if id.trim() != id {
        return Err("identifier must not have leading or trailing whitespace");
    }
    if id.contains('\0') || id.chars().any(|c| c.is_control() || is_bidi_control(c)) {
        return Err("identifier must not contain NUL, control characters, or Bidi overrides");
    }
    Ok(())
}

/// Returns `true` if `namespace` is one of the 9 reserved Cordis/WASI
/// permission namespaces (`cordis`, `fs`, `net`, `env`, `sys`, `wasi`,
/// `service`, `event`, `js`) or a sub-namespace (`<reserved>.*`).
#[must_use]
pub fn is_reserved_permission_namespace(namespace: &str) -> bool {
    RESERVED_PERMISSION_NAMESPACES.iter().any(|&reserved| {
        namespace == reserved
            || namespace
                .strip_prefix(reserved)
                .is_some_and(|rest| rest.starts_with('.'))
    })
}

/// Validates a custom plugin-defined permission identifier (`<namespace>:<action>`).
///
/// Rules:
/// - Exactly one `:` separating `<namespace>` and `<action>`.
/// - Both `<namespace>` and `<action>` satisfy [`validate_plugin_id`].
/// - `<namespace>` must not collide with any of the 9 reserved namespaces
///   (`cordis`, `fs`, `net`, `env`, `sys`, `wasi`, `service`, `event`, `js`)
///   or `<reserved>.*`.
pub fn validate_custom_permission_id(id: &str) -> Result<(), &'static str> {
    let Some((namespace, action)) = id.split_once(':') else {
        return Err("custom permission id must have the form `<namespace>:<action>`");
    };
    if action.contains(':') {
        return Err("custom permission id must contain exactly one ':'");
    }
    validate_plugin_id(namespace).map_err(|_| "invalid custom permission namespace")?;
    validate_plugin_id(action).map_err(|_| "invalid custom permission action")?;
    if is_reserved_permission_namespace(namespace) {
        return Err(
            "custom permission namespace is reserved (cordis, fs, net, env, sys, wasi, service, event, js)",
        );
    }
    Ok(())
}

/// Canonicalizes a built-in dot- or colon-separated permission domain name
/// (e.g. `"fs.read"` or `"fs:read"` -> `Some("fs:read")`).
#[must_use]
pub fn canonicalize_builtin_permission_domain(raw_domain: &str) -> Option<&'static str> {
    match raw_domain {
        "fs:read" | "fs.read" => Some("fs:read"),
        "fs:write" | "fs.write" => Some("fs:write"),
        "net:connect" | "net.connect" => Some("net:connect"),
        "net:http" | "net.http" => Some("net:http"),
        "net:https" | "net.https" => Some("net:https"),
        "net:listen" | "net.listen" => Some("net:listen"),
        "net:private" | "net.private" => Some("net:private"),
        "env:read" | "env.read" => Some("env:read"),
        "sys:exec" | "sys.exec" => Some("sys:exec"),
        "sys:native-load" | "sys.native-load" => Some("sys:native-load"),
        "service:call" | "service.call" => Some("service:call"),
        "service:provide" | "service.provide" => Some("service:provide"),
        "event:emit" | "event.emit" => Some("event:emit"),
        "event:subscribe" | "event.subscribe" => Some("event:subscribe"),
        "event:query" | "event.query" => Some("event:query"),
        "event:waterfall" | "event.waterfall" => Some("event:waterfall"),
        "cordis:capability" | "cordis.capability" => Some("cordis:capability"),
        "js:module-import" | "js.module-import" => Some("js:module-import"),
        _ => None,
    }
}

/// Splits a built-in or custom permission ID into `(canonical_domain_or_id, optional_scope)`
/// without allocating when the base domain is built-in or already canonical.
pub fn split_permission_id(raw: &str) -> Option<(std::borrow::Cow<'_, str>, Option<&str>)> {
    if raw.is_empty() || raw.trim() != raw {
        return None;
    }
    if let Some(canon) = canonicalize_builtin_permission_domain(raw) {
        return Some((std::borrow::Cow::Borrowed(canon), None));
    }
    // Match `<ns>.<action>:<scope>` or `<ns>:<action>:<scope>` for built-in domains first.
    if let Some((first, rest)) = raw.split_once(':') {
        if let Some(canon) = canonicalize_builtin_permission_domain(first) {
            return Some((std::borrow::Cow::Borrowed(canon), Some(rest)));
        }
        if let Some((second, scope)) = rest.split_once(':') {
            let candidate_len = first.len() + 1 + second.len();
            if let Some(canon) = canonicalize_builtin_permission_domain(&raw[..candidate_len]) {
                return Some((std::borrow::Cow::Borrowed(canon), Some(scope)));
            }
        }
        return Some((std::borrow::Cow::Borrowed(raw), None));
    }
    None
}

/// Validates a declared permission identifier (built-in unscoped/scoped reserved ID
/// or custom `<namespace>:<action>` ID), rejecting empty strings, leading/trailing
/// whitespace, missing separators, wildcards `*`, unknown reserved-domain actions,
/// and malformed scoped targets.
pub fn validate_declared_permission_id(id: &str) -> Result<(), String> {
    if id.is_empty() {
        return Err("declared permission id must not be empty".to_owned());
    }
    if id.trim() != id {
        return Err(format!(
            "declared permission id '{id}' must not have leading or trailing whitespace"
        ));
    }
    if id.contains('*') || id.chars().any(|c| c.is_control() || is_bidi_control(c)) {
        return Err(format!(
            "declared permission id '{id}' contains forbidden wildcard, NUL, control, or Bidi character"
        ));
    }

    let Some((base, scope_opt)) = split_permission_id(id) else {
        return Err(format!(
            "declared permission id '{id}' must use `<domain>:<action>` syntax"
        ));
    };

    if let Some(canon) = canonicalize_builtin_permission_domain(base.as_ref()) {
        if let Some(scope) = scope_opt {
            if scope.is_empty() || scope.trim() != scope {
                return Err(format!(
                    "declared permission id '{id}' has empty or whitespace-padded target scope"
                ));
            }
            if matches!(canon, "net:private" | "sys:native-load") {
                return Err(format!(
                    "built-in permission '{canon}' does not accept a target scope"
                ));
            } else if matches!(canon, "fs:read" | "fs:write") {
                FsPathTarget::parse(scope)?;
            } else if matches!(
                canon,
                "net:connect" | "net:http" | "net:https" | "net:listen"
            ) {
                parse_net_host_port_target(scope)?;
            } else if canon != "sys:exec" {
                validate_identifier_256(scope)
                    .map_err(|e| format!("invalid target '{scope}' for '{canon}': {e}"))?;
            }
        }
        return Ok(());
    }

    let (ns, _) = id
        .split_once(':')
        .ok_or_else(|| format!("declared permission id '{id}' must contain ':'"))?;
    if is_reserved_permission_namespace(ns) {
        return Err(format!(
            "unknown built-in action in reserved permission namespace: '{id}'"
        ));
    }
    validate_custom_permission_id(id)
        .map_err(|e| format!("invalid declared permission '{id}': {e}"))
}

/// Validates a relative locales directory/file path declared in plugin metadata
/// or `#[cordis_plugin(locales = "...")]`.
///
/// Rejects empty paths, leading or trailing `/` or `\`, duplicate slashes (`//`),
/// `.` and `..` segments, backslashes, colons (Windows drive letters / ADS), NUL
/// bytes, control characters, and Unicode bidirectional overrides while permitting
/// intra-segment consecutive dots (such as `locales/en..US.json`).
pub fn validate_relative_locales_path(path: &str) -> Result<(), &'static str> {
    if path.is_empty() {
        return Err("locales path must not be empty");
    }
    if path.starts_with('/') {
        return Err("locales path must be relative");
    }
    if path.ends_with('/') {
        return Err("locales path must not end with '/'");
    }
    if path.contains('\\') {
        return Err("locales path must use '/' separators and must not contain '\\'");
    }
    if path.contains(':') {
        return Err("locales path must not contain ':'");
    }
    if path.chars().any(|c| c.is_control() || is_bidi_control(c)) {
        return Err("locales path must not contain NUL, control characters, or Bidi overrides");
    }
    for segment in path.split('/') {
        if segment.is_empty() {
            return Err("locales path must not contain empty '//' segments");
        }
        if segment == "." || segment == ".." {
            return Err("locales path must not contain '.' or '..' segments");
        }
    }
    Ok(())
}

/// Validated filesystem target declared in [`PermissionRequirement::FsRead`] or
/// [`PermissionRequirement::FsWrite`].
///
/// Supports both container-relative targets (`data/...`, `cache/...`, `tmp/...`) and
/// operator-granted host paths (including absolute POSIX/Windows roots, normalized via
/// [`Path::components`] without resolving `.` to the host working directory). Unlike
/// [`validate_relative_locales_path`] (which strictly confines bundle-internal asset
/// paths), `FsPathTarget` permits host roots and filenames containing intra-segment
/// consecutive dots (`foo..bar`, `data/snapshot..v2.db`) while rejecting empty/CurDir-only
/// targets, `..` parent traversal segments, wildcards `*`, NUL bytes, control characters,
/// and Unicode Bidi overrides.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct FsPathTarget {
    normalized: PathBuf,
    container: Option<(ContainerDirKind, Option<PathBuf>)>,
}

impl FsPathTarget {
    /// Parses and validates a filesystem requirement target string.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("filesystem target must not be empty".to_owned());
        }
        if trimmed.contains('*')
            || trimmed.contains('\0')
            || trimmed
                .chars()
                .any(|c| c.is_control() || is_bidi_control(c))
        {
            return Err(format!(
                "filesystem target '{raw}' contains forbidden wildcard, control, or Bidi character"
            ));
        }
        if trimmed.split(['/', '\\']).any(|seg| seg == "..") {
            return Err(format!(
                "filesystem target '{raw}' must not contain '..' traversal segments"
            ));
        }

        let input_path = Path::new(trimmed);
        let mut normalized = PathBuf::new();
        let mut normal_segments: Vec<&std::ffi::OsStr> = Vec::new();
        let mut has_root_or_prefix = false;

        for comp in input_path.components() {
            match comp {
                Component::Prefix(p) => {
                    has_root_or_prefix = true;
                    normalized.push(p.as_os_str());
                }
                Component::RootDir => {
                    has_root_or_prefix = true;
                    normalized.push(std::path::MAIN_SEPARATOR_STR);
                }
                Component::CurDir => {}
                Component::ParentDir => {
                    return Err(format!(
                        "filesystem target '{raw}' must not contain '..' traversal segments"
                    ));
                }
                Component::Normal(seg) => {
                    normal_segments.push(seg);
                    normalized.push(seg);
                }
            }
        }

        if normalized.as_os_str().is_empty() {
            return Err(format!(
                "filesystem target '{raw}' must name an explicit directory or file"
            ));
        }

        let container = if !has_root_or_prefix {
            match normal_segments.first().and_then(|s| s.to_str()) {
                Some("data") => Some((
                    ContainerDirKind::Data,
                    non_empty_tail_path(&normal_segments[1..]),
                )),
                Some("cache") => Some((
                    ContainerDirKind::Cache,
                    non_empty_tail_path(&normal_segments[1..]),
                )),
                Some("tmp") => Some((
                    ContainerDirKind::Tmp,
                    non_empty_tail_path(&normal_segments[1..]),
                )),
                _ => None,
            }
        } else {
            None
        };

        Ok(Self {
            normalized,
            container,
        })
    }

    /// Returns the normalized [`Path`] without redundant `.` segments.
    #[must_use]
    pub fn as_path(&self) -> &Path {
        &self.normalized
    }

    /// Consumes `self` and returns the normalized [`PathBuf`].
    #[must_use]
    pub fn into_path_buf(self) -> PathBuf {
        self.normalized
    }

    /// Returns the Display adapter for the normalized target path.
    #[must_use]
    pub fn canonical_display(&self) -> std::path::Display<'_> {
        self.normalized.display()
    }

    /// Returns the matched scoped [`ContainerDirKind`] and optional relative subpath
    /// when this target addresses `"data"`, `"cache"`, or `"tmp"`.
    #[must_use]
    pub fn container(&self) -> Option<(ContainerDirKind, Option<&Path>)> {
        self.container
            .as_ref()
            .map(|(kind, sub)| (*kind, sub.as_deref()))
    }
}

fn non_empty_tail_path(tail: &[&std::ffi::OsStr]) -> Option<PathBuf> {
    if tail.is_empty() {
        return None;
    }
    let mut out = PathBuf::new();
    for seg in tail {
        out.push(seg);
    }
    Some(out)
}

/// Parsed host component of a [`HostPortTarget`].
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum HostPortHost {
    /// Literal IPv4 or IPv6 address (with IPv4-mapped IPv6 unwrapped via [`canonicalize_ip_addr`]).
    Ip(IpAddr),
    /// Lowercase ASCII / DNS hostname without trailing dot.
    Domain(String),
}

/// Validated exact `host:port` or `[ipv6]:port` network endpoint target (`port` in `1..=65535`).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct HostPortTarget {
    /// Parsed IP literal or normalized domain name.
    pub host: HostPortHost,
    /// Non-zero TCP/UDP port (`1..=65535`).
    pub port: u16,
}

impl HostPortTarget {
    /// Parses an exact `host:port` or `[ipv6]:port` target string.
    pub fn parse(target: &str) -> Result<Self, String> {
        parse_net_host_port_target(target)
    }
}

/// Parses and validates an exact `host:port` or `[ipv6]:port` network target.
///
/// Enforces pure ASCII digit ports in `1..=65535` (rejecting `:0` and `:+80`),
/// forbids wildcards `*`, userinfo `@`, path slashes `/` or `\`, whitespace, and
/// malformed numeric IPv4 shorthands (such as `127.1:80` or `0x7f.0.0.1:80`).
pub fn parse_net_host_port_target(target: &str) -> Result<HostPortTarget, String> {
    let (raw_host, port_str, bracketed) = if let Some(rest) = target.strip_prefix('[') {
        let Some((ipv6_str, after)) = rest.split_once("]:") else {
            return Err(format!(
                "IPv6 target '{target}' must use explicit `[ipv6]:port` syntax"
            ));
        };
        (ipv6_str, after, true)
    } else {
        let Some((h, p)) = target.rsplit_once(':') else {
            return Err(format!(
                "network target '{target}' must include an explicit `:port`"
            ));
        };
        (h, p, false)
    };

    if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("network target '{target}' has non-numeric port"));
    }
    let port: u16 = port_str
        .parse()
        .map_err(|_| format!("network target '{target}' has out-of-range port"))?;
    if port == 0 {
        return Err(format!(
            "network target '{target}' port must be in 1..=65535"
        ));
    }

    let host = if bracketed {
        let v6: Ipv6Addr = raw_host
            .parse()
            .map_err(|_| format!("network target '{target}' has invalid bracketed IPv6 literal"))?;
        HostPortHost::Ip(canonicalize_ip_addr(IpAddr::V6(v6)))
    } else if let Ok(v4) = raw_host.parse::<Ipv4Addr>() {
        HostPortHost::Ip(IpAddr::V4(v4))
    } else {
        let trimmed_host = raw_host.trim_end_matches('.');
        if trimmed_host.is_empty() || trimmed_host.starts_with('.') || trimmed_host.contains("..") {
            return Err(format!(
                "network target '{target}' has malformed domain host"
            ));
        }
        let all_numeric_or_hex_labels = trimmed_host.split('.').all(|lbl| {
            !lbl.is_empty()
                && (lbl.bytes().all(|b| b.is_ascii_digit())
                    || lbl
                        .strip_prefix("0x")
                        .or_else(|| lbl.strip_prefix("0X"))
                        .is_some_and(|h| !h.is_empty() && h.bytes().all(|b| b.is_ascii_hexdigit())))
        });
        if all_numeric_or_hex_labels {
            return Err(format!(
                "network target '{target}' uses non-canonical numeric IPv4 notation"
            ));
        }
        if !trimmed_host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
        {
            return Err(format!(
                "network target '{target}' contains invalid ASCII domain character"
            ));
        }
        HostPortHost::Domain(trimmed_host.to_ascii_lowercase())
    };

    Ok(HostPortTarget { host, port })
}

/// Canonicalizes an [`IpAddr`] by unwrapping IPv4-mapped IPv6 addresses
/// (`::ffff:a.b.c.d`) to their canonical [`IpAddr::V4`] representation.
#[must_use]
pub const fn canonicalize_ip_addr(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(v6),
        },
        IpAddr::V4(v4) => IpAddr::V4(v4),
    }
}

/// Returns `true` if `ip` is loopback, RFC1918 private, CGNAT (`100.64.0.0/10`),
/// link-local / cloud metadata (`169.254.0.0/16`), IETF protocol/documentation/benchmarking,
/// multicast, unspecified, reserved/broadcast, IPv6 ULA/link-local/site-local/discard/Teredo/
/// ORCHID/SRv6, or an IPv4-mapped/compatible/translated/NAT64/6to4 address wrapping a non-public IPv4.
#[must_use]
pub fn is_non_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_non_public_ipv4_octets(v4.octets()),
        IpAddr::V6(v6) => is_non_public_v6(v6),
    }
}

const fn ipv4_from_u16_pair(hi: u16, lo: u16) -> Ipv4Addr {
    let [a, b] = hi.to_be_bytes();
    let [c, d] = lo.to_be_bytes();
    Ipv4Addr::new(a, b, c, d)
}

fn is_non_public_v6(ip: Ipv6Addr) -> bool {
    if let Some(mapped) = ip.to_ipv4_mapped() {
        return is_non_public_ipv4_octets(mapped.octets());
    }
    let segs = ip.segments();
    let seg0 = segs[0];
    let seg1 = segs[1];
    if ip.is_multicast()
        || (seg0 & 0xfe00) == 0xfc00
        || (seg0 & 0xffc0) == 0xfe80
        || (seg0 & 0xffc0) == 0xfec0
        || (seg0 == 0x0100 && seg1 == 0 && segs[2] == 0 && segs[3] == 0)
        || (seg0 == 0x0064 && seg1 == 0xff9b && segs[2] == 0x0001)
        || (seg0 == 0x2001 && seg1 == 0x0000)
        || (seg0 == 0x2001 && seg1 == 0x0002 && segs[2] == 0x0000)
        || (seg0 == 0x2001 && (seg1 & 0xfff0) == 0x0010)
        || (seg0 == 0x2001 && (seg1 & 0xfff0) == 0x0020)
        || (seg0 == 0x2001 && seg1 == 0x0db8)
        || (seg0 == 0x3fff && (seg1 & 0xf000) == 0x0000)
        || seg0 == 0x5f00
    {
        return true;
    }
    // Deprecated IPv4-compatible IPv6 (::/96; `::` and `::1` already returned `true` above)
    if segs[0..6] == [0, 0, 0, 0, 0, 0] {
        return is_non_public_ipv4_octets(ipv4_from_u16_pair(segs[6], segs[7]).octets());
    }
    // IPv4-translated (::ffff:0:0:0/96)
    if segs[0..4] == [0, 0, 0, 0] && segs[4] == 0xffff && segs[5] == 0 {
        return is_non_public_ipv4_octets(ipv4_from_u16_pair(segs[6], segs[7]).octets());
    }
    // NAT64 well-known prefix (64:ff9b::/96)
    if seg0 == 0x0064 && seg1 == 0xff9b && segs[2..6] == [0, 0, 0, 0] {
        return is_non_public_ipv4_octets(ipv4_from_u16_pair(segs[6], segs[7]).octets());
    }
    // 6to4 (2002::/16)
    if seg0 == 0x2002 {
        return is_non_public_ipv4_octets(ipv4_from_u16_pair(segs[1], segs[2]).octets());
    }
    false
}

/// Symbolic link / NTFS reparse-point traversal policy for regular-file opening primitives.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SymlinkPolicy {
    /// Allow the OS to resolve symbolic links when opening the target file.
    Follow,
    /// Refuse symbolic links and NTFS reparse points fail-closed (`O_NOFOLLOW` / `FILE_FLAG_OPEN_REPARSE_POINT`).
    NoFollow,
}

/// Joins relative path segments with `'/'`, omitting empty or `'.'` segments without
/// introducing leading, trailing, or duplicate `'/'` separators.
#[must_use]
pub fn join_slash_segments<'a>(segments: impl IntoIterator<Item = &'a str>) -> String {
    let mut out = String::new();
    for raw_seg in segments {
        for sub in raw_seg.split('/') {
            if sub.is_empty() || sub == "." {
                continue;
            }
            if !out.is_empty() {
                out.push('/');
            }
            out.push_str(sub);
        }
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DecodedUtf16Unit {
    Scalar(char),
    UnpairedSurrogate(u16),
}

struct CaseFoldedUtf16Iter<I: Iterator<Item = u16>> {
    decoder: std::char::DecodeUtf16<I>,
    pending_lower: Option<std::char::ToLowercase>,
}

impl<I: Iterator<Item = u16>> CaseFoldedUtf16Iter<I> {
    fn new(units: I) -> Self {
        Self {
            decoder: char::decode_utf16(units),
            pending_lower: None,
        }
    }
}

impl<I: Iterator<Item = u16>> Iterator for CaseFoldedUtf16Iter<I> {
    type Item = DecodedUtf16Unit;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(ref mut lower) = self.pending_lower {
                if let Some(ch) = lower.next() {
                    return Some(DecodedUtf16Unit::Scalar(ch));
                }
                self.pending_lower = None;
            }
            match self.decoder.next()? {
                Ok(ch) => {
                    self.pending_lower = Some(ch.to_lowercase());
                }
                Err(unpaired) => {
                    return Some(DecodedUtf16Unit::UnpairedSurrogate(
                        unpaired.unpaired_surrogate(),
                    ));
                }
            }
        }
    }
}

/// Zero-allocation Windows UTF-16 component comparator that performs full Unicode
/// `char::to_lowercase` case folding on valid UTF-16 scalar values while requiring
/// **exact `u16` equality** on unpaired UTF-16 surrogates (`0xD800` vs `0xD801` or `0xFFFD`
/// never alias).
#[must_use]
pub fn windows_utf16_units_equal_case_folded(a: &[u16], b: &[u16]) -> bool {
    CaseFoldedUtf16Iter::new(a.iter().copied()).eq(CaseFoldedUtf16Iter::new(b.iter().copied()))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WinPathToken<'a> {
    Drive(u8),
    Unc { server: &'a [u16], share: &'a [u16] },
    RootDir,
    ParentDir,
    Normal(&'a [u16]),
}

fn is_win_sep(u: u16) -> bool {
    u == (b'\\' as u16) || u == (b'/' as u16)
}

fn utf16_eq_ascii_lower(u: u16, lower: u8) -> bool {
    u8::try_from(u).is_ok_and(|b| b.to_ascii_lowercase() == lower)
}

fn split_unc_server_share(after: &[u16]) -> Option<(WinPathToken<'_>, &[u16])> {
    let sep1 = after.iter().position(|&u| is_win_sep(u))?;
    let (server, with_sep1) = after.split_at(sep1);
    if server.is_empty() {
        return None;
    }
    let rest1 = &with_sep1[1..];
    let (share, tail) = match rest1.iter().position(|&u| is_win_sep(u)) {
        Some(sep2) => {
            let (sh, with_sep2) = rest1.split_at(sep2);
            (sh, &with_sep2[1..])
        }
        None => (rest1, &[][..]),
    };
    if share.is_empty() {
        return None;
    }
    Some((WinPathToken::Unc { server, share }, tail))
}

fn parse_drive_prefix(raw: &[u16]) -> Option<(WinPathToken<'_>, bool, &[u16])> {
    const COLON: u16 = b':' as u16;
    let &[d, COLON, ref after @ ..] = raw else {
        return None;
    };
    let byte = u8::try_from(d).ok()?;
    if !byte.is_ascii_alphabetic() {
        return None;
    }
    let drive = byte.to_ascii_uppercase();
    if let [sep, rest @ ..] = after
        && is_win_sep(*sep)
    {
        Some((WinPathToken::Drive(drive), true, rest))
    } else {
        Some((WinPathToken::Drive(drive), false, after))
    }
}

fn parse_windows_utf16_tokens(raw: &[u16]) -> (Option<WinPathToken<'_>>, bool, &[u16]) {
    const BS: u16 = b'\\' as u16;
    const QMARK: u16 = b'?' as u16;

    // Verbatim `\\?\UNC\server\share\...` or `\\?\X:...`
    if let [BS, BS, QMARK, BS, after_verbatim @ ..] = raw {
        if let [u, n, c, BS, after_unc @ ..] = after_verbatim
            && utf16_eq_ascii_lower(*u, b'u')
            && utf16_eq_ascii_lower(*n, b'n')
            && utf16_eq_ascii_lower(*c, b'c')
            && let Some((tok, tail)) = split_unc_server_share(after_unc)
        {
            return (Some(tok), true, tail);
        }
        if let Some((tok, has_root, tail)) = parse_drive_prefix(after_verbatim) {
            return (Some(tok), has_root, tail);
        }
    }

    // Standard UNC `\\server\share\...` (excluding `\\?\...` and `\\.\...`)
    if let [s0, s1, after_slashes @ ..] = raw
        && is_win_sep(*s0)
        && is_win_sep(*s1)
    {
        let is_device_ns =
            matches!(after_slashes, [first, ..] if *first == QMARK || *first == (b'.' as u16));
        if !is_device_ns && let Some((tok, tail)) = split_unc_server_share(after_slashes) {
            return (Some(tok), true, tail);
        }
    }

    // Standard drive `X:\...` or `X:...`
    if let Some((tok, has_root, tail)) = parse_drive_prefix(raw) {
        return (Some(tok), has_root, tail);
    }

    if let [first, rest @ ..] = raw
        && is_win_sep(*first)
    {
        return (None, true, rest);
    }
    (None, false, raw)
}

struct WinUtf16Components<'a> {
    prefix: Option<WinPathToken<'a>>,
    has_root: bool,
    tail: &'a [u16],
}

impl<'a> WinUtf16Components<'a> {
    fn new(raw: &'a [u16]) -> Self {
        let (prefix, has_root, tail) = parse_windows_utf16_tokens(raw);
        let mut s = Self {
            prefix,
            has_root,
            tail,
        };
        s.trim_leading_seps_and_curdir();
        s
    }

    fn trim_leading_seps_and_curdir(&mut self) {
        const DOT: u16 = b'.' as u16;
        loop {
            while let [first, rest @ ..] = self.tail
                && is_win_sep(*first)
            {
                self.tail = rest;
            }
            match self.tail {
                [DOT] => {
                    self.tail = &[];
                    break;
                }
                [DOT, sep, rest @ ..] if is_win_sep(*sep) => {
                    self.tail = rest;
                }
                _ => break,
            }
        }
    }

    fn remaining_slice(&self) -> &'a [u16] {
        self.tail
    }
}

impl<'a> Iterator for WinUtf16Components<'a> {
    type Item = WinPathToken<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(p) = self.prefix.take() {
            return Some(p);
        }
        if self.has_root {
            self.has_root = false;
            return Some(WinPathToken::RootDir);
        }
        self.trim_leading_seps_and_curdir();
        if self.tail.is_empty() {
            return None;
        }
        let (seg, rest) = match self.tail.iter().position(|&u| is_win_sep(u)) {
            Some(end) => {
                let (head, with_sep) = self.tail.split_at(end);
                (head, &with_sep[1..])
            }
            None => (self.tail, &[][..]),
        };
        self.tail = rest;
        self.trim_leading_seps_and_curdir();
        const DOT: u16 = b'.' as u16;
        if seg == [DOT, DOT] {
            Some(WinPathToken::ParentDir)
        } else {
            Some(WinPathToken::Normal(seg))
        }
    }
}

fn win_tokens_eq(a: WinPathToken<'_>, b: WinPathToken<'_>) -> bool {
    match (a, b) {
        (WinPathToken::Drive(da), WinPathToken::Drive(db)) => da == db,
        (
            WinPathToken::Unc {
                server: sa,
                share: sha,
            },
            WinPathToken::Unc {
                server: sb,
                share: shb,
            },
        ) => {
            windows_utf16_units_equal_case_folded(sa, sb)
                && windows_utf16_units_equal_case_folded(sha, shb)
        }
        (WinPathToken::RootDir, WinPathToken::RootDir) => true,
        (WinPathToken::ParentDir, WinPathToken::ParentDir) => true,
        (WinPathToken::Normal(na), WinPathToken::Normal(nb)) => {
            windows_utf16_units_equal_case_folded(na, nb)
        }
        _ => false,
    }
}

/// Cross-platform zero-allocation Windows UTF-16 path `strip_prefix` algebra:
/// folds `\\?\C:\` with `C:\` and `\\?\UNC\server\share` with `\\server\share`,
/// skips `.` (`CurDir`) components, enforces strict component boundaries, and compares
/// unpaired UTF-16 surrogates by exact `u16` identity.
#[must_use]
pub fn confined_windows_utf16_strip_prefix<'a>(path: &'a [u16], root: &[u16]) -> Option<&'a [u16]> {
    let mut path_iter = WinUtf16Components::new(path);
    let root_iter = WinUtf16Components::new(root);
    for root_tok in root_iter {
        let path_tok = path_iter.next()?;
        if !win_tokens_eq(path_tok, root_tok) {
            return None;
        }
    }
    if path_iter.prefix.is_some() || path_iter.has_root {
        return None;
    }
    let mut rem = path_iter.remaining_slice();
    while let [head @ .., last] = rem {
        if is_win_sep(*last) {
            rem = head;
        } else {
            break;
        }
    }
    Some(rem)
}

/// Cross-platform zero-allocation Windows UTF-16 path `starts_with` predicate.
#[must_use]
pub fn confined_windows_utf16_starts_with(path: &[u16], root: &[u16]) -> bool {
    confined_windows_utf16_strip_prefix(path, root).is_some()
}

/// Cross-platform zero-allocation Windows UTF-16 path `equal` predicate.
#[must_use]
pub fn confined_windows_utf16_equal(a: &[u16], b: &[u16]) -> bool {
    confined_windows_utf16_strip_prefix(a, b).is_some_and(|rem| rem.is_empty())
}

#[cfg(windows)]
fn os_str_windows_component_eq(a: &std::ffi::OsStr, b: &std::ffi::OsStr) -> bool {
    if let (Some(sa), Some(sb)) = (a.to_str(), b.to_str()) {
        return sa
            .chars()
            .flat_map(char::to_lowercase)
            .eq(sb.chars().flat_map(char::to_lowercase));
    }
    use std::os::windows::ffi::OsStrExt as _;
    CaseFoldedUtf16Iter::new(a.encode_wide()).eq(CaseFoldedUtf16Iter::new(b.encode_wide()))
}

#[cfg(windows)]
fn windows_prefix_eq(a: std::path::Prefix<'_>, b: std::path::Prefix<'_>) -> bool {
    use std::path::Prefix;
    match (a, b) {
        (
            Prefix::Disk(da) | Prefix::VerbatimDisk(da),
            Prefix::Disk(db) | Prefix::VerbatimDisk(db),
        ) => da.eq_ignore_ascii_case(&db),
        (
            Prefix::UNC(sa, sha) | Prefix::VerbatimUNC(sa, sha),
            Prefix::UNC(sb, shb) | Prefix::VerbatimUNC(sb, shb),
        ) => os_str_windows_component_eq(sa, sb) && os_str_windows_component_eq(sha, shb),
        (Prefix::DeviceNS(da), Prefix::DeviceNS(db)) => os_str_windows_component_eq(da, db),
        (Prefix::Verbatim(va), Prefix::Verbatim(vb)) => os_str_windows_component_eq(va, vb),
        _ => false,
    }
}

fn next_non_curdir<'a>(comps: &mut std::path::Components<'a>) -> Option<Component<'a>> {
    loop {
        match comps.next()? {
            Component::CurDir => continue,
            other => return Some(other),
        }
    }
}

fn strip_leading_curdir<'a>(comps: &mut std::path::Components<'a>) {
    loop {
        let mut peek = comps.clone();
        if matches!(peek.next(), Some(Component::CurDir)) {
            *comps = peek;
        } else {
            break;
        }
    }
}

/// Strips `root` from `path` using zero-allocation component iteration:
/// - Skips redundant `.` (`CurDir`) components on both sides.
/// - Enforces strict component boundaries (`/data` never matches `/database`).
/// - On Windows, folds `Disk`/`VerbatimDisk` (`\\?\C:\` vs `c:\`) and `UNC`/`VerbatimUNC`
///   inline, compares valid UTF-8 via zero-alloc `char::to_lowercase`, and compares
///   unpaired UTF-16 surrogates via `encode_wide()` + `char::decode_utf16` requiring
///   exact `Err(u16)` equality without `U+FFFD` aliasing.
#[must_use]
pub fn confined_path_strip_prefix<'a>(path: &'a Path, root: &Path) -> Option<&'a Path> {
    let mut path_comps = path.components();
    let mut root_comps = root.components();

    while let Some(root_comp) = next_non_curdir(&mut root_comps) {
        let path_comp = next_non_curdir(&mut path_comps)?;
        #[cfg(not(windows))]
        let matched = path_comp == root_comp;
        #[cfg(windows)]
        let matched = match (path_comp, root_comp) {
            (Component::Prefix(pa), Component::Prefix(pb)) => {
                windows_prefix_eq(pa.kind(), pb.kind())
            }
            (Component::RootDir, Component::RootDir) => true,
            (Component::ParentDir, Component::ParentDir) => true,
            (Component::Normal(na), Component::Normal(nb)) => os_str_windows_component_eq(na, nb),
            _ => false,
        };
        if !matched {
            return None;
        }
    }

    strip_leading_curdir(&mut path_comps);
    Some(path_comps.as_path())
}

/// Returns `true` if `path` is equal to or strictly confined beneath `root`
/// along component boundaries (zero heap allocations).
#[must_use]
pub fn confined_path_starts_with(path: &Path, root: &Path) -> bool {
    confined_path_strip_prefix(path, root).is_some()
}

/// Returns `true` if `a` and `b` denote the exact same path component sequence
/// under platform confinement equivalence (zero heap allocations).
#[must_use]
pub fn confined_path_equal(a: &Path, b: &Path) -> bool {
    let Some(rem) = confined_path_strip_prefix(a, b) else {
        return false;
    };
    let mut rem_comps = rem.components();
    next_non_curdir(&mut rem_comps).is_none()
}

// ============================================================================
// Pure Permission Contract DTOs & Localized Display Sanitizer
// ============================================================================

/// Sanitizes localized text before rendering in CLI/UI permission prompts.
///
/// - Strips ANSI CSI (`ESC [ ...`) and OSC (`ESC ] ...`) escape sequences.
/// - Strips Unicode Bidi override/isolate controls and zero-width characters.
/// - Collapses `\n`, `\r`, `\t` into single ASCII spaces and drops remaining
///   control characters.
/// - Truncates to [`MAX_LOCALIZED_TEXT_CHARS`] scalar values and trims edges.
#[must_use]
pub fn sanitize_localized_display(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(MAX_LOCALIZED_TEXT_CHARS));
    let mut chars = raw.chars().peekable();
    let mut char_count = 0usize;
    let mut last_was_space = false;

    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for next in chars.by_ref() {
                        if ('@'..='~').contains(&next) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(next) = chars.next() {
                        if next == '\x07' {
                            break;
                        }
                        if next == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
            continue;
        }

        if is_bidi_control(c) || matches!(c, '\u{200B}'..='\u{200D}' | '\u{FEFF}') {
            continue;
        }

        if matches!(c, '\n' | '\r' | '\t') {
            if !last_was_space && !out.is_empty() && char_count < MAX_LOCALIZED_TEXT_CHARS {
                out.push(' ');
                char_count += 1;
                last_was_space = true;
            }
            continue;
        }

        if c.is_control() {
            continue;
        }

        if char_count >= MAX_LOCALIZED_TEXT_CHARS {
            break;
        }

        if c == ' ' {
            if !last_was_space && !out.is_empty() {
                out.push(' ');
                char_count += 1;
                last_was_space = true;
            }
        } else {
            out.push(c);
            char_count += 1;
            last_was_space = false;
        }
    }

    while out.ends_with(' ') {
        out.pop();
    }
    out
}

/// Typed permission identifier (built-in such as `net:https`, `fs:read`,
/// `sys:exec:/usr/bin/git`, or custom `<namespace>:<action>`).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(try_from = "String")
)]
pub struct PermissionId(String);

impl PermissionId {
    /// Constructs a validated [`PermissionId`], rejecting empty strings, NUL
    /// bytes, control characters, and Unicode bidirectional overrides.
    pub fn new(raw: impl Into<String>) -> Result<Self, &'static str> {
        let s = raw.into();
        if s.chars().any(|c| c.is_control() || is_bidi_control(c)) {
            return Err(
                "permission id must not contain NUL, control characters, or Bidi overrides",
            );
        }
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return Err("permission id must not be empty");
        }
        if trimmed.len() == s.len() {
            Ok(Self(s))
        } else {
            Ok(Self(trimmed.to_owned()))
        }
    }

    /// Returns the permission identifier as a string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Consumes the wrapper and returns the inner `String`.
    #[must_use]
    pub fn into_inner(self) -> String {
        self.0
    }
}

impl TryFrom<String> for PermissionId {
    type Error = &'static str;

    fn try_from(raw: String) -> Result<Self, Self::Error> {
        Self::new(raw)
    }
}

impl AsRef<str> for PermissionId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl Borrow<str> for PermissionId {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for PermissionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for PermissionId {
    type Err = &'static str;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s)
    }
}

/// Strongly typed filesystem access mode used in policy rules and runtime checks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
pub enum FsAccessMode {
    /// Read-only filesystem access (`fs:read`).
    Read,
    /// Read-write filesystem access (`fs:write`).
    Write,
}

impl FsAccessMode {
    /// Returns the canonical permission ID corresponding to this access mode.
    #[must_use]
    pub const fn permission_id(self) -> &'static str {
        match self {
            Self::Read => "fs:read",
            Self::Write => "fs:write",
        }
    }

    /// Returns `true` when this mode grants or requests write access.
    #[must_use]
    pub const fn is_write(self) -> bool {
        matches!(self, Self::Write)
    }
}

/// Strongly typed filesystem scope rule pairing an [`FsAccessMode`] with a
/// host filesystem root [`PathBuf`].
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct FsScopeRule {
    /// Granted access mode (`Read` or `Write`).
    pub mode: FsAccessMode,
    /// Root filesystem path governed by this rule.
    pub path: PathBuf,
}

impl FsScopeRule {
    /// Constructs a new [`FsScopeRule`] with the given access mode and path.
    pub fn new(mode: FsAccessMode, path: impl Into<PathBuf>) -> Self {
        Self {
            mode,
            path: path.into(),
        }
    }

    /// Convenience constructor for a read-only [`FsScopeRule`].
    pub fn read(path: impl Into<PathBuf>) -> Self {
        Self::new(FsAccessMode::Read, path)
    }

    /// Convenience constructor for a read-write [`FsScopeRule`].
    pub fn write(path: impl Into<PathBuf>) -> Self {
        Self::new(FsAccessMode::Write, path)
    }
}

/// Scoped per-plugin container directory category.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
pub enum ContainerDirKind {
    /// Persistent plugin data directory (`data/`).
    Data = 0,
    /// Recomputable cache directory (`cache/`).
    Cache = 1,
    /// Ephemeral temporary directory (`tmp/`).
    Tmp = 2,
}

impl ContainerDirKind {
    /// Returns the lowercase canonical name (`"data"`, `"cache"`, `"tmp"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Data => "data",
            Self::Cache => "cache",
            Self::Tmp => "tmp",
        }
    }
}

#[cfg_attr(
    feature = "serde",
    derive(serde::Deserialize),
    serde(deny_unknown_fields)
)]
struct RawContainerDirs {
    data_dir: PathBuf,
    cache_dir: PathBuf,
    tmp_dir: PathBuf,
}

/// Scoped container directories owned by a plugin instance.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(try_from = "RawContainerDirs")
)]
pub struct ContainerDirs {
    /// Persistent plugin data directory.
    pub data_dir: PathBuf,
    /// Recomputable cache directory.
    pub cache_dir: PathBuf,
    /// Ephemeral temporary directory.
    pub tmp_dir: PathBuf,
}

impl ContainerDirs {
    /// Constructs a validated [`ContainerDirs`] bundle, rejecting empty or relative paths.
    pub fn try_new(
        data_dir: impl Into<PathBuf>,
        cache_dir: impl Into<PathBuf>,
        tmp_dir: impl Into<PathBuf>,
    ) -> Result<Self, &'static str> {
        let dirs = Self {
            data_dir: data_dir.into(),
            cache_dir: cache_dir.into(),
            tmp_dir: tmp_dir.into(),
        };
        dirs.validate()?;
        Ok(dirs)
    }

    /// Validates that `data_dir`, `cache_dir`, and `tmp_dir` are non-empty absolute paths.
    pub fn validate(&self) -> Result<(), &'static str> {
        if !self.data_dir.is_absolute() {
            return Err("container data_dir must be a non-empty absolute path");
        }
        if !self.cache_dir.is_absolute() {
            return Err("container cache_dir must be a non-empty absolute path");
        }
        if !self.tmp_dir.is_absolute() {
            return Err("container tmp_dir must be a non-empty absolute path");
        }
        Ok(())
    }

    /// Returns the path corresponding to `kind`.
    #[must_use]
    pub fn get(&self, kind: ContainerDirKind) -> &Path {
        match kind {
            ContainerDirKind::Data => &self.data_dir,
            ContainerDirKind::Cache => &self.cache_dir,
            ContainerDirKind::Tmp => &self.tmp_dir,
        }
    }
}

impl TryFrom<RawContainerDirs> for ContainerDirs {
    type Error = &'static str;

    fn try_from(raw: RawContainerDirs) -> Result<Self, Self::Error> {
        Self::try_new(raw.data_dir, raw.cache_dir, raw.tmp_dir)
    }
}

/// Host-injected permission predicate allowing a service provider to verify
/// whether the current caller plugin holds a specific custom permission.
pub trait CallerPermissionCheck: Send + Sync {
    /// Returns `true` if `caller_plugin_id` currently holds `permission_id`.
    fn has_permission(&self, caller_plugin_id: &str, permission_id: &str) -> bool;
}

/// Localized display text supporting either a plain fallback string or a
/// BCP 47 language-tag map (e.g. `{"en": "...", "zh-CN": "..."}`).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(untagged))]
pub enum LocalizedText {
    /// Single unlocalized fallback string.
    Plain(String),
    /// Map of BCP 47 locale tag to localized string.
    Map(BTreeMap<String, String>),
}

impl Default for LocalizedText {
    fn default() -> Self {
        Self::Plain(String::new())
    }
}

fn bcp47_subtags(tag: &str) -> impl Iterator<Item = &str> {
    tag.trim().split(['-', '_']).filter(|s| !s.is_empty())
}

fn bcp47_match_rank(candidate: &str, requested: &str) -> u8 {
    let mut cand_iter = bcp47_subtags(candidate);
    let Some(cand_primary) = cand_iter.next() else {
        return 0;
    };
    let mut req_iter = bcp47_subtags(requested);
    if let Some(req_primary) = req_iter.next()
        && cand_primary.eq_ignore_ascii_case(req_primary)
    {
        loop {
            match (cand_iter.next(), req_iter.next()) {
                (None, None) => return 3,
                (Some(cs), Some(rs)) if cs.eq_ignore_ascii_case(rs) => continue,
                _ => return 2,
            }
        }
    }
    if cand_primary.eq_ignore_ascii_case("en") {
        1
    } else {
        0
    }
}

impl LocalizedText {
    /// Resolves the best-matching localized string for `locale` in a single pass
    /// with zero intermediate `String` allocations (case-insensitive exact BCP 47
    /// subtag match -> primary language subtag match -> `"en"` fallback -> first
    /// entry) and sanitizes it with [`sanitize_localized_display`].
    #[must_use]
    pub fn resolve(&self, locale: &str) -> String {
        match self {
            Self::Plain(s) => sanitize_localized_display(s),
            Self::Map(map) => {
                let mut best_rank = 0u8;
                let mut best_val: Option<&str> = None;
                for (k, v) in map {
                    let rank = bcp47_match_rank(k, locale);
                    if best_val.is_none() || rank > best_rank {
                        best_rank = rank;
                        best_val = Some(v.as_str());
                        if rank == 3 {
                            break;
                        }
                    }
                }
                best_val.map_or_else(String::new, sanitize_localized_display)
            }
        }
    }
}

/// Protection level of a custom permission definition.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
pub enum PermissionLevel {
    /// Low-risk permission granted without elevated prompt warnings.
    #[default]
    Normal,
    /// Sensitive permission highlighted in audit prompts and lockfile diffs.
    Dangerous,
}

/// Custom permission declared by a plugin under its own namespace.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct PermissionDefinition {
    /// Canonical custom permission ID (`<owner_plugin_id>:<action>`).
    pub name: String,
    /// Protection level (`Normal` vs `Dangerous`).
    #[cfg_attr(feature = "serde", serde(default))]
    pub level: PermissionLevel,
    /// Localized human-readable description shown during approval prompts.
    #[cfg_attr(feature = "serde", serde(default))]
    pub description: LocalizedText,
}

/// Tagged permission requirement declared in a plugin manifest.
///
/// Only [`PermissionRequirement::NetConnect`] carries `allow_private_ips`; all
/// other domains omit it by construction.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(tag = "domain", deny_unknown_fields)
)]
pub enum PermissionRequirement {
    /// Read-only filesystem access (`fs.read`).
    #[cfg_attr(feature = "serde", serde(rename = "fs.read"))]
    FsRead {
        /// Scoped filesystem targets (container dir aliases or explicit paths).
        #[cfg_attr(feature = "serde", serde(default))]
        targets: Vec<String>,
        /// Localized justification shown to operators.
        #[cfg_attr(feature = "serde", serde(default))]
        reason: LocalizedText,
    },
    /// Read-write filesystem access (`fs.write`).
    #[cfg_attr(feature = "serde", serde(rename = "fs.write"))]
    FsWrite {
        /// Scoped filesystem targets (container dir aliases or explicit paths).
        #[cfg_attr(feature = "serde", serde(default))]
        targets: Vec<String>,
        /// Localized justification shown to operators.
        #[cfg_attr(feature = "serde", serde(default))]
        reason: LocalizedText,
    },
    /// Outbound network connection (`net.connect`).
    #[cfg_attr(feature = "serde", serde(rename = "net.connect"))]
    NetConnect {
        /// Exact `host:port` (or `[ipv6]:port`) targets.
        #[cfg_attr(feature = "serde", serde(default))]
        targets: Vec<String>,
        /// Localized justification shown to operators.
        #[cfg_attr(feature = "serde", serde(default))]
        reason: LocalizedText,
        /// Opt-in flag allowing private/loopback/link-local IPs for outbound
        /// connections (default `false` for SSRF defense-in-depth).
        #[cfg_attr(feature = "serde", serde(default))]
        allow_private_ips: bool,
    },
    /// Inbound network bind/listen (`net.listen`).
    #[cfg_attr(feature = "serde", serde(rename = "net.listen"))]
    NetListen {
        /// Exact `host:port` (or `[ipv6]:port`) bind targets.
        #[cfg_attr(feature = "serde", serde(default))]
        targets: Vec<String>,
        /// Localized justification shown to operators.
        #[cfg_attr(feature = "serde", serde(default))]
        reason: LocalizedText,
    },
    /// Environment variable read access (`env.read`).
    #[cfg_attr(feature = "serde", serde(rename = "env.read"))]
    EnvRead {
        /// Exact environment variable names.
        #[cfg_attr(feature = "serde", serde(default))]
        targets: Vec<String>,
        /// Localized justification shown to operators.
        #[cfg_attr(feature = "serde", serde(default))]
        reason: LocalizedText,
    },
    /// Subprocess execution (`sys.exec`).
    #[cfg_attr(feature = "serde", serde(rename = "sys.exec"))]
    SysExec {
        /// Exact executable paths or names.
        #[cfg_attr(feature = "serde", serde(default))]
        targets: Vec<String>,
        /// Localized justification shown to operators.
        #[cfg_attr(feature = "serde", serde(default))]
        reason: LocalizedText,
    },
    /// Custom plugin-defined permissions (`custom`).
    #[cfg_attr(feature = "serde", serde(rename = "custom"))]
    Custom {
        /// Custom permission IDs (`<provider_plugin_id>:<action>`).
        #[cfg_attr(feature = "serde", serde(default))]
        targets: Vec<String>,
        /// Localized justification shown to operators.
        #[cfg_attr(feature = "serde", serde(default))]
        reason: LocalizedText,
    },
}

impl PermissionRequirement {
    /// Returns the wire domain name (`"fs.read"`, `"net.connect"`, etc.).
    #[must_use]
    pub const fn domain(&self) -> &'static str {
        match self {
            Self::FsRead { .. } => "fs.read",
            Self::FsWrite { .. } => "fs.write",
            Self::NetConnect { .. } => "net.connect",
            Self::NetListen { .. } => "net.listen",
            Self::EnvRead { .. } => "env.read",
            Self::SysExec { .. } => "sys.exec",
            Self::Custom { .. } => "custom",
        }
    }

    /// Returns the declared target list for this requirement.
    #[must_use]
    pub fn targets(&self) -> &[String] {
        match self {
            Self::FsRead { targets, .. }
            | Self::FsWrite { targets, .. }
            | Self::NetConnect { targets, .. }
            | Self::NetListen { targets, .. }
            | Self::EnvRead { targets, .. }
            | Self::SysExec { targets, .. }
            | Self::Custom { targets, .. } => targets,
        }
    }

    /// Returns the localized reason attached to this requirement.
    #[must_use]
    pub fn reason(&self) -> &LocalizedText {
        match self {
            Self::FsRead { reason, .. }
            | Self::FsWrite { reason, .. }
            | Self::NetConnect { reason, .. }
            | Self::NetListen { reason, .. }
            | Self::EnvRead { reason, .. }
            | Self::SysExec { reason, .. }
            | Self::Custom { reason, .. } => reason,
        }
    }

    /// Returns `true` only for [`Self::NetConnect`] with `allow_private_ips: true`.
    #[must_use]
    pub const fn allow_private_ips(&self) -> bool {
        match self {
            Self::NetConnect {
                allow_private_ips, ..
            } => *allow_private_ips,
            _ => false,
        }
    }
}

/// Complete permission entitlement manifest declared by a plugin.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct PermissionEntitlements {
    /// Entitlements schema version (must equal [`PERMISSIONS_SCHEMA_VERSION`]).
    pub schema_version: u32,
    /// Custom permissions defined by this plugin under its own namespace.
    #[cfg_attr(feature = "serde", serde(default))]
    pub defines: Vec<PermissionDefinition>,
    /// Permissions required for the plugin to function.
    #[cfg_attr(feature = "serde", serde(default))]
    pub required: Vec<PermissionRequirement>,
    /// Optional permissions that unlock extra features when granted.
    #[cfg_attr(feature = "serde", serde(default))]
    pub optional: Vec<PermissionRequirement>,
}

impl Default for PermissionEntitlements {
    fn default() -> Self {
        Self {
            schema_version: PERMISSIONS_SCHEMA_VERSION,
            defines: Vec::new(),
            required: Vec::new(),
            optional: Vec::new(),
        }
    }
}

impl PermissionEntitlements {
    /// Validates all entitlement definitions and requirements against
    /// `owner_plugin_id`, preventing namespace squatting, wildcard targets,
    /// path traversals, and malformed network targets.
    pub fn validate(&self, owner_plugin_id: &str) -> Result<(), String> {
        if self.schema_version != PERMISSIONS_SCHEMA_VERSION {
            return Err(format!(
                "unsupported permissions schema_version {} (expected {})",
                self.schema_version, PERMISSIONS_SCHEMA_VERSION
            ));
        }
        validate_plugin_id(owner_plugin_id)
            .map_err(|e| format!("invalid owner plugin_id '{owner_plugin_id}': {e}"))?;

        let mut seen_defs = BTreeSet::new();
        for def in &self.defines {
            validate_custom_permission_id(&def.name)
                .map_err(|e| format!("invalid custom permission '{}': {e}", def.name))?;
            let (ns, _) = def
                .name
                .split_once(':')
                .expect("validated custom permission contains ':'");
            if ns != owner_plugin_id {
                return Err(format!(
                    "namespace squatting rejected: plugin '{owner_plugin_id}' cannot define '{}'",
                    def.name
                ));
            }
            if !seen_defs.insert(def.name.as_str()) {
                return Err(format!(
                    "duplicate custom permission definition '{}'",
                    def.name
                ));
            }
        }

        for req in self.required.iter().chain(self.optional.iter()) {
            validate_requirement(req)?;
        }

        Ok(())
    }
}

fn validate_requirement(req: &PermissionRequirement) -> Result<(), String> {
    let domain = req.domain();
    let targets = req.targets();
    if targets.is_empty() {
        return Err(format!(
            "permission requirement '{domain}' must declare at least one explicit target"
        ));
    }

    match req {
        PermissionRequirement::FsRead { targets, .. }
        | PermissionRequirement::FsWrite { targets, .. } => {
            for target in targets {
                FsPathTarget::parse(target).map_err(|e| format!("'{domain}' {e}"))?;
            }
        }
        PermissionRequirement::NetConnect { targets, .. }
        | PermissionRequirement::NetListen { targets, .. } => {
            for target in targets {
                parse_net_host_port_target(target.trim()).map_err(|e| format!("'{domain}' {e}"))?;
            }
        }
        PermissionRequirement::EnvRead { targets, .. }
        | PermissionRequirement::SysExec { targets, .. } => {
            for target in targets {
                let t = target.trim();
                if t.is_empty() {
                    return Err(format!("'{domain}' target must not be empty"));
                }
                if t.contains('*') || t.chars().any(|c| c.is_control() || is_bidi_control(c)) {
                    return Err(format!(
                        "'{domain}' target '{target}' contains forbidden wildcard, control, or Bidi char"
                    ));
                }
            }
        }
        PermissionRequirement::Custom { targets, .. } => {
            for target in targets {
                validate_custom_permission_id(target)
                    .map_err(|e| format!("invalid custom permission target '{target}': {e}"))?;
            }
        }
    }

    Ok(())
}

// ============================================================================
// Feature `fs` (`not(target_arch = "wasm32")`): Bounded Regular-File Primitives
// ============================================================================

/// Win32 `FILE_FLAG_OPEN_REPARSE_POINT` flag opening reparse points without following them.
#[cfg(all(feature = "fs", not(target_arch = "wasm32")))]
pub const WIN_FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

/// Win32 `FILE_FLAG_BACKUP_SEMANTICS` flag required to open directory handles on Windows.
#[cfg(all(feature = "fs", not(target_arch = "wasm32")))]
pub const WIN_FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;

/// Returns `true` if `meta` describes a POSIX symbolic link or a Windows NTFS reparse point.
#[cfg(all(feature = "fs", not(target_arch = "wasm32")))]
#[must_use]
pub fn is_symlink_or_reparse(meta: &std::fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return true;
        }
    }
    false
}

/// Queries Win32 `GetFinalPathNameByHandleW` on an already-opened file or directory handle.
#[cfg(all(feature = "fs", windows))]
pub fn windows_final_path_for_file(file: &std::fs::File) -> std::io::Result<PathBuf> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt as _;
    use std::os::windows::io::AsRawHandle as _;

    const FILE_NAME_NORMALIZED: u32 = 0x0;
    const VOLUME_NAME_DOS: u32 = 0x0;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFinalPathNameByHandleW(
            h_file: *mut std::ffi::c_void,
            lpsz_file_path: *mut u16,
            cch_file_path: u32,
            dw_flags: u32,
        ) -> u32;
    }

    let handle = file.as_raw_handle();
    let flags = FILE_NAME_NORMALIZED | VOLUME_NAME_DOS;
    // SAFETY: Null buffer with 0 length queries the required UTF-16 buffer capacity.
    let mut required = unsafe { GetFinalPathNameByHandleW(handle, std::ptr::null_mut(), 0, flags) };
    if required == 0 {
        return Err(std::io::Error::last_os_error());
    }
    for _ in 0..4 {
        let mut buf = vec![0u16; required as usize];
        // SAFETY: `buf` has capacity `required` UTF-16 units and `handle` remains open.
        let written =
            unsafe { GetFinalPathNameByHandleW(handle, buf.as_mut_ptr(), required, flags) };
        if written == 0 {
            return Err(std::io::Error::last_os_error());
        }
        if written < required {
            buf.truncate(written as usize);
            return Ok(PathBuf::from(OsString::from_wide(&buf)));
        }
        required = if written == required {
            required.checked_add(1).ok_or_else(|| {
                std::io::Error::other(
                    "final path length overflow during GetFinalPathNameByHandleW query",
                )
            })?
        } else {
            written
        };
    }
    Err(std::io::Error::other(
        "final path kept growing during GetFinalPathNameByHandleW query",
    ))
}

/// Fail-closed error returned by [`open_regular_file`], [`read_open_file_bounded`],
/// and [`read_regular_file_bounded`].
#[cfg(all(feature = "fs", not(target_arch = "wasm32")))]
#[derive(Debug)]
pub enum BoundedReadError {
    /// Target was a symbolic link or NTFS reparse point while [`SymlinkPolicy::NoFollow`] was active.
    SymlinkOrReparse {
        /// Rejected path.
        path: PathBuf,
        /// Rejection detail.
        detail: String,
    },
    /// Opened handle was not a regular file (directory, FIFO, socket, or device node).
    NotRegularFile {
        /// Rejected path.
        path: PathBuf,
    },
    /// File length or streamed byte count exceeded `max_bytes` (or host `usize::MAX`).
    TooLarge {
        /// Rejected path.
        path: PathBuf,
        /// Configured byte ceiling.
        max_bytes: u64,
    },
    /// Underlying OS I/O error.
    Io {
        /// Path involved.
        path: PathBuf,
        /// OS error.
        source: std::io::Error,
    },
}

#[cfg(all(feature = "fs", not(target_arch = "wasm32")))]
impl fmt::Display for BoundedReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SymlinkOrReparse { path, detail } => {
                write!(
                    f,
                    "path `{}` rejected (symlink or reparse point): {detail}",
                    path.display()
                )
            }
            Self::NotRegularFile { path } => {
                write!(f, "path `{}` is not a regular file", path.display())
            }
            Self::TooLarge { path, max_bytes } => {
                write!(
                    f,
                    "file `{}` exceeds maximum allowed size of {max_bytes} bytes",
                    path.display()
                )
            }
            Self::Io { path, source } => {
                write!(
                    f,
                    "filesystem I/O failed for `{}`: {source}",
                    path.display()
                )
            }
        }
    }
}

#[cfg(all(feature = "fs", not(target_arch = "wasm32")))]
impl std::error::Error for BoundedReadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

#[cfg(all(feature = "fs", unix))]
fn is_unix_symlink_open_errno(err: &std::io::Error) -> bool {
    let Some(code) = err.raw_os_error() else {
        return false;
    };
    #[cfg(target_os = "freebsd")]
    if code == libc::EMLINK {
        return true;
    }
    #[cfg(target_os = "netbsd")]
    if code == libc::EFTYPE {
        return true;
    }
    code == libc::ELOOP
}

/// Opens a regular file read-only without blocking on FIFOs (`O_NONBLOCK` on Unix),
/// enforcing `policy` (`O_NOFOLLOW` / `WIN_FILE_FLAG_OPEN_REPARSE_POINT` under
/// [`SymlinkPolicy::NoFollow`]) and verifying via handle `fstat` that the opened
/// descriptor is a regular file before clearing `O_NONBLOCK`.
#[cfg(all(feature = "fs", not(target_arch = "wasm32")))]
pub fn open_regular_file(
    path: &Path,
    policy: SymlinkPolicy,
) -> Result<std::fs::File, BoundedReadError> {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd as _;
        use std::os::unix::fs::OpenOptionsExt as _;

        let flags = match policy {
            SymlinkPolicy::NoFollow => [libc::O_NONBLOCK, libc::O_CLOEXEC, libc::O_NOFOLLOW]
                .into_iter()
                .fold(0, std::ops::BitOr::bitor),
            SymlinkPolicy::Follow => [libc::O_NONBLOCK, libc::O_CLOEXEC]
                .into_iter()
                .fold(0, std::ops::BitOr::bitor),
        };
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(flags)
            .open(path)
            .map_err(|source| {
                if is_unix_symlink_open_errno(&source) {
                    BoundedReadError::SymlinkOrReparse {
                        path: path.to_path_buf(),
                        detail: "refusing to follow symbolic link".to_owned(),
                    }
                } else {
                    BoundedReadError::Io {
                        path: path.to_path_buf(),
                        source,
                    }
                }
            })?;
        let meta = file.metadata().map_err(|source| BoundedReadError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        if !meta.is_file() {
            return Err(BoundedReadError::NotRegularFile {
                path: path.to_path_buf(),
            });
        }
        // SAFETY: `file` is a valid open regular-file descriptor opened with `O_NONBLOCK`;
        // clearing `O_NONBLOCK` restores standard blocking flags for downstream consumers.
        unsafe {
            let cur = libc::fcntl(file.as_raw_fd(), libc::F_GETFL);
            let _ = libc::fcntl(file.as_raw_fd(), libc::F_SETFL, cur & !libc::O_NONBLOCK);
        }
        Ok(file)
    }

    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;

        let mut opts = std::fs::OpenOptions::new();
        opts.read(true);
        if matches!(policy, SymlinkPolicy::NoFollow) {
            opts.custom_flags(WIN_FILE_FLAG_OPEN_REPARSE_POINT);
        }
        let file = match opts.open(path) {
            Ok(f) => f,
            Err(source) => {
                if matches!(policy, SymlinkPolicy::NoFollow)
                    && let Ok(sym_meta) = std::fs::symlink_metadata(path)
                {
                    if is_symlink_or_reparse(&sym_meta) {
                        return Err(BoundedReadError::SymlinkOrReparse {
                            path: path.to_path_buf(),
                            detail: "refusing to follow symbolic link or reparse point".to_owned(),
                        });
                    }
                    if sym_meta.is_dir() {
                        return Err(BoundedReadError::NotRegularFile {
                            path: path.to_path_buf(),
                        });
                    }
                }
                return Err(BoundedReadError::Io {
                    path: path.to_path_buf(),
                    source,
                });
            }
        };
        let meta = file.metadata().map_err(|source| BoundedReadError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        if matches!(policy, SymlinkPolicy::NoFollow) && is_symlink_or_reparse(&meta) {
            return Err(BoundedReadError::SymlinkOrReparse {
                path: path.to_path_buf(),
                detail: "refusing to follow reparse point".to_owned(),
            });
        }
        if !meta.is_file() {
            return Err(BoundedReadError::NotRegularFile {
                path: path.to_path_buf(),
            });
        }
        Ok(file)
    }

    #[cfg(not(any(unix, windows)))]
    {
        if matches!(policy, SymlinkPolicy::NoFollow) {
            let sym_meta =
                std::fs::symlink_metadata(path).map_err(|source| BoundedReadError::Io {
                    path: path.to_path_buf(),
                    source,
                })?;
            if is_symlink_or_reparse(&sym_meta) {
                return Err(BoundedReadError::SymlinkOrReparse {
                    path: path.to_path_buf(),
                    detail: "refusing to follow symbolic link".to_owned(),
                });
            }
            if !sym_meta.is_file() {
                return Err(BoundedReadError::NotRegularFile {
                    path: path.to_path_buf(),
                });
            }
        }
        let file = std::fs::OpenOptions::new()
            .read(true)
            .open(path)
            .map_err(|source| BoundedReadError::Io {
                path: path.to_path_buf(),
                source,
            })?;
        let meta = file.metadata().map_err(|source| BoundedReadError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        if !meta.is_file() {
            return Err(BoundedReadError::NotRegularFile {
                path: path.to_path_buf(),
            });
        }
        Ok(file)
    }
}

/// Reads an already-opened regular file up to `max_bytes`, failing closed with
/// [`BoundedReadError::TooLarge`] if `meta.len() > max_bytes`, if the byte count
/// exceeds 32-bit `usize::MAX`, or if the file grows beyond `max_bytes` during reading.
#[cfg(all(feature = "fs", not(target_arch = "wasm32")))]
pub fn read_open_file_bounded(
    file: &mut std::fs::File,
    path: &Path,
    max_bytes: u64,
) -> Result<Vec<u8>, BoundedReadError> {
    use std::io::Read as _;

    const MAX_INITIAL_CAPACITY: u64 = 0x0100_0000;

    let meta = file.metadata().map_err(|source| BoundedReadError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if !meta.is_file() {
        return Err(BoundedReadError::NotRegularFile {
            path: path.to_path_buf(),
        });
    }
    let file_len = meta.len();
    if file_len > max_bytes || usize::try_from(file_len).is_err() {
        return Err(BoundedReadError::TooLarge {
            path: path.to_path_buf(),
            max_bytes,
        });
    }
    let initial_cap = usize::try_from(file_len.min(MAX_INITIAL_CAPACITY)).unwrap_or(0);
    let mut buf = Vec::with_capacity(initial_cap);
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|source| BoundedReadError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    if (buf.len() as u64) > max_bytes {
        return Err(BoundedReadError::TooLarge {
            path: path.to_path_buf(),
            max_bytes,
        });
    }
    Ok(buf)
}

/// Opens `path` according to `policy` and reads its contents up to `max_bytes`.
#[cfg(all(feature = "fs", not(target_arch = "wasm32")))]
pub fn read_regular_file_bounded(
    path: &Path,
    max_bytes: u64,
    policy: SymlinkPolicy,
) -> Result<Vec<u8>, BoundedReadError> {
    let mut file = open_regular_file(path, policy)?;
    read_open_file_bounded(&mut file, path, max_bytes)
}

/// TOCTOU-free file identity and modification stamp captured via `fstat` on an
/// already-opened regular file handle.
#[cfg(all(not(verus), feature = "fs", not(target_arch = "wasm32")))]
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct FileStamp {
    /// Device identifier (`st_dev`).
    #[cfg(unix)]
    pub dev: u64,
    /// Inode number (`st_ino`).
    #[cfg(unix)]
    pub ino: u64,
    /// File byte length (`st_size`).
    #[cfg(unix)]
    pub len: u64,
    /// Modification time in nanoseconds since the Unix epoch.
    #[cfg(unix)]
    pub mtime_nsec: i128,
    /// Status-change time in nanoseconds since the Unix epoch.
    #[cfg(unix)]
    pub ctime_nsec: i128,
}

#[cfg(all(not(verus), feature = "fs", not(target_arch = "wasm32")))]
impl FileStamp {
    /// Captures a [`FileStamp`] from an already-opened [`std::fs::File`] without
    /// performing an additional path lookup.
    pub fn from_file(path: &Path, file: &std::fs::File) -> std::io::Result<Option<Self>> {
        let _ = path;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            let meta = file.metadata()?;
            Ok(Some(Self {
                dev: meta.dev(),
                ino: meta.ino(),
                len: meta.len(),
                mtime_nsec: i128::from(meta.mtime()) * 1_000_000_000
                    + i128::from(meta.mtime_nsec()),
                ctime_nsec: i128::from(meta.ctime()) * 1_000_000_000
                    + i128::from(meta.ctime_nsec()),
            }))
        }
        #[cfg(not(unix))]
        {
            let _ = file;
            Ok(None)
        }
    }
}

/// Opens `path` according to `policy`, captures its [`FileStamp`] via `fstat`
/// on the opened handle, and reads its contents up to `max_bytes`.
#[cfg(all(not(verus), feature = "fs", not(target_arch = "wasm32")))]
pub fn read_regular_file_bounded_with_stamp(
    path: &Path,
    max_bytes: u64,
    policy: SymlinkPolicy,
) -> Result<(Vec<u8>, Option<FileStamp>), BoundedReadError> {
    let mut file = open_regular_file(path, policy)?;
    let stamp = FileStamp::from_file(path, &file).map_err(|source| BoundedReadError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let bytes = read_open_file_bounded(&mut file, path, max_bytes)?;
    Ok((bytes, stamp))
}

// ============================================================================
// SHA-256 Digest Value Type (Level 0, zero sha2 dependency, wasm32-ready)
// ============================================================================

#[cfg(not(verus))]
const HEX_LOWER: &[u8; 16] = b"0123456789abcdef";

#[cfg(not(verus))]
const SHA256_PREFIX: &str = "sha256:";

/// Error returned when parsing a [`Sha256Digest`] from bare or prefixed lowercase hex.
#[cfg(not(verus))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sha256DigestParseError;

#[cfg(not(verus))]
impl fmt::Display for Sha256DigestParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invalid SHA-256 digest: expected lowercase 64-character hex")
    }
}

#[cfg(not(verus))]
impl std::error::Error for Sha256DigestParseError {}

/// Stack-allocated 64-byte lowercase ASCII hexadecimal representation of a [`Sha256Digest`].
#[cfg(not(verus))]
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HexStr64([u8; 64]);

#[cfg(not(verus))]
impl HexStr64 {
    /// Returns the borrowed 64-character lowercase ASCII hex slice.
    #[inline]
    pub fn as_str(&self) -> &str {
        // SAFETY: `HexStr64` is constructed exclusively from `HEX_LOWER` ASCII bytes.
        std::str::from_utf8(&self.0).expect("HexStr64 contains only ASCII hex bytes")
    }
}

#[cfg(not(verus))]
impl std::ops::Deref for HexStr64 {
    type Target = str;

    #[inline]
    fn deref(&self) -> &Self::Target {
        self.as_str()
    }
}

#[cfg(not(verus))]
impl AsRef<str> for HexStr64 {
    #[inline]
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

#[cfg(not(verus))]
impl AsRef<Path> for HexStr64 {
    #[inline]
    fn as_ref(&self) -> &Path {
        Path::new(self.as_str())
    }
}

#[cfg(not(verus))]
impl AsRef<std::ffi::OsStr> for HexStr64 {
    #[inline]
    fn as_ref(&self) -> &std::ffi::OsStr {
        std::ffi::OsStr::new(self.as_str())
    }
}

#[cfg(not(verus))]
impl fmt::Display for HexStr64 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(not(verus))]
impl fmt::Debug for HexStr64 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), f)
    }
}

#[cfg(not(verus))]
impl PartialEq<str> for HexStr64 {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

#[cfg(not(verus))]
impl PartialEq<&str> for HexStr64 {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

#[cfg(not(verus))]
impl PartialEq<String> for HexStr64 {
    fn eq(&self, other: &String) -> bool {
        self.as_str() == other.as_str()
    }
}

#[cfg(all(not(verus), feature = "serde"))]
impl serde::Serialize for HexStr64 {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

#[cfg(not(verus))]
#[inline]
fn decode_lower_hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        _ => None,
    }
}

/// Level-0 typed SHA-256 digest stored as raw 32 bytes.
///
/// Canonical `Display` / `Debug` / `FromStr` / `serde` format is
/// `"sha256:<64-lowercase-hex>"`. Use [`Self::parse_hex`] / [`Self::encode_hex_stack`]
/// / [`serde_bare_hex`] when bare 64-character lowercase hex is required.
#[cfg(not(verus))]
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Sha256Digest([u8; 32]);

#[cfg(not(verus))]
impl Sha256Digest {
    /// Constructs a [`Sha256Digest`] from raw digest bytes.
    #[inline]
    pub const fn from_raw(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// Returns a reference to the raw 32-byte digest array.
    #[inline]
    pub const fn as_raw(&self) -> &[u8; 32] {
        &self.0
    }

    /// Alias for [`Self::as_raw`].
    #[inline]
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// Encodes the digest as 64 lowercase ASCII hex bytes into `buf` with zero heap allocation.
    #[inline]
    pub fn encode_hex_stack<'a>(&self, buf: &'a mut [u8; 64]) -> &'a str {
        for (i, &byte) in self.0.iter().enumerate() {
            buf[i * 2] = HEX_LOWER[(byte >> 4) as usize];
            buf[i * 2 + 1] = HEX_LOWER[(byte & 0x0f) as usize];
        }
        std::str::from_utf8(buf).expect("HEX_LOWER contains only ASCII bytes")
    }

    /// Returns a stack-allocated [`HexStr64`] containing the lowercase hex encoding.
    #[inline]
    pub fn as_hex(&self) -> HexStr64 {
        let mut buf = [0u8; 64];
        let _ = self.encode_hex_stack(&mut buf);
        HexStr64(buf)
    }

    /// Returns the 64-character lowercase hexadecimal string.
    #[inline]
    pub fn to_hex(self) -> String {
        let mut buf = [0u8; 64];
        self.encode_hex_stack(&mut buf).to_owned()
    }

    /// Returns the canonical `"sha256:<64-lowercase-hex>"` string.
    #[inline]
    pub fn to_prefixed_string(self) -> String {
        let mut buf = [0u8; 64];
        let hex = self.encode_hex_stack(&mut buf);
        let mut out = String::with_capacity(SHA256_PREFIX.len() + 64);
        out.push_str(SHA256_PREFIX);
        out.push_str(hex);
        out
    }

    /// Parses strictly 64 lowercase ASCII hexadecimal digits (`0-9`, `a-f`).
    pub fn parse_hex(s: &str) -> Result<Self, Sha256DigestParseError> {
        let bytes = s.as_bytes();
        if bytes.len() != 64 {
            return Err(Sha256DigestParseError);
        }
        let mut out = [0u8; 32];
        for (i, dst) in out.iter_mut().enumerate() {
            let hi = decode_lower_hex_nibble(bytes[i * 2]).ok_or(Sha256DigestParseError)?;
            let lo = decode_lower_hex_nibble(bytes[i * 2 + 1]).ok_or(Sha256DigestParseError)?;
            *dst = (hi << 4) | lo;
        }
        Ok(Self(out))
    }

    /// Parses strictly `"sha256:<64-lowercase-hex>"`.
    pub fn parse_prefixed(s: &str) -> Result<Self, Sha256DigestParseError> {
        let hex = s
            .strip_prefix(SHA256_PREFIX)
            .ok_or(Sha256DigestParseError)?;
        Self::parse_hex(hex)
    }
}

#[cfg(not(verus))]
impl fmt::Display for Sha256Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut buf = [0u8; 64];
        f.write_str(SHA256_PREFIX)?;
        f.write_str(self.encode_hex_stack(&mut buf))
    }
}

#[cfg(not(verus))]
impl fmt::Debug for Sha256Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

#[cfg(not(verus))]
impl FromStr for Sha256Digest {
    type Err = Sha256DigestParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse_prefixed(s)
    }
}

#[cfg(all(not(verus), feature = "serde"))]
impl serde::Serialize for Sha256Digest {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

#[cfg(all(not(verus), feature = "serde"))]
impl<'de> serde::Deserialize<'de> for Sha256Digest {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct PrefixedVisitor;

        impl serde::de::Visitor<'_> for PrefixedVisitor {
            type Value = Sha256Digest;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a sha256:<64-lowercase-hex> digest string")
            }

            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Sha256Digest::parse_prefixed(v).map_err(E::custom)
            }
        }

        deserializer.deserialize_str(PrefixedVisitor)
    }
}

/// Serde helper module for serializing/deserializing [`Sha256Digest`] as bare
/// 64-character lowercase hexadecimal without the `"sha256:"` prefix.
#[cfg(all(not(verus), feature = "serde"))]
pub mod serde_bare_hex {
    use std::fmt;

    use super::Sha256Digest;

    /// Serializes a [`Sha256Digest`] as bare 64-character lowercase hex.
    pub fn serialize<S: serde::Serializer>(
        digest: &Sha256Digest,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let mut buf = [0u8; 64];
        serializer.serialize_str(digest.encode_hex_stack(&mut buf))
    }

    /// Deserializes a [`Sha256Digest`] from bare 64-character lowercase hex.
    pub fn deserialize<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Sha256Digest, D::Error> {
        struct BareHexVisitor;

        impl serde::de::Visitor<'_> for BareHexVisitor {
            type Value = Sha256Digest;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a 64-character lowercase hex SHA-256 digest")
            }

            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Sha256Digest::parse_hex(v).map_err(E::custom)
            }
        }

        deserializer.deserialize_str(BareHexVisitor)
    }

    /// Serde helper for `Option<Sha256Digest>` as bare 64-character lowercase hex.
    pub mod option {
        use serde::Deserialize as _;

        use super::Sha256Digest;

        /// Serializes an optional [`Sha256Digest`] as bare 64-character lowercase hex or null.
        pub fn serialize<S: serde::Serializer>(
            digest: &Option<Sha256Digest>,
            serializer: S,
        ) -> Result<S::Ok, S::Error> {
            match digest {
                Some(d) => super::serialize(d, serializer),
                None => serializer.serialize_none(),
            }
        }

        /// Deserializes an optional [`Sha256Digest`] from bare 64-character lowercase hex or null.
        pub fn deserialize<'de, D: serde::Deserializer<'de>>(
            deserializer: D,
        ) -> Result<Option<Sha256Digest>, D::Error> {
            struct BareHexWrapper(Sha256Digest);

            impl<'de> serde::Deserialize<'de> for BareHexWrapper {
                fn deserialize<D: serde::Deserializer<'de>>(
                    deserializer: D,
                ) -> Result<Self, D::Error> {
                    super::deserialize(deserializer).map(Self)
                }
            }

            Option::<BareHexWrapper>::deserialize(deserializer).map(|opt| opt.map(|w| w.0))
        }
    }
}

// ============================================================================
// Poll-Scoped Non-Drop Caller & Container TLS Context (zero __cxa_thread_atexit)
// ============================================================================

/// Caller identity and permission checker bound to the current async service
/// invocation task.
#[cfg(not(verus))]
#[derive(Clone)]
pub struct CallerContext {
    /// Canonical plugin ID of the caller.
    pub plugin_id: String,
    /// Host permission checker backing `ctx.caller_has_permission(...)`.
    pub checker: std::sync::Arc<dyn CallerPermissionCheck>,
}

#[cfg(not(verus))]
thread_local! {
    static ACTIVE_CALLER: std::cell::Cell<Option<std::ptr::NonNull<CallerContext>>> =
        const { std::cell::Cell::new(None) };
    static ACTIVE_CONTAINER_DIRS: std::cell::Cell<Option<std::ptr::NonNull<ContainerDirs>>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(not(verus))]
struct TlsRestoreGuard<V: Copy + 'static> {
    key: &'static std::thread::LocalKey<std::cell::Cell<Option<V>>>,
    prev: Option<V>,
}

#[cfg(not(verus))]
impl<V: Copy + 'static> TlsRestoreGuard<V> {
    #[inline]
    fn enter(
        key: &'static std::thread::LocalKey<std::cell::Cell<Option<V>>>,
        value: Option<V>,
    ) -> Self {
        let prev = key.with(|cell| cell.replace(value));
        Self { key, prev }
    }
}

#[cfg(not(verus))]
impl<V: Copy + 'static> Drop for TlsRestoreGuard<V> {
    #[inline]
    fn drop(&mut self) {
        self.key.with(|cell| cell.set(self.prev));
    }
}

/// Future wrapper that binds a `Copy` pointer to an owned value inside a
/// non-`Drop` TLS cell for the duration of each `poll()`.
#[cfg(not(verus))]
pub struct ScopedTlsFuture<T: 'static, F> {
    key: &'static std::thread::LocalKey<std::cell::Cell<Option<std::ptr::NonNull<T>>>>,
    value: Box<T>,
    inner: F,
}

// SAFETY: `value` is a `Box<T>` where `T: Send + Sync` and is never aliased mutably.
#[cfg(not(verus))]
unsafe impl<T: Send + Sync + 'static, F: Send> Send for ScopedTlsFuture<T, F> {}

#[cfg(not(verus))]
impl<T: 'static, F: std::future::Future> std::future::Future for ScopedTlsFuture<T, F> {
    type Output = F::Output;

    fn poll(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        // SAFETY: `value` is heap-allocated inside `Box<T>` (stable address) and
        // `inner` is structurally pinned.
        let this = unsafe { self.get_unchecked_mut() };
        let ptr = std::ptr::NonNull::from(&*this.value);
        let _guard = TlsRestoreGuard::enter(this.key, Some(ptr));
        let inner = unsafe { std::pin::Pin::new_unchecked(&mut this.inner) };
        inner.poll(cx)
    }
}

#[cfg(not(verus))]
struct ScopedOptionalTlsFuture<T: 'static, F> {
    key: &'static std::thread::LocalKey<std::cell::Cell<Option<std::ptr::NonNull<T>>>>,
    value: Option<Box<T>>,
    inner: F,
}

// SAFETY: `value` is an `Option<Box<T>>` where `T: Send + Sync` and is never aliased mutably.
#[cfg(not(verus))]
unsafe impl<T: Send + Sync + 'static, F: Send> Send for ScopedOptionalTlsFuture<T, F> {}

#[cfg(not(verus))]
impl<T: 'static, F: std::future::Future> std::future::Future for ScopedOptionalTlsFuture<T, F> {
    type Output = F::Output;

    fn poll(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        // SAFETY: `value` is heap-allocated inside `Box<T>` (stable address) and
        // `inner` is structurally pinned.
        let this = unsafe { self.get_unchecked_mut() };
        let ptr = this.value.as_deref().map(std::ptr::NonNull::from);
        let _guard = TlsRestoreGuard::enter(this.key, ptr);
        let inner = unsafe { std::pin::Pin::new_unchecked(&mut this.inner) };
        inner.poll(cx)
    }
}

/// Executes `future` with `caller` bound as the active caller context.
#[cfg(not(verus))]
pub fn with_caller_context<F: std::future::Future>(
    caller: CallerContext,
    future: F,
) -> impl std::future::Future<Output = F::Output> {
    ScopedTlsFuture {
        key: &ACTIVE_CALLER,
        value: Box::new(caller),
        inner: future,
    }
}

/// Executes `future` with `caller` bound on every poll, explicitly clearing
/// `ACTIVE_CALLER` to `None` during polling when `caller` is `None`.
#[cfg(not(verus))]
pub fn with_optional_caller_context<F: std::future::Future>(
    caller: Option<CallerContext>,
    future: F,
) -> impl std::future::Future<Output = F::Output> {
    ScopedOptionalTlsFuture {
        key: &ACTIVE_CALLER,
        value: caller.map(Box::new),
        inner: future,
    }
}

/// Executes `future` with `dirs` bound as the active plugin container directories.
#[cfg(not(verus))]
pub fn with_container_dirs<F: std::future::Future>(
    dirs: ContainerDirs,
    future: F,
) -> impl std::future::Future<Output = F::Output> {
    ScopedTlsFuture {
        key: &ACTIVE_CONTAINER_DIRS,
        value: Box::new(dirs),
        inner: future,
    }
}

/// Returns a clone of the active host-stamped [`CallerContext`], preserving
/// both the caller plugin ID and its [`CallerPermissionCheck`] backend.
#[cfg(not(verus))]
#[must_use]
pub fn current_caller_context() -> Option<CallerContext> {
    ACTIVE_CALLER.with(|cell| {
        cell.get()
            // SAFETY: Pointer is valid for the duration of the enclosing poll/call.
            .map(|ptr| unsafe { ptr.as_ref().clone() })
    })
}

/// Returns the active host-stamped caller plugin ID if inside a caller-attributed call.
#[cfg(not(verus))]
#[must_use]
pub fn current_caller_plugin_id() -> Option<String> {
    ACTIVE_CALLER.with(|cell| {
        cell.get()
            // SAFETY: Pointer is valid for the duration of the enclosing poll/call.
            .map(|ptr| unsafe { ptr.as_ref().plugin_id.clone() })
    })
}

/// Returns `Some(allowed)` when an active TLS caller context is bound, or `None`
/// when no TLS caller override is active.
#[cfg(not(verus))]
#[must_use]
pub fn try_current_caller_has_permission(permission_id: &str) -> Option<bool> {
    ACTIVE_CALLER.with(|cell| {
        cell.get().map(|ptr| {
            // SAFETY: Pointer is valid for the duration of the enclosing poll/call.
            let ctx = unsafe { ptr.as_ref() };
            ctx.checker.has_permission(&ctx.plugin_id, permission_id)
        })
    })
}

/// Returns `true` if the active host-stamped caller holds `permission_id` (fail-closed).
#[cfg(not(verus))]
#[must_use]
pub fn current_caller_has_permission(permission_id: &str) -> bool {
    try_current_caller_has_permission(permission_id).unwrap_or(false)
}

/// Returns the active plugin's scoped container directories, if mounted.
#[cfg(not(verus))]
#[must_use]
pub fn current_container_dirs() -> Option<ContainerDirs> {
    ACTIVE_CONTAINER_DIRS.with(|cell| {
        cell.get()
            // SAFETY: Pointer is valid for the duration of the enclosing poll/call.
            .map(|ptr| unsafe { ptr.as_ref().clone() })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserved_namespaces_exact_and_prefixed_are_rejected() {
        for ns in RESERVED_PERMISSION_NAMESPACES {
            assert!(
                validate_custom_permission_id(&format!("{ns}:read")).is_err(),
                "exact reserved namespace `{ns}` must be rejected"
            );
            assert!(
                validate_custom_permission_id(&format!("{ns}.sub:read")).is_err(),
                "sub-namespace `{ns}.sub` must be rejected"
            );
        }
        assert!(validate_custom_permission_id("filesystem:read").is_ok());
        assert!(validate_custom_permission_id("db.sqlite:write").is_ok());
    }

    #[test]
    fn validate_relative_locales_path_enforces_confinement() {
        assert!(validate_relative_locales_path("locales").is_ok());
        assert!(validate_relative_locales_path("assets/locales/en.json").is_ok());
        assert!(validate_relative_locales_path("locales/en..US.json").is_ok());

        for bad in [
            "",
            "/etc/locales",
            "locales/",
            "locales//en.json",
            ".",
            "./locales",
            "locales/./en.json",
            "../locales",
            "locales/../secret",
            "locales\\en.json",
            "C:locales",
            "locales\0bad",
            "locales\nbad",
            "locales/\u{202E}ne.json",
        ] {
            assert!(
                validate_relative_locales_path(bad).is_err(),
                "locales path `{bad:?}` must be rejected"
            );
        }
    }

    #[test]
    fn sanitize_localized_display_strips_ansi_bidi_and_truncates() {
        let dirty = "\x1b[31mRead\x1b[0m \u{202E}secret\u{200B}\n\trecords\x1b]0;title\x07";
        assert_eq!(sanitize_localized_display(dirty), "Read secret records");

        let huge = "a".repeat(MAX_LOCALIZED_TEXT_CHARS + 50);
        assert_eq!(
            sanitize_localized_display(&huge).chars().count(),
            MAX_LOCALIZED_TEXT_CHARS
        );
    }

    #[test]
    fn entitlements_validation_allows_intra_segment_dots_and_rejects_traversal() {
        let valid = PermissionEntitlements {
            schema_version: PERMISSIONS_SCHEMA_VERSION,
            defines: vec![PermissionDefinition {
                name: "org.good.plugin:query".to_owned(),
                level: PermissionLevel::Normal,
                description: LocalizedText::Plain("Query data".to_owned()),
            }],
            required: vec![
                PermissionRequirement::FsRead {
                    targets: vec!["data/foo..bar.json".to_owned(), "foo..bar".to_owned()],
                    reason: LocalizedText::Plain("Read snapshot".to_owned()),
                },
                PermissionRequirement::NetConnect {
                    targets: vec!["api.example.com:443".to_owned(), "[::1]:8080".to_owned()],
                    reason: LocalizedText::Plain("API".to_owned()),
                    allow_private_ips: false,
                },
                PermissionRequirement::NetListen {
                    targets: vec!["127.0.0.1:8080".to_owned()],
                    reason: LocalizedText::Plain("Local webhook".to_owned()),
                },
            ],
            optional: vec![],
        };
        assert!(valid.validate("org.good.plugin").is_ok());

        let traversal = PermissionEntitlements {
            schema_version: PERMISSIONS_SCHEMA_VERSION,
            defines: vec![],
            required: vec![PermissionRequirement::FsWrite {
                targets: vec!["data/../escape".to_owned()],
                reason: LocalizedText::Plain("Escape".to_owned()),
            }],
            optional: vec![],
        };
        assert!(traversal.validate("org.good.plugin").is_err());
    }

    #[test]
    fn requirement_domain_and_allow_private_ips_scoping() {
        let req = PermissionRequirement::NetConnect {
            targets: vec!["api.example.com:443".to_owned()],
            reason: LocalizedText::Plain("Call API".to_owned()),
            allow_private_ips: true,
        };
        assert_eq!(req.domain(), "net.connect");
        assert!(req.allow_private_ips());

        let listen = PermissionRequirement::NetListen {
            targets: vec!["127.0.0.1:8080".to_owned()],
            reason: LocalizedText::Plain("Bind".to_owned()),
        };
        assert_eq!(listen.domain(), "net.listen");
        assert!(!listen.allow_private_ips());

        let empty_ent = PermissionEntitlements::default();
        assert_eq!(empty_ent.schema_version, PERMISSIONS_SCHEMA_VERSION);
    }

    #[test]
    fn domain_aliases_localized_fallback_and_windows_utf16_token_boundaries_hold() {
        for (dot_alias, expected_canon) in [
            ("fs.read", "fs:read"),
            ("fs.write", "fs:write"),
            ("net.connect", "net:connect"),
            ("net.http", "net:http"),
            ("net.https", "net:https"),
            ("net.listen", "net:listen"),
            ("net.private", "net:private"),
            ("env.read", "env:read"),
            ("sys.exec", "sys:exec"),
            ("sys.native-load", "sys:native-load"),
            ("service.call", "service:call"),
            ("service.provide", "service:provide"),
            ("event.emit", "event:emit"),
            ("event.subscribe", "event:subscribe"),
            ("event.query", "event:query"),
            ("event.waterfall", "event:waterfall"),
            ("cordis.capability", "cordis:capability"),
            ("js.module-import", "js:module-import"),
        ] {
            assert_eq!(
                canonicalize_builtin_permission_domain(dot_alias),
                Some(expected_canon)
            );
        }

        let mut i18n = BTreeMap::new();
        i18n.insert("en-US".to_owned(), "English".to_owned());
        i18n.insert("zh-Hans".to_owned(), "\x1b[32m中文\x1b[0m".to_owned());
        let loc = LocalizedText::Map(i18n);
        let mut non_en = BTreeMap::new();
        non_en.insert("ja".to_owned(), "日本語".to_owned());
        assert_eq!(
            LocalizedText::Plain("\x1b[31mPlain\x1b[0m".to_owned()).resolve("en"),
            "Plain"
        );
        assert_eq!(loc.resolve("zh_CN"), "中文");
        assert_eq!(loc.resolve("fr"), "English");
        assert_eq!(LocalizedText::Map(non_en).resolve("fr"), "日本語");
        assert!(LocalizedText::Map(BTreeMap::new()).resolve("en").is_empty());

        for bad_env_target in ["FOO*BAR", "FOO\x07BAR", "FOO\u{202E}BAR"] {
            let bad_ent = PermissionEntitlements {
                required: vec![PermissionRequirement::EnvRead {
                    targets: vec![bad_env_target.to_owned()],
                    reason: LocalizedText::default(),
                }],
                ..PermissionEntitlements::default()
            };
            assert!(bad_ent.validate("org.cordis.demo").is_err());
        }

        assert!(parse_net_host_port_target("0xzz:443").is_ok());
        assert!(parse_net_host_port_target("0xzz.example:443").is_ok());
        assert!(parse_net_host_port_target("*:80").is_err());
        assert!(parse_net_host_port_target("api.example.com:80 ").is_err());
        assert!(parse_net_host_port_target("api.example.com\x07:80").is_err());
        assert!(parse_net_host_port_target("api.example.com\u{202E}:80").is_err());
        assert!(is_non_public_ip("ff02::1".parse().unwrap()));
        assert!(!is_non_public_ip(
            "2606:4700:4700:0:ffff:0:7f00:1".parse().unwrap()
        ));

        let u = |s: &[u8]| -> Vec<u16> { s.iter().map(|&b| u16::from(b)).collect() };
        let leaf = u(b"leaf");
        let unc_root = u(b"\\\\srv\\sh");
        assert!(!confined_windows_utf16_equal(
            &u(b"C:\\.env"),
            &u(b"C:\\nv")
        ));
        assert!(confined_windows_utf16_equal(
            &u(b"C:\\.env"),
            &u(b"c:\\.ENV")
        ));
        assert!(!confined_windows_utf16_starts_with(&u(b"\\abs"), &[]));
        assert!(!confined_windows_utf16_starts_with(&u(b"C:rel"), &[]));
        assert_eq!(
            confined_windows_utf16_strip_prefix(&u(b"\\\\?\\UNC\\Srv\\Sh\\leaf"), &unc_root),
            Some(&leaf[..])
        );
        assert_eq!(
            confined_windows_utf16_strip_prefix(
                &u(b"\\\\srv\\sh\\leaf\\"),
                &u(b"\\\\?\\unc\\SRV\\SH")
            ),
            Some(&leaf[..])
        );
        for bad_unc in [
            b"\\\\?\\XNC\\Srv\\Sh".as_slice(),
            b"\\\\?\\UXC\\Srv\\Sh".as_slice(),
            b"\\\\?\\UNX\\Srv\\Sh".as_slice(),
            b"\\\\?\\UNC\\\\Sh".as_slice(),
            b"\\\\?\\UNC\\Srv\\".as_slice(),
        ] {
            assert!(!confined_windows_utf16_starts_with(&u(bad_unc), &unc_root));
        }
        assert!(confined_windows_utf16_equal(&u(b"\\\\\\Sh"), &u(b"\\Sh")));
        assert!(confined_windows_utf16_equal(&u(b"\\\\Srv\\"), &u(b"\\Srv")));
        assert!(confined_windows_utf16_equal(
            &u(b"\\\\?\\UNC\\\\Sh"),
            &u(b"\\?\\UNC\\Sh")
        ));
        assert!(confined_windows_utf16_equal(
            &u(b"\\\\?\\UNC\\Srv\\"),
            &u(b"\\?\\UNC\\Srv")
        ));
        assert!(confined_windows_utf16_equal(
            &u(b"\\\\.\\pipe\\x"),
            &u(b"\\pipe\\x")
        ));
        assert!(!confined_windows_utf16_starts_with(
            &u(b"\\\\srv\\s1"),
            &u(b"\\\\srv\\s2")
        ));
        assert!(!confined_windows_utf16_starts_with(
            &u(b"\\\\s1\\sh"),
            &u(b"\\\\s2\\sh")
        ));
        assert!(confined_windows_utf16_starts_with(
            &u(b"\\\\?\\C:rel\\leaf"),
            &u(b"c:rel")
        ));
        assert!(confined_windows_utf16_equal(&u(b"C:\\."), &u(b"C:\\")));
        assert!(!confined_windows_utf16_starts_with(
            &u(b"\\\\?\\1:\\foo"),
            &u(b"1:\\foo")
        ));
        assert!(!confined_windows_utf16_starts_with(
            &[
                b'\\' as u16,
                b'\\' as u16,
                b'?' as u16,
                b'\\' as u16,
                0x0141,
                b':' as u16,
                b'\\' as u16
            ],
            &[0x0141, b':' as u16, b'\\' as u16]
        ));
        assert_eq!(
            confined_windows_utf16_strip_prefix(&u(b"\\abs\\leaf"), &u(b"\\abs")),
            Some(&leaf[..])
        );
        assert!(!confined_windows_utf16_starts_with(
            &u(b"\\abs\\leaf"),
            &u(b"abs")
        ));
        assert!(!confined_windows_utf16_starts_with(
            &u(b"C:\\foo"),
            &u(b"foo")
        ));
        assert!(confined_windows_utf16_starts_with(
            &u(b"rel\\.\\..\\leaf"),
            &u(b"rel\\..")
        ));
    }

    #[test]
    fn raw_container_dirs_try_from_enforces_absolute_paths() {
        let abs = std::env::temp_dir().join("cordis_raw_dirs");
        let ok = ContainerDirs::try_from(RawContainerDirs {
            data_dir: abs.join("d"),
            cache_dir: abs.join("c"),
            tmp_dir: abs.join("t"),
        })
        .expect("absolute RawContainerDirs must succeed");
        assert_eq!(ok.data_dir, abs.join("d"));
        assert!(
            ContainerDirs::try_from(RawContainerDirs {
                data_dir: PathBuf::from("rel"),
                cache_dir: abs.clone(),
                tmp_dir: abs,
            })
            .is_err()
        );
    }
}
